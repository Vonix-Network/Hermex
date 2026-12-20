//! Session-bound interactive tool-turn executor.
//!
//! The pinned oracle runs an agent on a worker thread while the gateway event loop keeps
//! serving the viewer; a blocking `clarify` callback parks that worker on an event and the
//! response frame wakes it (`agent.runs on a worker thread` in `approval/clarify_gateway.py`,
//! `gateway/session_server_requests.py`, and `tui_gateway/server_requests.py`).
//!
//! This module ports that seam without porting a provider: one pending turn is bound to the
//! authenticated `profile` + `subject` + `session`, the control-binding generation, the
//! session execution generation, and an opaque request id. A tool handler may park its own
//! dispatch worker in [`PendingTurn::wait`]; the gateway event loop stays free and settles the
//! turn after the control plane accepts a response frame. Foreign, stale, expired, and
//! replayed settlements fail closed. A wait that ends without a response never invents one;
//! a cooperative cancel also retires the displayed control, so a late answer cannot settle a
//! turn whose cancelled tool result was already persisted.
//!
//! The synchronous [`crate::tools::ToolRuntime::dispatch`] path is deliberately unrelated:
//! interactive tools must use [`crate::tools::ToolRuntime::dispatch_interactive`], which has
//! its own explicit deadline. No handler on this seam can block a gateway worker because the
//! gateway only calls [`TurnExecutor::settle`], never [`PendingTurn::wait`].

use crate::clarify::{self, NormalizedQuestion};
use crate::controls::{
    CancelReason, ClarifyPrompt, ClarifyQuestion, ControlError, ControlOutcome, SecretPrompt,
};
use crate::tools::CancelToken;
use std::collections::HashMap;
use std::fmt::{Debug, Display, Formatter};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// Default wait for one interactive tool turn (the oracle clarify bridge's historical 300 s).
pub const DEFAULT_INTERACTIVE_TIMEOUT: Duration = Duration::from_secs(300);
/// Absolute ceiling one interactive turn may request.
pub const MAX_INTERACTIVE_TIMEOUT: Duration = Duration::from_secs(600);
/// Minimum accepted interactive wait.
pub const MIN_INTERACTIVE_TIMEOUT: Duration = Duration::from_millis(1);
/// Maximum pending tool turns across all sessions.
pub const MAX_PENDING_TURNS: usize = 64;
/// Maximum pending tool turns in one session.
pub const MAX_PENDING_PER_SESSION: usize = 4;
/// Maximum retained session bindings.
pub const MAX_TURN_BINDINGS: usize = 256;

const MAX_IDENTIFIER_BYTES: usize = 200;
const MAX_REQUEST_ID_BYTES: usize = 128;
const WAIT_SLICE: Duration = Duration::from_millis(25);

/// Display redactor supplied by the surface that owns the prompt. The oracle applies
/// `agent.redact.redact_approval_display(..., prose=True)` before a viewer sees a clarify
/// prompt; this lane keeps that call site explicit instead of silently rendering raw text.
pub type DisplayRedactor = dyn Fn(&str) -> String + Send + Sync;

/// Identity of one authenticated interactive turn.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TurnBinding {
    profile: String,
    subject: String,
    session: String,
    generation: u64,
    execution_generation: u64,
}

impl TurnBinding {
    pub fn profile(&self) -> &str {
        &self.profile
    }

    pub fn subject(&self) -> &str {
        &self.subject
    }

    pub fn session(&self) -> &str {
        &self.session
    }

    /// Control-binding generation minted with the session handle.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Session execution generation captured when the turn was bound.
    pub fn execution_generation(&self) -> u64 {
        self.execution_generation
    }
}

/// Fail-closed interactive-turn errors. Variants never carry prompt or answer text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TurnError {
    UnknownTurn,
    Denied,
    SessionClosed,
    AlreadySettled,
    Expired,
    Cancelled,
    InvalidPayload,
    TooManyOpen,
    Unavailable,
}

impl Display for TurnError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::UnknownTurn => "interactive turn is not known",
            Self::Denied => "interactive turn is not owned by this binding",
            Self::SessionClosed => "interactive session binding is closed or stale",
            Self::AlreadySettled => "interactive turn is already settled",
            Self::Expired => "interactive turn expired",
            Self::Cancelled => "interactive turn was cancelled",
            Self::InvalidPayload => "interactive turn payload is malformed or out of bounds",
            Self::TooManyOpen => "interactive turn retention limit reached",
            Self::Unavailable => "no viewer can answer the interactive turn",
        })
    }
}

impl std::error::Error for TurnError {}

impl From<ControlError> for TurnError {
    fn from(error: ControlError) -> Self {
        match error {
            ControlError::TooManyOpen => Self::TooManyOpen,
            ControlError::InvalidPayload | ControlError::UnknownQuestion => Self::InvalidPayload,
            ControlError::SessionClosed => Self::SessionClosed,
            _ => Self::Unavailable,
        }
    }
}

/// How a parked turn ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TurnWait {
    Settled(ControlOutcome),
    TimedOut,
    Cancelled(CancelReason),
}

/// Result of one clarify round trip. `Unavailable` is the oracle's `undelivered` case: no
/// viewer took the request; it is never reported as an answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClarifyAsk {
    Settled(ControlOutcome),
    TimedOut,
    Cancelled(CancelReason),
    Unavailable,
}

impl From<TurnWait> for ClarifyAsk {
    fn from(wait: TurnWait) -> Self {
        match wait {
            TurnWait::Settled(outcome) => Self::Settled(outcome),
            TurnWait::TimedOut => Self::TimedOut,
            TurnWait::Cancelled(reason) => Self::Cancelled(reason),
        }
    }
}

/// Result of one secret-prompt round trip. `Unavailable` is the oracle's `undelivered` case: no
/// viewer took the request; it is never reported as an answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SecretAsk {
    Settled(ControlOutcome),
    TimedOut,
    Cancelled(CancelReason),
    Unavailable,
}

impl From<TurnWait> for SecretAsk {
    fn from(wait: TurnWait) -> Self {
        match wait {
            TurnWait::Settled(outcome) => Self::Settled(outcome),
            TurnWait::TimedOut => Self::TimedOut,
            TurnWait::Cancelled(reason) => Self::Cancelled(reason),
        }
    }
}

/// The surface-side opener that atomically creates a control and registers its pending turn.
///
/// Implementations must register the turn before the request frame can be answered. The
/// gateway does this while holding its state lock, so an answer cannot race registration.
pub trait InteractiveControlOpener: Send + Sync {
    fn open_clarify(
        &self,
        binding: &TurnBinding,
        prompt: &ClarifyPrompt,
        timeout: Duration,
    ) -> Result<PendingTurn, TurnError>;

    /// Retire a control whose turn ended without an owner answer (cooperative cancel or runtime
    /// shutdown) so a late viewer answer cannot settle a turn nobody waits on. Implementations
    /// must be idempotent: an already-terminal, expired, or closed control is not an error.
    fn withdraw_clarify(
        &self,
        binding: &TurnBinding,
        request_id: &str,
        reason: CancelReason,
    ) -> Result<(), TurnError>;

    /// Create a pending one-string secret prompt control and its pending turn atomically.
    fn open_secret(
        &self,
        binding: &TurnBinding,
        prompt: &SecretPrompt,
        timeout: Duration,
    ) -> Result<PendingTurn, TurnError>;

    /// Retire a secret control whose turn ended without an owner answer. Idempotent like
    /// [`Self::withdraw_clarify`].
    fn withdraw_secret(
        &self,
        binding: &TurnBinding,
        request_id: &str,
        reason: CancelReason,
    ) -> Result<(), TurnError>;
}

/// A parked interactive turn. The owning tool handler blocks on [`PendingTurn::wait`], not the
/// gateway worker; settlement is one-shot and the wait never fabricates an answer.
pub struct PendingTurn {
    request_id: String,
    shared: Arc<PendingShared>,
}

impl PendingTurn {
    pub fn request_id(&self) -> &str {
        &self.request_id
    }

    pub fn binding(&self) -> &TurnBinding {
        &self.shared.binding
    }

    /// Block until settlement, deadline, or cooperative cancellation. This thread is the
    /// dispatch worker; no gateway lock is held here.
    pub fn wait(&self, cancel: Option<&CancelToken>) -> TurnWait {
        let mut slot = self.shared.lock();
        loop {
            match &*slot {
                TurnState::Settled(outcome) => return TurnWait::Settled(outcome.clone()),
                TurnState::TimedOut => return TurnWait::TimedOut,
                TurnState::Cancelled(reason) => return TurnWait::Cancelled(*reason),
                TurnState::Pending => {}
            }
            let now = Instant::now();
            if now >= self.shared.deadline {
                *slot = TurnState::TimedOut;
                self.shared.wake();
                return TurnWait::TimedOut;
            }
            if cancel.is_some_and(CancelToken::is_cancelled) {
                *slot = TurnState::Cancelled(CancelReason::Interrupted);
                self.shared.wake();
                return TurnWait::Cancelled(CancelReason::Interrupted);
            }
            let wait = self
                .shared
                .deadline
                .saturating_duration_since(now)
                .min(WAIT_SLICE);
            slot = self.shared.wait(slot, wait);
        }
    }
}

/// Cloneable host capability for one bound session turn. The tool runtime carries it into
/// [`crate::tools::ToolContext`]; nothing else can read the answers, and the executor only
/// accepts settlements for this exact binding.
#[derive(Clone)]
pub struct InteractiveToolHost {
    binding: TurnBinding,
    executor: Arc<TurnExecutor>,
    opener: Arc<dyn InteractiveControlOpener>,
    redact: Arc<DisplayRedactor>,
}

impl InteractiveToolHost {
    pub fn new(
        binding: TurnBinding,
        executor: Arc<TurnExecutor>,
        opener: Arc<dyn InteractiveControlOpener>,
        redact: Arc<DisplayRedactor>,
    ) -> Self {
        Self {
            binding,
            executor,
            opener,
            redact,
        }
    }

    pub fn binding(&self) -> &TurnBinding {
        &self.binding
    }

    /// Ask the bound viewer the normalized questions. Returns the redacted display copy and
    /// how the wait ended. `Unavailable` means no viewer took the request; the caller reports
    /// the oracle's `undelivered` outcome and must not synthesize answers.
    pub fn ask_clarify(
        &self,
        questions: &[NormalizedQuestion],
        timeout: Duration,
        cancel: Option<&CancelToken>,
    ) -> Result<(Vec<NormalizedQuestion>, ClarifyAsk), TurnError> {
        self.executor.validate(&self.binding)?;
        let shown = clarify::present(questions, |text| (self.redact)(text));
        let prompt = prompt_from_shown(&shown)?;
        let timeout = timeout.clamp(MIN_INTERACTIVE_TIMEOUT, MAX_INTERACTIVE_TIMEOUT);
        match self.opener.open_clarify(&self.binding, &prompt, timeout) {
            Ok(pending) => {
                let wait = pending.wait(cancel);
                if let TurnWait::Cancelled(reason) = &wait {
                    // The wait already marked the turn terminal. Retire the displayed control
                    // too, or a later answer would be accepted by the control plane after the
                    // provider loop has already reported the cancelled tool result.
                    let _ =
                        self.opener
                            .withdraw_clarify(&self.binding, pending.request_id(), *reason);
                    let _ = self
                        .executor
                        .cancel_turn(&self.binding, pending.request_id(), *reason);
                }
                Ok((shown, wait.into()))
            }
            Err(TurnError::Unavailable) => Ok((shown, ClarifyAsk::Unavailable)),
            Err(error) => Err(error),
        }
    }

    /// Ask the bound viewer for one secret through the `secret` server request. The prompt copy is
    /// redacted before it leaves this seam; the returned outcome carries the opaque
    /// [`crate::controls::SecretValue`] and is never logged. `Unavailable` means no viewer took
    /// the request; the caller reports `no_form` and must not synthesize a value.
    pub fn ask_secret(
        &self,
        prompt: &SecretPrompt,
        timeout: Duration,
        cancel: Option<&CancelToken>,
    ) -> Result<SecretAsk, TurnError> {
        self.executor.validate(&self.binding)?;
        let prompt = SecretPrompt {
            kind: prompt.kind,
            prompt: (self.redact)(&prompt.prompt),
            env_var: prompt.env_var.clone(),
            label: prompt.label.as_deref().map(|label| (self.redact)(label)),
        };
        let timeout = timeout.clamp(MIN_INTERACTIVE_TIMEOUT, MAX_INTERACTIVE_TIMEOUT);
        match self.opener.open_secret(&self.binding, &prompt, timeout) {
            Ok(pending) => {
                let wait = pending.wait(cancel);
                if let TurnWait::Cancelled(reason) = &wait {
                    let _ =
                        self.opener
                            .withdraw_secret(&self.binding, pending.request_id(), *reason);
                    let _ = self
                        .executor
                        .cancel_turn(&self.binding, pending.request_id(), *reason);
                }
                Ok(wait.into())
            }
            Err(TurnError::Unavailable) => Ok(SecretAsk::Unavailable),
            Err(error) => Err(error),
        }
    }
}

impl Debug for InteractiveToolHost {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("InteractiveToolHost")
            .field("binding", &self.binding)
            .finish_non_exhaustive()
    }
}

fn prompt_from_shown(shown: &[NormalizedQuestion]) -> Result<ClarifyPrompt, TurnError> {
    if shown.is_empty() {
        return Err(TurnError::InvalidPayload);
    }
    Ok(ClarifyPrompt {
        questions: shown
            .iter()
            .map(|question| ClarifyQuestion {
                qid: question.qid.clone(),
                question: question.question.clone(),
                choices: question.choices.clone(),
                multi_select: question.multi_select,
            })
            .collect(),
    })
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct SocketKey {
    profile: String,
    session: String,
}

#[derive(Clone, Copy, Debug)]
struct BindingState {
    generation: u64,
    execution_generation: u64,
    active: bool,
}

#[derive(Clone, Debug)]
enum TurnState {
    Pending,
    Settled(ControlOutcome),
    TimedOut,
    Cancelled(CancelReason),
}

struct PendingShared {
    binding: TurnBinding,
    deadline: Instant,
    state: Mutex<TurnState>,
    changed: Condvar,
}

impl PendingShared {
    fn lock(&self) -> MutexGuard<'_, TurnState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn wait<'a>(
        &self,
        slot: MutexGuard<'a, TurnState>,
        timeout: Duration,
    ) -> MutexGuard<'a, TurnState> {
        self.changed
            .wait_timeout(slot, timeout)
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .0
    }

    fn wake(&self) {
        self.changed.notify_all();
    }

    fn is_pending(&self) -> bool {
        matches!(&*self.lock(), TurnState::Pending)
    }

    fn cancel(&self, reason: CancelReason) -> bool {
        let mut slot = self.lock();
        if !matches!(&*slot, TurnState::Pending) {
            return false;
        }
        *slot = TurnState::Cancelled(reason);
        self.wake();
        true
    }
}

#[derive(Default)]
struct Inner {
    bindings: HashMap<SocketKey, (String, BindingState)>,
    pending: HashMap<String, Arc<PendingShared>>,
}

/// Bounded in-memory executor for interactive tool turns. It performs no I/O, persistence,
/// logging, or external effect; every wait is cooperative and bounded.
#[derive(Default)]
pub struct TurnExecutor {
    inner: Mutex<Inner>,
}

impl TurnExecutor {
    pub fn new() -> Self {
        Self::default()
    }

    /// Bind a session to a control-binding generation and execution generation. Rebinding with
    /// a different generation or execution generation invalidates and cancels older turns for
    /// that session; a different subject is refused.
    pub fn bind(
        &self,
        profile: &str,
        subject: &str,
        session: &str,
        generation: u64,
        execution_generation: u64,
    ) -> Result<TurnBinding, TurnError> {
        validate_identifier(profile)?;
        validate_identifier(subject)?;
        validate_identifier(session)?;
        let key = SocketKey {
            profile: profile.to_owned(),
            session: session.to_owned(),
        };
        let mut inner = self.lock();
        let existing = inner
            .bindings
            .get(&key)
            .map(|(bound_subject, state)| (bound_subject.clone(), *state));
        let changed = match existing {
            Some((bound_subject, state))
                if state.active
                    && bound_subject == subject
                    && state.generation == generation
                    && state.execution_generation == execution_generation =>
            {
                false
            }
            Some((bound_subject, _)) if bound_subject != subject => return Err(TurnError::Denied),
            Some((_, state)) if generation < state.generation => {
                return Err(TurnError::SessionClosed)
            }
            Some((_, state)) if !state.active && state.generation == generation => {
                return Err(TurnError::SessionClosed)
            }
            Some(_) => {
                inner.bindings.insert(
                    key.clone(),
                    (
                        subject.to_owned(),
                        BindingState {
                            generation,
                            execution_generation,
                            active: true,
                        },
                    ),
                );
                true
            }
            None => {
                if inner.bindings.len() >= MAX_TURN_BINDINGS {
                    let idle = inner
                        .bindings
                        .iter()
                        .find(|(_, (_, state))| !state.active)
                        .map(|(key, _)| key.clone());
                    match idle {
                        Some(idle) => {
                            inner.bindings.remove(&idle);
                        }
                        None => return Err(TurnError::TooManyOpen),
                    }
                }
                inner.bindings.insert(
                    key.clone(),
                    (
                        subject.to_owned(),
                        BindingState {
                            generation,
                            execution_generation,
                            active: true,
                        },
                    ),
                );
                true
            }
        };
        if changed {
            cancel_pending_for(&mut inner, &key, CancelReason::SessionClosed);
        }
        prune_terminal(&mut inner);
        Ok(TurnBinding {
            profile: profile.to_owned(),
            subject: subject.to_owned(),
            session: session.to_owned(),
            generation,
            execution_generation,
        })
    }

    /// Close one binding generation, cancelling its pending turns. A newer/older generation
    /// does not close another generation's turns.
    pub fn close_session(
        &self,
        profile: &str,
        session: &str,
        generation: u64,
    ) -> Result<usize, TurnError> {
        let key = SocketKey {
            profile: profile.to_owned(),
            session: session.to_owned(),
        };
        let mut inner = self.lock();
        let Some((_, state)) = inner.bindings.get_mut(&key) else {
            return Err(TurnError::SessionClosed);
        };
        if state.generation != generation || !state.active {
            return Err(TurnError::SessionClosed);
        }
        state.active = false;
        let cancelled = cancel_pending_for(&mut inner, &key, CancelReason::SessionClosed);
        prune_terminal(&mut inner);
        Ok(cancelled)
    }

    /// Verify that `binding` is still the live binding for its session.
    pub fn validate(&self, binding: &TurnBinding) -> Result<(), TurnError> {
        let inner = self.lock();
        validate_inner(&inner, binding)
    }

    /// The live binding for a session if all identity components match.
    pub fn current_binding(
        &self,
        profile: &str,
        subject: &str,
        session: &str,
        generation: u64,
        execution_generation: u64,
    ) -> Option<TurnBinding> {
        let key = SocketKey {
            profile: profile.to_owned(),
            session: session.to_owned(),
        };
        let inner = self.lock();
        let (bound_subject, state) = inner.bindings.get(&key)?;
        (state.active
            && bound_subject == subject
            && state.generation == generation
            && state.execution_generation == execution_generation)
            .then(|| TurnBinding {
                profile: profile.to_owned(),
                subject: subject.to_owned(),
                session: session.to_owned(),
                generation,
                execution_generation,
            })
    }

    /// Register one pending turn before its request frame can be answered. `request_id` is
    /// opaque to this module; the gateway uses the control plane's random `srq-` id.
    pub fn register(
        &self,
        binding: &TurnBinding,
        request_id: &str,
        timeout: Duration,
    ) -> Result<PendingTurn, TurnError> {
        validate_request_id(request_id)?;
        if timeout.is_zero() {
            return Err(TurnError::InvalidPayload);
        }
        let timeout = timeout.clamp(MIN_INTERACTIVE_TIMEOUT, MAX_INTERACTIVE_TIMEOUT);
        let key = SocketKey {
            profile: binding.profile.clone(),
            session: binding.session.clone(),
        };
        let mut inner = self.lock();
        validate_inner(&inner, binding)?;
        prune_terminal(&mut inner);
        if inner.pending.contains_key(request_id) {
            return Err(TurnError::InvalidPayload);
        }
        let pending_total = inner
            .pending
            .values()
            .filter(|shared| shared.is_pending())
            .count();
        if pending_total >= MAX_PENDING_TURNS {
            return Err(TurnError::TooManyOpen);
        }
        let pending_session = inner
            .pending
            .values()
            .filter(|shared| {
                shared.binding.profile == key.profile && shared.binding.session == key.session
            })
            .filter(|shared| shared.is_pending())
            .count();
        if pending_session >= MAX_PENDING_PER_SESSION {
            return Err(TurnError::TooManyOpen);
        }
        let shared = Arc::new(PendingShared {
            binding: binding.clone(),
            deadline: Instant::now() + timeout,
            state: Mutex::new(TurnState::Pending),
            changed: Condvar::new(),
        });
        inner
            .pending
            .insert(request_id.to_owned(), Arc::clone(&shared));
        Ok(PendingTurn {
            request_id: request_id.to_owned(),
            shared,
        })
    }

    /// Settle one turn from an accepted control answer. The binding must be the exact live
    /// profile/subject/session/generation/execution-generation tuple; a replay fails closed.
    pub fn settle(
        &self,
        binding: &TurnBinding,
        request_id: &str,
        outcome: ControlOutcome,
    ) -> Result<(), TurnError> {
        let mut inner = self.lock();
        validate_inner(&inner, binding)?;
        let Some(shared) = inner.pending.get(request_id).cloned() else {
            return Err(TurnError::UnknownTurn);
        };
        if shared.binding != *binding {
            return Err(TurnError::Denied);
        }
        let result = {
            let mut slot = shared.lock();
            match &*slot {
                TurnState::Pending if Instant::now() >= shared.deadline => {
                    *slot = TurnState::TimedOut;
                    shared.wake();
                    Err(TurnError::Expired)
                }
                TurnState::Pending => {
                    *slot = TurnState::Settled(outcome);
                    shared.wake();
                    Ok(())
                }
                _ => Err(TurnError::AlreadySettled),
            }
        };
        if result.is_ok() || result == Err(TurnError::Expired) {
            inner.pending.remove(request_id);
        }
        prune_terminal(&mut inner);
        result
    }

    /// Cancel one pending turn (viewer failure, close, shutdown) without an answer.
    pub fn cancel_turn(
        &self,
        binding: &TurnBinding,
        request_id: &str,
        reason: CancelReason,
    ) -> Result<(), TurnError> {
        let mut inner = self.lock();
        validate_inner(&inner, binding)?;
        let Some(shared) = inner.pending.get(request_id).cloned() else {
            return Err(TurnError::UnknownTurn);
        };
        if shared.binding != *binding {
            return Err(TurnError::Denied);
        }
        let cancelled = shared.cancel(reason);
        inner.pending.remove(request_id);
        prune_terminal(&mut inner);
        if cancelled {
            Ok(())
        } else {
            Err(TurnError::AlreadySettled)
        }
    }

    /// Cancel every pending turn for the live binding and return how many were waiting.
    pub fn interrupt_session(
        &self,
        binding: &TurnBinding,
        reason: CancelReason,
    ) -> Result<usize, TurnError> {
        let key = SocketKey {
            profile: binding.profile.clone(),
            session: binding.session.clone(),
        };
        let mut inner = self.lock();
        validate_inner(&inner, binding)?;
        let cancelled = cancel_pending_for(&mut inner, &key, reason);
        prune_terminal(&mut inner);
        Ok(cancelled)
    }

    /// Expire turns past their deadline without waiting for their owners to wake.
    pub fn expire_due(&self) -> usize {
        let mut inner = self.lock();
        let mut expired = 0;
        let pending = inner.pending.values().cloned().collect::<Vec<_>>();
        for shared in pending {
            let mut slot = shared.lock();
            if matches!(&*slot, TurnState::Pending) && Instant::now() >= shared.deadline {
                *slot = TurnState::TimedOut;
                shared.wake();
                expired += 1;
            }
        }
        prune_terminal(&mut inner);
        expired
    }

    /// Pending turns that have not reached a terminal state.
    pub fn pending_count(&self) -> usize {
        let mut inner = self.lock();
        prune_terminal(&mut inner);
        inner
            .pending
            .values()
            .filter(|shared| shared.is_pending())
            .count()
    }

    /// Pending turns for one session.
    pub fn session_pending_count(&self, profile: &str, session: &str) -> usize {
        let mut inner = self.lock();
        prune_terminal(&mut inner);
        inner
            .pending
            .values()
            .filter(|shared| shared.binding.profile == profile && shared.binding.session == session)
            .filter(|shared| shared.is_pending())
            .count()
    }

    /// Cancel every pending turn and invalidate every binding (runtime shutdown).
    pub fn shutdown(&self) {
        let mut inner = self.lock();
        for (_, state) in inner.bindings.values_mut() {
            state.active = false;
        }
        let pending = inner.pending.values().cloned().collect::<Vec<_>>();
        for shared in pending {
            shared.cancel(CancelReason::Shutdown);
        }
        inner.pending.clear();
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl Debug for TurnExecutor {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        let inner = self.lock();
        formatter
            .debug_struct("TurnExecutor")
            .field("bindings", &inner.bindings.len())
            .field("pending", &inner.pending.len())
            .finish()
    }
}

fn validate_inner(inner: &Inner, binding: &TurnBinding) -> Result<(), TurnError> {
    let key = SocketKey {
        profile: binding.profile.clone(),
        session: binding.session.clone(),
    };
    let Some((bound_subject, state)) = inner.bindings.get(&key) else {
        return Err(TurnError::SessionClosed);
    };
    if bound_subject != &binding.subject {
        return Err(TurnError::Denied);
    }
    if !state.active
        || state.generation != binding.generation
        || state.execution_generation != binding.execution_generation
    {
        return Err(TurnError::SessionClosed);
    }
    Ok(())
}

fn cancel_pending_for(inner: &mut Inner, key: &SocketKey, reason: CancelReason) -> usize {
    let pending = inner
        .pending
        .values()
        .filter(|shared| {
            shared.binding.profile == key.profile && shared.binding.session == key.session
        })
        .cloned()
        .collect::<Vec<_>>();
    let mut cancelled = 0;
    for shared in pending {
        if shared.cancel(reason) {
            cancelled += 1;
        }
    }
    cancelled
}

fn prune_terminal(inner: &mut Inner) {
    inner.pending.retain(|_, shared| shared.is_pending());
}

fn validate_identifier(value: &str) -> Result<(), TurnError> {
    if value.is_empty()
        || value.len() > MAX_IDENTIFIER_BYTES
        || value.trim().is_empty()
        || value.chars().any(char::is_control)
    {
        return Err(TurnError::InvalidPayload);
    }
    Ok(())
}

fn validate_request_id(value: &str) -> Result<(), TurnError> {
    if value.is_empty()
        || value.len() > MAX_REQUEST_ID_BYTES
        || value
            .bytes()
            .any(|byte| !byte.is_ascii_graphic() || byte == b'"' || byte == b'\\')
    {
        return Err(TurnError::InvalidPayload);
    }
    Ok(())
}
