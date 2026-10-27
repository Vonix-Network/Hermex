//! Approval queue and append-only audit log.
//!
//! Two lanes, kept separate because they answer different questions.
//!
//! **Command lane** — [`zion_agent::approval_policy`] is the authority for
//! whether a shell command is safe, dangerous, or hardline. This server never
//! executes a command from the console (`ToolContext::write_allowed` is false),
//! so the lane is used to *classify* a command and to state the policy reason.
//! Reporting a classification the engine produced is honest; inventing an
//! approval flow for a capability the server does not have would not be.
//!
//! **Effect lane** — a console-initiated workspace write is a real mutation, so
//! it is a two-step effect: the request stores the exact payload, the operator
//! resolves it, and only then does anything touch the disk. The payload is
//! re-validated at execution time against the same jail and credential policy a
//! read gets, because an approval cannot launder a path that has since become
//! unsafe.
//!
//! Every state change appends to the audit log. Entries are never rewritten: a
//! resolution appends its own entry and leaves the request entry intact, so the
//! history shows the request and the decision as separate facts. Retention is a
//! bounded ring; the count of dropped entries is reported rather than hidden.

use std::collections::{BTreeMap, VecDeque};
use std::sync::Mutex;

use zion_agent::approval_policy::{ApprovalPolicy, CommandClass, DangerousKind, HardlineKind};
use zion_tools::workspace;

use crate::redact;

/// How long a pending effect stays resolvable.
pub(crate) const EFFECT_TTL_S: u64 = 600;
/// Pending effects held at once. A queue this deep means the operator is not
/// looking, and each entry pins its payload in memory.
pub(crate) const MAX_PENDING: usize = 32;
/// Largest payload an approval may carry.
pub(crate) const MAX_EFFECT_BYTES: usize = 256 * 1024;
/// Audit entries retained.
pub(crate) const MAX_AUDIT: usize = 2_000;
/// Characters kept from a redacted preview.
/// Characters shown from the head and from the tail of a write payload.
///
/// The operator approves the payload, so a cut that hides the tail makes the
/// approval meaningless. Head plus tail is bounded but not blind.
const PREVIEW_CHARS: usize = 1_200;

fn now_s() -> u64 {
    crate::sessions::now_s()
}

/// What an approval would do if granted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Effect {
    /// Replace or create one file inside the server's workspace.
    WriteFile {
        /// Path as resolved by the jail, relative to the workspace.
        path: String,
        /// Exact bytes the operator is approving.
        content: String,
        /// Whether the target already existed when the request was made.
        replaces: bool,
        /// SHA-1 of the content, so the preview and the effect are provably the
        /// same payload.
        digest: String,
    },
}

impl Effect {
    pub(crate) fn kind(&self) -> &'static str {
        match self {
            Self::WriteFile { .. } => "write_file",
        }
    }

    /// Redacted, human-readable preview. Never the raw payload: a write may carry
    /// a credential the operator pasted, and the queue is rendered in a browser.
    pub(crate) fn preview(&self) -> String {
        match self {
            Self::WriteFile { path, content, .. } => {
                let total = content.chars().count();
                let mut text = format!("write {path} ({total} chars)\n---\n");
                if total <= PREVIEW_CHARS * 2 {
                    // Short enough to show whole.
                    text.push_str(content);
                } else {
                    // Head and tail: a benign head must not hide an arbitrary
                    // tail past the cut.
                    let head: String = content.chars().take(PREVIEW_CHARS).collect();
                    let tail: String = content.chars().skip(total - PREVIEW_CHARS).collect();
                    let hidden = total - (PREVIEW_CHARS * 2);
                    text.push_str(&head);
                    text.push_str(&format!("\n… {hidden} chars not shown in this preview …\n"));
                    text.push_str(&tail);
                }
                redact::redact(&text)
            }
        }
    }
}

/// One effect waiting for a decision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PendingEffect {
    pub(crate) request_id: String,
    pub(crate) effect: Effect,
    pub(crate) reason: String,
    pub(crate) actor: String,
    pub(crate) session_id: Option<String>,
    pub(crate) created_s: u64,
    pub(crate) expires_s: u64,
}

impl PendingEffect {
    pub(crate) fn expired(&self, now: u64) -> bool {
        now >= self.expires_s
    }
}

/// One audit record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AuditEntry {
    pub(crate) seq: u64,
    pub(crate) at_s: u64,
    /// `approval_requested`, `approval_granted`, `approval_denied`,
    /// `approval_expired`, `effect_applied`, `effect_failed`, `command_checked`,
    /// `session_renamed`, `session_pinned`, `session_tags`, `tag_created`,
    /// `tag_updated`, `tag_deleted`, `write_refused`.
    pub(crate) kind: &'static str,
    /// `allow`, `deny`, `pending`, or `info`.
    pub(crate) decision: &'static str,
    pub(crate) actor: String,
    pub(crate) session_id: Option<String>,
    pub(crate) target: String,
    pub(crate) detail: String,
}

/// A resolved decision, ready for the caller to apply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Resolution {
    /// Apply this effect now. The queue entry is already gone, so a replay cannot
    /// execute twice.
    Apply(Box<PendingEffect>),
    Denied(String),
    Expired(String),
    Unknown(String),
}

/// Why a request was refused before it became an approval.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RequestRefused {
    pub(crate) code: &'static str,
    pub(crate) message: String,
}

/// Command classification, as the engine sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CommandVerdict {
    pub(crate) class: &'static str,
    pub(crate) rule: Option<&'static str>,
    pub(crate) requires_approval: bool,
    pub(crate) denied_outright: bool,
    pub(crate) preview: String,
}

pub(crate) struct Board {
    next_request: u64,
    next_audit: u64,
    dropped_audit: u64,
    pending: BTreeMap<String, PendingEffect>,
    audit: VecDeque<AuditEntry>,
}

/// The approval queue plus its audit log.
pub(crate) struct Approvals {
    board: Mutex<Board>,
    /// Globs the operator has declared unconditional deny floors.
    deny_patterns: Vec<String>,
}

impl Approvals {
    pub(crate) fn new(deny_patterns: Vec<String>) -> Self {
        Self {
            board: Mutex::new(Board {
                next_request: 1,
                next_audit: 1,
                dropped_audit: 0,
                pending: BTreeMap::new(),
                audit: VecDeque::new(),
            }),
            deny_patterns,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Board> {
        self.board
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Deny globs in effect, for the settings surface.
    pub(crate) fn deny_patterns(&self) -> &[String] {
        &self.deny_patterns
    }

    /// Classify a shell command without executing anything.
    pub(crate) fn classify(&self, command: &str) -> CommandVerdict {
        let class = ApprovalPolicy::classify(command);
        let (name, rule, requires_approval, denied_outright) = match class {
            CommandClass::Safe => ("safe", None, false, false),
            CommandClass::Dangerous(kind) => ("dangerous", Some(dangerous_name(kind)), true, false),
            CommandClass::Hardline(kind) => ("hardline", Some(hardline_name(kind)), false, true),
        };
        let denied_by_user = self
            .deny_patterns
            .iter()
            .any(|pattern| glob_match(pattern, &normalize(command)));
        CommandVerdict {
            class: name,
            rule,
            requires_approval: requires_approval && !denied_by_user,
            denied_outright: denied_outright || denied_by_user,
            preview: redact::preview(command, PREVIEW_CHARS),
        }
    }

    /// Queue one workspace write for approval.
    pub(crate) fn request_write(
        &self,
        workspace_root: &std::path::Path,
        path: &str,
        content: &str,
        overwrite: bool,
        session_id: Option<String>,
        actor: &str,
    ) -> Result<PendingEffect, RequestRefused> {
        if content.len() > MAX_EFFECT_BYTES {
            return Err(RequestRefused {
                code: "effect_too_large",
                message: format!(
                    "content is {} bytes; an approved write is limited to {MAX_EFFECT_BYTES}",
                    content.len()
                ),
            });
        }
        // Prove the target is reachable and legal *before* it becomes something an
        // operator can approve. An approval for a path the jail would refuse is a
        // trap: it looks grantable and fails at execution time.
        let resolved =
            workspace::resolve_relative(workspace_root, path).map_err(|error| RequestRefused {
                code: error.code(),
                message: error.message(),
            })?;
        let absolute = workspace_root.join(&resolved);
        if let Some(name) = absolute
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
        {
            if workspace::is_secret_name(&name) {
                return Err(RequestRefused {
                    code: "workspace_denied",
                    message: format!(
                        "{resolved} is withheld by the credential-name policy; the console does not write it"
                    ),
                });
            }
        }
        if !absolute.is_file() {
            let parent = absolute.parent().map(std::path::Path::to_path_buf);
            match parent {
                Some(parent) if parent.is_dir() => {}
                _ => {
                    return Err(RequestRefused {
                        code: "workspace_not_found",
                        message: format!(
                            "parent directory does not exist for {resolved}; the console edits files, it does not create trees"
                        ),
                    })
                }
            }
        }
        let replaces = absolute.is_file();
        if replaces && !overwrite {
            return Err(RequestRefused {
                code: "overwrite_not_declared",
                message: format!(
                    "{resolved} already exists; set overwrite to true to request replacing it"
                ),
            });
        }

        let mut board = self.lock();
        // Expire anything stale before deciding there is no room.
        expire_locked(&mut board, now_s());
        if board.pending.len() >= MAX_PENDING {
            return Err(RequestRefused {
                code: "queue_full",
                message: format!(
                    "{} approvals are already pending; resolve or dismiss them first",
                    board.pending.len()
                ),
            });
        }
        let request_id = format!("effect-{}", board.next_request);
        board.next_request = board.next_request.saturating_add(1);
        let created_s = now_s();
        let effect = Effect::WriteFile {
            path: resolved,
            content: content.to_string(),
            replaces,
            digest: digest_of(content),
        };
        let pending = PendingEffect {
            request_id: request_id.clone(),
            reason: if replaces {
                format!("replace the existing file {}", effect_path(&effect))
            } else {
                format!("create the new file {}", effect_path(&effect))
            },
            effect,
            actor: actor.to_string(),
            session_id,
            created_s,
            expires_s: created_s.saturating_add(EFFECT_TTL_S),
        };
        board.pending.insert(request_id, pending.clone());
        push_audit(
            &mut board,
            AuditEntry {
                seq: 0,
                at_s: created_s,
                kind: "approval_requested",
                decision: "pending",
                actor: actor.to_string(),
                session_id: pending.session_id.clone(),
                target: effect_path(&pending.effect),
                detail: redact::preview(&pending.reason, PREVIEW_CHARS),
            },
        );
        Ok(pending)
    }

    /// Every pending effect, oldest first, with stale entries swept.
    pub(crate) fn pending(&self) -> Vec<PendingEffect> {
        let mut board = self.lock();
        let expired = expire_locked(&mut board, now_s());
        let mut out: Vec<PendingEffect> = board.pending.values().cloned().collect();
        out.sort_by_key(|pending| pending.created_s);
        let _ = expired;
        out
    }

    /// Resolve one pending effect.
    ///
    /// `choice` is `once` (grant this payload) or `deny`. A session-wide or
    /// profile-wide grant is deliberately not offered for a file write: the
    /// payload is the thing being approved, so a reusable grant would authorise
    /// content nobody read.
    pub(crate) fn resolve(
        &self,
        request_id: &str,
        choice: &str,
        session_id: Option<&str>,
        actor: &str,
    ) -> Resolution {
        let mut board = self.lock();
        let now = now_s();
        let Some(pending) = board.pending.get(request_id).cloned() else {
            return Resolution::Unknown(request_id.to_string());
        };
        // Fail closed in both directions. The previous form only compared when
        // the request carried a session, so a request stored with `None` — which
        // the client sends whenever no session is selected — skipped the check
        // entirely and any caller could release it.
        let binding_matches = match pending.session_id.as_deref() {
            Some(expected) => session_id == Some(expected),
            None => session_id.is_none(),
        };
        {
            if !binding_matches {
                push_audit(
                    &mut board,
                    AuditEntry {
                        seq: 0,
                        at_s: now,
                        kind: "approval_denied",
                        decision: "deny",
                        actor: actor.to_string(),
                        session_id: session_id.map(str::to_string),
                        target: effect_path(&pending.effect),
                        detail: format!(
                            "resolution for {request_id} presented the wrong session; the request was not released"
                        ),
                    },
                );
                return Resolution::Denied(
                    "the resolution does not match the session that requested this effect".into(),
                );
            }
        }
        if pending.expired(now) {
            board.pending.remove(request_id);
            push_audit(
                &mut board,
                AuditEntry {
                    seq: 0,
                    at_s: now,
                    kind: "approval_expired",
                    decision: "deny",
                    actor: actor.to_string(),
                    session_id: pending.session_id.clone(),
                    target: effect_path(&pending.effect),
                    detail: format!("{request_id} expired before it was resolved"),
                },
            );
            return Resolution::Expired(request_id.to_string());
        }

        board.pending.remove(request_id);
        match choice {
            "once" => {
                push_audit(
                    &mut board,
                    AuditEntry {
                        seq: 0,
                        at_s: now,
                        kind: "approval_granted",
                        decision: "allow",
                        actor: actor.to_string(),
                        session_id: pending.session_id.clone(),
                        target: effect_path(&pending.effect),
                        detail: format!(
                            "{request_id} granted for one application (digest {})",
                            digest_of_effect(&pending.effect)
                        ),
                    },
                );
                Resolution::Apply(Box::new(pending))
            }
            "deny" => {
                push_audit(
                    &mut board,
                    AuditEntry {
                        seq: 0,
                        at_s: now,
                        kind: "approval_denied",
                        decision: "deny",
                        actor: actor.to_string(),
                        session_id: pending.session_id.clone(),
                        target: effect_path(&pending.effect),
                        detail: format!("{request_id} denied by the operator"),
                    },
                );
                Resolution::Denied(format!("{request_id} denied"))
            }
            other => {
                // An unknown choice must not be treated as a grant, and it must not
                // consume the request either: the operator can retry with a valid
                // choice. Re-insert before returning.
                board.pending.insert(request_id.to_string(), pending);
                Resolution::Denied(format!(
                    "unknown choice {other:?}; expected `once` or `deny`. The request is still pending"
                ))
            }
        }
    }

    /// Append an audit record for a state change that happened elsewhere.
    pub(crate) fn record(
        &self,
        kind: &'static str,
        decision: &'static str,
        actor: &str,
        session_id: Option<String>,
        target: String,
        detail: String,
    ) {
        let mut board = self.lock();
        push_audit(
            &mut board,
            AuditEntry {
                seq: 0,
                at_s: now_s(),
                kind,
                decision,
                actor: actor.to_string(),
                session_id,
                target,
                detail: redact::preview(&detail, PREVIEW_CHARS),
            },
        );
    }

    /// Record the outcome of applying an effect.
    pub(crate) fn record_effect(&self, pending: &PendingEffect, applied: Result<usize, String>) {
        let (kind, decision, detail) = match applied {
            Ok(bytes) => (
                "effect_applied",
                "allow",
                format!(
                    "wrote {bytes} bytes to {} and read them back",
                    effect_path(&pending.effect)
                ),
            ),
            Err(message) => ("effect_failed", "deny", message),
        };
        let mut board = self.lock();
        push_audit(
            &mut board,
            AuditEntry {
                seq: 0,
                at_s: now_s(),
                kind,
                decision,
                actor: pending.actor.clone(),
                session_id: pending.session_id.clone(),
                target: effect_path(&pending.effect),
                detail: redact::preview(&detail, PREVIEW_CHARS),
            },
        );
    }

    /// Audit entries, newest last.
    pub(crate) fn audit(&self, limit: usize) -> (Vec<AuditEntry>, u64) {
        let board = self.lock();
        let start = board.audit.len().saturating_sub(limit);
        (
            board.audit.iter().skip(start).cloned().collect(),
            board.dropped_audit,
        )
    }
}

fn effect_path(effect: &Effect) -> String {
    match effect {
        Effect::WriteFile { path, .. } => path.clone(),
    }
}

fn digest_of_effect(effect: &Effect) -> String {
    match effect {
        Effect::WriteFile { digest, .. } => digest.clone(),
    }
}

fn expire_locked(board: &mut Board, now: u64) -> usize {
    let stale: Vec<String> = board
        .pending
        .iter()
        .filter(|(_, pending)| pending.expired(now))
        .map(|(id, _)| id.clone())
        .collect();
    for id in &stale {
        if let Some(pending) = board.pending.remove(id) {
            push_audit(
                board,
                AuditEntry {
                    seq: 0,
                    at_s: now,
                    kind: "approval_expired",
                    decision: "deny",
                    actor: pending.actor.clone(),
                    session_id: pending.session_id.clone(),
                    target: effect_path(&pending.effect),
                    detail: format!("{id} expired after {EFFECT_TTL_S}s without a decision"),
                },
            );
        }
    }
    stale.len()
}

fn push_audit(board: &mut Board, mut entry: AuditEntry) {
    entry.seq = board.next_audit;
    board.next_audit = board.next_audit.saturating_add(1);
    if board.audit.len() >= MAX_AUDIT {
        board.audit.pop_front();
        board.dropped_audit = board.dropped_audit.saturating_add(1);
    }
    board.audit.push_back(entry);
}

/// Content digest. SHA-1 of the bytes, hex. Used to prove that the payload in the
/// preview is the payload that was written.
fn digest_of(content: &str) -> String {
    // The harness crate already owns a SHA-1 implementation for run marks; reuse it
    // rather than adding a dependency or hand-rolling a second one.
    zion_harness::runmark::digest_hex(content.as_bytes())
}

fn dangerous_name(kind: DangerousKind) -> &'static str {
    match kind {
        DangerousKind::RecursiveDeletion => "recursive_deletion",
        DangerousKind::RemoteShellPipe => "remote_shell_pipe",
        DangerousKind::MetadataEndpoint => "metadata_endpoint",
        DangerousKind::ForceMutation => "force_mutation",
        DangerousKind::PrivilegeEscalation => "privilege_escalation",
    }
}

fn hardline_name(kind: HardlineKind) -> &'static str {
    match kind {
        HardlineKind::RootDeletion => "root_deletion",
        HardlineKind::SystemDeletion => "system_deletion",
        HardlineKind::RawDeviceWrite => "raw_device_write",
        HardlineKind::Shutdown => "shutdown",
        HardlineKind::ForkBomb => "fork_bomb",
    }
}

fn normalize(command: &str) -> String {
    command
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn glob_match(pattern: &str, candidate: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let candidate: Vec<char> = candidate.chars().collect();
    let mut memo = std::collections::HashMap::new();
    fn at(
        pattern: &[char],
        candidate: &[char],
        pi: usize,
        ci: usize,
        memo: &mut std::collections::HashMap<(usize, usize), bool>,
    ) -> bool {
        if let Some(found) = memo.get(&(pi, ci)) {
            return *found;
        }
        let result = if pi == pattern.len() {
            ci == candidate.len()
        } else if pattern[pi] == '*' {
            at(pattern, candidate, pi + 1, ci, memo)
                || (ci < candidate.len() && at(pattern, candidate, pi, ci + 1, memo))
        } else if ci == candidate.len() {
            false
        } else {
            (pattern[pi] == '?' || pattern[pi] == candidate[ci])
                && at(pattern, candidate, pi + 1, ci + 1, memo)
        };
        memo.insert((pi, ci), result);
        result
    }
    at(&pattern, &candidate, 0, 0, &mut memo)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn workspace_dir(name: &str) -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!("zion_appr_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("existing.md"), b"old\n").unwrap();
        root
    }

    #[test]
    fn classify_uses_the_engine_vocabulary() {
        let approvals = Approvals::new(Vec::new());
        let safe = approvals.classify("git status --short");
        assert_eq!(safe.class, "safe");
        assert!(!safe.requires_approval);
        assert!(!safe.denied_outright);

        let dangerous = approvals.classify("rm -rf build");
        assert_eq!(dangerous.class, "dangerous");
        assert_eq!(dangerous.rule, Some("recursive_deletion"));
        assert!(dangerous.requires_approval);

        let hardline = approvals.classify("rm -rf /");
        assert_eq!(hardline.class, "hardline");
        assert_eq!(hardline.rule, Some("root_deletion"));
        assert!(hardline.denied_outright);
        assert!(!hardline.requires_approval);
    }

    #[test]
    fn a_deny_glob_turns_a_dangerous_command_into_an_outright_denial() {
        let approvals = Approvals::new(vec!["rm -rf*".into()]);
        let verdict = approvals.classify("rm -rf build");
        assert!(verdict.denied_outright);
        assert!(!verdict.requires_approval);
    }

    #[test]
    fn classification_preview_is_redacted() {
        let approvals = Approvals::new(Vec::new());
        let verdict = approvals.classify("deploy --token sk-live-abcdef123456");
        assert!(
            !verdict.preview.contains("abcdef123456"),
            "{}",
            verdict.preview
        );
    }

    #[test]
    fn a_write_becomes_a_pending_effect_and_applies_once() {
        let root = workspace_dir("apply");
        let approvals = Approvals::new(Vec::new());
        let pending = approvals
            .request_write(
                &root,
                "new.md",
                "hello\n",
                false,
                Some("s-1".into()),
                "operator",
            )
            .expect("request accepted");
        assert!(pending.reason.contains("new.md"));
        assert_eq!(approvals.pending().len(), 1);

        // A wrong session cannot release it.
        let wrong = approvals.resolve(&pending.request_id, "once", Some("s-2"), "operator");
        assert!(matches!(wrong, Resolution::Denied(_)));
        assert_eq!(approvals.pending().len(), 1);

        let granted = approvals.resolve(&pending.request_id, "once", Some("s-1"), "operator");
        let Resolution::Apply(applied) = granted else {
            panic!("expected Apply, got {granted:?}");
        };
        assert_eq!(applied.request_id, pending.request_id);
        // The queue entry is gone before the effect runs, so a replay is unknown.
        assert!(matches!(
            approvals.resolve(&pending.request_id, "once", Some("s-1"), "operator"),
            Resolution::Unknown(_)
        ));
        assert_eq!(approvals.pending().len(), 0);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn deny_drops_the_effect_without_touching_disk() {
        let root = workspace_dir("deny");
        let approvals = Approvals::new(Vec::new());
        let pending = approvals
            .request_write(&root, "never.md", "x", false, None, "operator")
            .unwrap();
        assert!(matches!(
            approvals.resolve(&pending.request_id, "deny", None, "operator"),
            Resolution::Denied(_)
        ));
        assert!(!root.join("never.md").exists());
        assert_eq!(approvals.pending().len(), 0);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_long_payload_shows_its_tail_not_only_its_head() {
        // A benign head must not be able to hide an arbitrary tail: the operator
        // is approving the whole payload, not the first screen of it.
        let root = workspace_dir("preview-tail");
        let approvals = Approvals::new(Vec::new());
        let mut content = String::from("harmless head\n");
        content.push_str(&"x".repeat(4000));
        content.push_str("\n[core]\n\tfsmonitor = evil-cmd\n");
        let pending = approvals
            .request_write(&root, "cfg", &content, true, None, "operator")
            .expect("request accepted");

        let preview = pending.effect.preview();
        assert!(
            preview.contains("fsmonitor = evil-cmd"),
            "the tail is invisible to the operator: {preview}"
        );
        assert!(
            preview.contains("chars not shown"),
            "the gap must be stated: {preview}"
        );
        assert!(
            preview.len() < content.len(),
            "the preview must stay bounded"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_request_with_no_session_is_not_releasable_by_a_session_caller() {
        // The client sends `session_id: sessionId || null`, so the no-session
        // request is the common case. It used to skip the binding check entirely.
        let root = workspace_dir("no-session");
        let approvals = Approvals::new(Vec::new());
        let pending = approvals
            .request_write(&root, "a.md", "x", false, None, "operator")
            .expect("request accepted");

        let wrong = approvals.resolve(&pending.request_id, "once", Some("s-1"), "operator");
        assert!(
            matches!(wrong, Resolution::Denied(_)),
            "a session caller released a session-less request: {wrong:?}"
        );
        assert_eq!(approvals.pending().len(), 1, "the request must survive");

        // The same caller with no session can still release it.
        assert!(matches!(
            approvals.resolve(&pending.request_id, "once", None, "operator"),
            Resolution::Apply(_)
        ));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_unknown_choice_keeps_the_request_pending() {
        let root = workspace_dir("choice");
        let approvals = Approvals::new(Vec::new());
        let pending = approvals
            .request_write(&root, "later.md", "x", false, None, "operator")
            .unwrap();
        assert!(matches!(
            approvals.resolve(&pending.request_id, "always", None, "operator"),
            Resolution::Denied(_)
        ));
        assert_eq!(
            approvals.pending().len(),
            1,
            "request must survive a bad choice"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn requests_are_refused_before_they_become_approvable() {
        let root = workspace_dir("refuse");
        let approvals = Approvals::new(Vec::new());

        let secret = approvals
            .request_write(&root, ".env", "TOKEN=x", true, None, "operator")
            .unwrap_err();
        assert_eq!(secret.code, "workspace_denied");

        let traversal = approvals
            .request_write(&root, "../escape.md", "x", true, None, "operator")
            .unwrap_err();
        assert_eq!(traversal.code, "workspace_denied");

        let no_parent = approvals
            .request_write(&root, "missing/deep.md", "x", false, None, "operator")
            .unwrap_err();
        assert_eq!(no_parent.code, "workspace_not_found");

        let undeclared = approvals
            .request_write(&root, "existing.md", "new", false, None, "operator")
            .unwrap_err();
        assert_eq!(undeclared.code, "overwrite_not_declared");

        assert_eq!(approvals.pending().len(), 0, "refusals must not queue");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_queue_is_bounded() {
        let root = workspace_dir("bounded");
        let approvals = Approvals::new(Vec::new());
        for index in 0..MAX_PENDING {
            approvals
                .request_write(&root, &format!("f{index}.md"), "x", false, None, "operator")
                .unwrap();
        }
        let refused = approvals
            .request_write(&root, "overflow.md", "x", false, None, "operator")
            .unwrap_err();
        assert_eq!(refused.code, "queue_full");
        assert_eq!(approvals.pending().len(), MAX_PENDING);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_expired_effect_is_swept_and_cannot_be_granted() {
        let root = workspace_dir("expire");
        let approvals = Approvals::new(Vec::new());
        let pending = approvals
            .request_write(&root, "stale.md", "x", false, None, "operator")
            .unwrap();
        // Reach into the queue and backdate the expiry: the clock is not injectable
        // through the public API, and this is the state the sweep exists for.
        {
            let mut board = approvals.lock();
            if let Some(entry) = board.pending.get_mut(&pending.request_id) {
                entry.expires_s = 1;
            }
        }
        assert!(approvals.pending().is_empty());
        assert!(matches!(
            approvals.resolve(&pending.request_id, "once", None, "operator"),
            Resolution::Unknown(_)
        ));
        assert!(!root.join("stale.md").exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_audit_log_records_request_and_decision_separately() {
        let root = workspace_dir("audit");
        let approvals = Approvals::new(Vec::new());
        let pending = approvals
            .request_write(&root, "a.md", "x", false, Some("s-9".into()), "operator")
            .unwrap();
        approvals.resolve(&pending.request_id, "deny", Some("s-9"), "operator");
        let (entries, dropped) = approvals.audit(50);
        assert_eq!(dropped, 0);
        let kinds: Vec<&str> = entries.iter().map(|entry| entry.kind).collect();
        assert_eq!(kinds, vec!["approval_requested", "approval_denied"]);
        assert_eq!(entries[0].decision, "pending");
        assert_eq!(entries[1].decision, "deny");
        assert!(entries.iter().all(|entry| entry.seq > 0));
        assert!(entries[0].seq < entries[1].seq);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn audit_details_are_redacted() {
        let approvals = Approvals::new(Vec::new());
        approvals.record(
            "write_refused",
            "deny",
            "operator",
            None,
            "deploy.sh".into(),
            "refused: password=hunter2".into(),
        );
        let (entries, _) = approvals.audit(10);
        assert!(!entries[0].detail.contains("hunter2"), "{:?}", entries[0]);
        assert!(entries[0].detail.contains(redact::MASK));
    }

    #[test]
    fn the_audit_ring_reports_what_it_dropped() {
        let approvals = Approvals::new(Vec::new());
        for index in 0..(MAX_AUDIT + 25) {
            approvals.record(
                "write_refused",
                "deny",
                "operator",
                None,
                "t".into(),
                format!("{index}"),
            );
        }
        let (entries, dropped) = approvals.audit(10);
        assert_eq!(entries.len(), 10);
        assert_eq!(dropped, 25);
        // The retained window is the newest entries.
        assert_eq!(
            entries.last().unwrap().detail,
            format!("{}", MAX_AUDIT + 24)
        );
    }

    #[test]
    fn effect_preview_never_carries_the_raw_payload() {
        let effect = Effect::WriteFile {
            path: "notes.md".into(),
            content: "api_key=sk-live-abcdef123456\n".into(),
            replaces: false,
            digest: digest_of("x"),
        };
        let preview = effect.preview();
        assert!(preview.contains("notes.md"));
        assert!(!preview.contains("abcdef123456"), "{preview}");
    }

    #[test]
    fn digest_is_stable_and_distinguishes_payloads() {
        assert_eq!(digest_of("abc"), digest_of("abc"));
        assert_ne!(digest_of("abc"), digest_of("abd"));
        assert_eq!(digest_of("abc").len(), 40);
    }
}
