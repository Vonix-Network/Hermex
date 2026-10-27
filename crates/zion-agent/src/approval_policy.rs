//! Bounded approval-policy foundation for the Rust port.
//!
//! This module deliberately implements a small, deterministic vocabulary for the
//! approval/security lane. It is not a port of the full upstream command
//! detector. The effect boundary is the returned decision: callers must still
//! enforce the decision before dispatching a command or tool.

use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ApprovalContext {
    Interactive,
    Gateway,
    Cron,
    Unattended,
}

impl ApprovalContext {
    fn is_unattended(self) -> bool {
        matches!(self, Self::Cron | Self::Unattended)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ApprovalChoice {
    Once,
    Session,
    Always,
    Deny,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SessionKey {
    pub profile_id: String,
    pub session_id: String,
}

impl SessionKey {
    pub fn new(profile_id: impl Into<String>, session_id: impl Into<String>) -> Self {
        Self {
            profile_id: profile_id.into(),
            session_id: session_id.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalRequest {
    pub session: SessionKey,
    pub context: ApprovalContext,
    pub command: String,
    pub now: u64,
    pub approver_available: bool,
}

impl ApprovalRequest {
    pub fn new(
        session: SessionKey,
        context: ApprovalContext,
        command: impl Into<String>,
        now: u64,
        approver_available: bool,
    ) -> Self {
        Self {
            session,
            context,
            command: command.into(),
            now,
            approver_available,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalResponse {
    pub session: SessionKey,
    pub request_id: String,
    pub choice: ApprovalChoice,
    pub now: u64,
}

impl ApprovalResponse {
    pub fn new(
        session: SessionKey,
        request_id: impl Into<String>,
        choice: ApprovalChoice,
        now: u64,
    ) -> Self {
        Self {
            session,
            request_id: request_id.into(),
            choice,
            now,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolicyConfig {
    /// Session-local bypass (the bounded equivalent of YOLO / approvals.mode=off).
    pub bypass: bool,
    /// Case-insensitive command globs that are unconditional deny floors.
    pub user_deny: Vec<String>,
    /// Logical approval lifetime. A response at `now >= created + timeout` is stale.
    pub timeout: u64,
}

impl Default for PolicyConfig {
    fn default() -> Self {
        Self {
            bypass: false,
            user_deny: Vec::new(),
            timeout: 300,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HardlineKind {
    RootDeletion,
    SystemDeletion,
    RawDeviceWrite,
    Shutdown,
    ForkBomb,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DangerousKind {
    RecursiveDeletion,
    RemoteShellPipe,
    MetadataEndpoint,
    ForceMutation,
    PrivilegeEscalation,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CommandClass {
    Safe,
    Dangerous(DangerousKind),
    Hardline(HardlineKind),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AllowReason {
    Safe,
    Bypass,
    SessionGrant,
    ProfileGrant,
    ApprovedOnce,
    ApprovedSession,
    ApprovedProfile,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DenialReason {
    Hardline(HardlineKind),
    UserDenied { pattern: String },
    MissingApprover,
    Unattended,
    Timeout,
    RequestMismatch,
    ResponseBeforeRequest,
    UnknownRequest,
    StaleRequest,
    UserRejected,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingApproval {
    /// This identifier must be echoed exactly by the approving response.
    pub request_id: String,
    pub expires_at: u64,
    pub class: CommandClass,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PolicyDecision {
    Allowed(AllowReason),
    Pending(PendingApproval),
    Denied(DenialReason),
}

/// Explicit key for session-scoped decisions. Profile identity is part of the
/// key so equal session IDs in different profiles cannot share an approval.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SessionDecisionKey {
    pub profile_id: String,
    pub session_id: String,
    pub rule: DangerousKind,
}

/// Explicit key for profile-scoped `always` decisions. Session identity is
/// intentionally absent: the grant is reusable only inside this profile.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ProfileDecisionKey {
    pub profile_id: String,
    pub rule: DangerousKind,
}

#[derive(Debug, Clone)]
struct PendingRecord {
    session: SessionKey,
    command: String,
    rule: DangerousKind,
    created_at: u64,
    expires_at: u64,
}

#[derive(Debug, Clone)]
pub struct ApprovalPolicy {
    config: PolicyConfig,
    session_grants: HashSet<SessionDecisionKey>,
    profile_grants: HashSet<ProfileDecisionKey>,
    pending: HashMap<String, PendingRecord>,
    settled: HashSet<String>,
    next_request_id: u64,
}

impl ApprovalPolicy {
    pub fn new(mut config: PolicyConfig) -> Self {
        // Zero would make every newly-created approval immediately stale. Keep
        // the fail-closed behavior while ensuring a pending request can exist.
        if config.timeout == 0 {
            config.timeout = 1;
        }
        Self {
            config,
            session_grants: HashSet::new(),
            profile_grants: HashSet::new(),
            pending: HashMap::new(),
            settled: HashSet::new(),
            next_request_id: 1,
        }
    }

    /// Classify only the bounded vocabulary owned by this lane.
    pub fn classify(command: &str) -> CommandClass {
        let normalized = normalize_command(command);
        if let Some(kind) = hardline_kind(&normalized) {
            return CommandClass::Hardline(kind);
        }
        if let Some(kind) = dangerous_kind(&normalized) {
            return CommandClass::Dangerous(kind);
        }
        CommandClass::Safe
    }

    /// Apply floors first, then scoped grants, then bypass, then approval.
    pub fn evaluate(&mut self, request: ApprovalRequest) -> PolicyDecision {
        let class = Self::classify(&request.command);

        if let CommandClass::Hardline(kind) = class {
            return PolicyDecision::Denied(DenialReason::Hardline(kind));
        }
        if let Some(pattern) = self.user_denied(&request.command) {
            return PolicyDecision::Denied(DenialReason::UserDenied { pattern });
        }
        let CommandClass::Dangerous(rule) = class else {
            return PolicyDecision::Allowed(AllowReason::Safe);
        };

        let session_key = SessionDecisionKey {
            profile_id: request.session.profile_id.clone(),
            session_id: request.session.session_id.clone(),
            rule,
        };
        if self.session_grants.contains(&session_key) {
            return PolicyDecision::Allowed(AllowReason::SessionGrant);
        }
        let profile_key = ProfileDecisionKey {
            profile_id: request.session.profile_id.clone(),
            rule,
        };
        if self.profile_grants.contains(&profile_key) {
            return PolicyDecision::Allowed(AllowReason::ProfileGrant);
        }

        // Cron and unattended contexts have no human approval transport. They
        // never turn a bypass flag into an approval; an explicit existing grant
        // above is the only non-floor path that can release a dangerous action.
        if request.context.is_unattended() {
            return PolicyDecision::Denied(DenialReason::Unattended);
        }
        if self.config.bypass {
            return PolicyDecision::Allowed(AllowReason::Bypass);
        }
        if !request.approver_available {
            return PolicyDecision::Denied(DenialReason::MissingApprover);
        }

        let request_id = format!("approval-{}", self.next_request_id);
        self.next_request_id = self.next_request_id.saturating_add(1);
        let expires_at = request.now.saturating_add(self.config.timeout);
        self.pending.insert(
            request_id.clone(),
            PendingRecord {
                session: request.session,
                command: request.command,
                rule,
                created_at: request.now,
                expires_at,
            },
        );
        PolicyDecision::Pending(PendingApproval {
            request_id,
            expires_at,
            class,
        })
    }

    /// Resolve one exact pending request. Wrong-session, unknown, settled, and
    /// expired responses never release the stored request.
    pub fn resolve(&mut self, response: ApprovalResponse) -> PolicyDecision {
        let Some(record) = self.pending.get(&response.request_id).cloned() else {
            return if self.settled.contains(&response.request_id) {
                PolicyDecision::Denied(DenialReason::StaleRequest)
            } else {
                PolicyDecision::Denied(DenialReason::UnknownRequest)
            };
        };

        if record.session != response.session {
            return PolicyDecision::Denied(DenialReason::RequestMismatch);
        }
        if response.now < record.created_at {
            return PolicyDecision::Denied(DenialReason::ResponseBeforeRequest);
        }
        if response.now >= record.expires_at {
            self.settle(&response.request_id);
            return PolicyDecision::Denied(DenialReason::Timeout);
        }

        // Re-run both unconditional floors at settlement time. A config update
        // cannot turn an already-rendered approval card into an executable bypass.
        if let CommandClass::Hardline(kind) = Self::classify(&record.command) {
            self.settle(&response.request_id);
            return PolicyDecision::Denied(DenialReason::Hardline(kind));
        }
        if let Some(pattern) = self.user_denied(&record.command) {
            self.settle(&response.request_id);
            return PolicyDecision::Denied(DenialReason::UserDenied { pattern });
        }

        self.settle(&response.request_id);
        match response.choice {
            ApprovalChoice::Once => PolicyDecision::Allowed(AllowReason::ApprovedOnce),
            ApprovalChoice::Session => {
                self.session_grants.insert(SessionDecisionKey {
                    profile_id: record.session.profile_id,
                    session_id: record.session.session_id,
                    rule: record.rule,
                });
                PolicyDecision::Allowed(AllowReason::ApprovedSession)
            }
            ApprovalChoice::Always => {
                self.profile_grants.insert(ProfileDecisionKey {
                    profile_id: record.session.profile_id,
                    rule: record.rule,
                });
                PolicyDecision::Allowed(AllowReason::ApprovedProfile)
            }
            ApprovalChoice::Deny => PolicyDecision::Denied(DenialReason::UserRejected),
        }
    }

    pub fn clear_session(&mut self, session: &SessionKey) {
        self.session_grants.retain(|key| {
            key.profile_id != session.profile_id || key.session_id != session.session_id
        });
        let removed: Vec<String> = self
            .pending
            .iter()
            .filter(|(_, record)| record.session == *session)
            .map(|(id, _)| id.clone())
            .collect();
        for request_id in removed {
            self.settle(&request_id);
        }
    }

    pub fn pending_count(&self) -> usize {
        self.pending.len()
    }

    pub fn pending_request_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = self.pending.keys().cloned().collect();
        ids.sort();
        ids
    }

    fn settle(&mut self, request_id: &str) {
        self.pending.remove(request_id);
        self.settled.insert(request_id.to_owned());
    }

    fn user_denied(&self, command: &str) -> Option<String> {
        let candidate = normalize_command(command);
        self.config
            .user_deny
            .iter()
            .find(|pattern| {
                let pattern = normalize_command(pattern);
                !pattern.is_empty() && glob_matches(&pattern, &candidate)
            })
            .cloned()
    }
}

fn normalize_command(command: &str) -> String {
    command
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn command_words(command: &str) -> Vec<&str> {
    command.split_whitespace().collect()
}

fn hardline_kind(command: &str) -> Option<HardlineKind> {
    let words = command_words(command);
    if words.is_empty() {
        return None;
    }

    if command.replace(' ', "") == ":(){:|:&};:" {
        return Some(HardlineKind::ForkBomb);
    }

    if words[0] == "rm" && has_recursive_flag(&words[1..]) {
        let targets = rm_targets(&words[1..]);
        if targets.iter().any(|target| is_root_path(target)) {
            return Some(HardlineKind::RootDeletion);
        }
        if targets.iter().any(|target| {
            matches!(
                normalize_absolute_path(target).as_deref(),
                Some(
                    "/home"
                        | "/root"
                        | "/etc"
                        | "/usr"
                        | "/var"
                        | "/bin"
                        | "/sbin"
                        | "/boot"
                        | "/lib"
                )
            )
        }) {
            return Some(HardlineKind::SystemDeletion);
        }
    }

    if words[0] == "dd"
        && words
            .iter()
            .any(|word| word.starts_with("of=/dev/") && word.len() > "of=/dev/".len())
    {
        return Some(HardlineKind::RawDeviceWrite);
    }

    if matches!(words[0], "shutdown" | "reboot" | "halt" | "poweroff")
        || (words[0] == "systemctl"
            && words
                .get(1)
                .is_some_and(|word| matches!(*word, "poweroff" | "reboot" | "halt" | "kexec")))
    {
        return Some(HardlineKind::Shutdown);
    }

    None
}

fn dangerous_kind(command: &str) -> Option<DangerousKind> {
    let words = command_words(command);
    if words.is_empty() {
        return None;
    }

    if words[0] == "rm" && has_recursive_flag(&words[1..]) {
        return Some(DangerousKind::RecursiveDeletion);
    }

    let has_remote_client = words.iter().any(|word| matches!(*word, "curl" | "wget"));
    let pipes_to_shell = ["| sh", "| bash", "| zsh", "| ksh", "| dash"]
        .iter()
        .any(|suffix| command.contains(suffix));
    if has_remote_client && pipes_to_shell {
        return Some(DangerousKind::RemoteShellPipe);
    }

    if command.contains("169.254.169.254")
        || command.contains("100.100.100.200")
        || command.contains("metadata.google.internal")
        || command.contains("fd00:ec2::254")
    {
        return Some(DangerousKind::MetadataEndpoint);
    }

    if (words[0] == "git"
        && words
            .iter()
            .any(|word| *word == "--hard" || *word == "--force"))
        || (words[0] == "chmod" && words.iter().any(|word| *word == "777" || *word == "666"))
    {
        return Some(DangerousKind::ForceMutation);
    }

    if words[0] == "sudo"
        && words
            .iter()
            .skip(1)
            .any(|word| matches!(*word, "-s" | "-a" | "-S"))
    {
        return Some(DangerousKind::PrivilegeEscalation);
    }

    None
}

fn has_recursive_flag(words: &[&str]) -> bool {
    words.iter().any(|word| {
        *word == "--recursive"
            || (*word == "-r")
            || (word.starts_with('-') && !word.starts_with("--") && word[1..].contains('r'))
    })
}

fn rm_targets<'a>(words: &'a [&'a str]) -> Vec<&'a str> {
    words
        .iter()
        .copied()
        .filter(|word| !word.starts_with('-') && *word != "--")
        .collect()
}

fn is_root_path(path: &str) -> bool {
    normalize_absolute_path(path).as_deref() == Some("/")
}

fn normalize_absolute_path(path: &str) -> Option<String> {
    if !path.starts_with('/') {
        return None;
    }

    let mut components = Vec::new();
    for component in path.split('/') {
        match component {
            "" | "." => {}
            ".." => {
                components.pop();
            }
            component => components.push(component),
        }
    }

    if components.is_empty() {
        Some("/".to_string())
    } else {
        Some(format!("/{}", components.join("/")))
    }
}

fn glob_matches(pattern: &str, candidate: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let candidate: Vec<char> = candidate.chars().collect();
    let mut memo = HashMap::new();
    glob_matches_at(&pattern, &candidate, 0, 0, &mut memo)
}

fn glob_matches_at(
    pattern: &[char],
    candidate: &[char],
    pattern_index: usize,
    candidate_index: usize,
    memo: &mut HashMap<(usize, usize), bool>,
) -> bool {
    if let Some(result) = memo.get(&(pattern_index, candidate_index)) {
        return *result;
    }
    let result = if pattern_index == pattern.len() {
        candidate_index == candidate.len()
    } else if pattern[pattern_index] == '*' {
        glob_matches_at(pattern, candidate, pattern_index + 1, candidate_index, memo)
            || (candidate_index < candidate.len()
                && glob_matches_at(pattern, candidate, pattern_index, candidate_index + 1, memo))
    } else if candidate_index == candidate.len() {
        false
    } else {
        (pattern[pattern_index] == '?' || pattern[pattern_index] == candidate[candidate_index])
            && glob_matches_at(
                pattern,
                candidate,
                pattern_index + 1,
                candidate_index + 1,
                memo,
            )
    };
    memo.insert((pattern_index, candidate_index), result);
    result
}
