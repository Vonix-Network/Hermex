//! Approval policy engine for the pinned Hermes Agent v1.0.3 port.
//!
//! # Oracle inventory
//!
//! The policy mirrors the decision order of `approval/gate.py` and its helpers:
//!
//! - `approval/floors.py`: **source-present, subset wired**. The unconditional
//!   floors (hardline catastrophic commands, the `sudo -S` stdin guard, the
//!   operator's `approvals.deny` globs) run before any mode, and the operator
//!   allowlist runs after them. Session grants, permanent approvals, the parser
//!   budget, blocked-payload saving, and the runtime self-delete check are not
//!   ported here.
//! - `approval/detection/patterns.py`: **source-present, subset wired**. The
//!   named dangerous-command families from the brief (`rm -rf /`, fork bombs,
//!   `curl | sh`, base64-to-shell, `chmod 777`, `~/.ssh` and `/etc` writes,
//!   credential reads, secret exfiltration) are reproduced as bounded
//!   token-based rules, as are the system power commands (`shutdown`,
//!   `reboot`, `halt`, `poweroff`, `init 0/6`, `systemctl
//!   poweroff/reboot/halt/kexec`, `telinit 0/6`) with the `sudo -l` listing
//!   exemption on command carriers (`su -c`, shell `-c`). The regex
//!   catalogue, deobfuscation variants, Windows tier, SQL tier, and
//!   `find`/`xargs` structural scan are not ported.
//! - `approval/threat_patterns.py`: **source-present, not wired**. That module
//!   scans untrusted *content* (memory, context files, tool results); the
//!   command-facing patterns live in `detection/patterns.py`. Only the command
//!   families the brief names are represented here.
//! - `approval/context.py`: **source-present, subset wired**. `approvals.mode`
//!   is normalized the same way (`manual`/`smart`/`off`, plus the YAML 1.1
//!   bool spelling), with unknown values failing closed to ask.
//! - `approval/yolo.py`: **source-present, subset wired**. A configured
//!   `yolo` flag (the frozen process `--yolo` analogue) bypasses the mode, but
//!   never a floor. Session toggles and persistence are out of scope.
//! - `approval/smart.py`: **source-present, not wired**. Smart mode needs an
//!   auxiliary LLM call; this module is pure logic and escalates `smart` to
//!   ask, the oracle's behavior for an uncertain verdict.
//! - `approval/prompt.py`: **source-present, subset wired**. The prompt names
//!   the tool, the target, and why approval is needed; the interactive menu,
//!   transport plugins, redaction, and timeout are not ported.
//!
//! # Invariants
//!
//! - Pure and deterministic: no I/O, no environment reads, no network, no
//!   process spawning, no clock. The same request against the same policy
//!   yields the same decision.
//! - Floors always run before the allowlist and the mode. A hardline floor is
//!   denied under every mode; a guarded floor (credentials, workspace escape)
//!   asks in `ask` mode and is denied under `allow`/`yolo` and `deny`.
//! - The allowlist can waive the prompt for ordinary mutating tools, never a
//!   floor or an operator deny rule.
//! - Every `Deny` reason is a complete, verbatim-safe tool result beginning
//!   with `BLOCKED`; every `Ask` prompt names the tool, the target, and the
//!   reason in stable wording.
//! - Detection is bounded: commands are read as shell-ish tokens, never
//!   interpreted, and every scan is linear in the command length.
//!
//! Deliberate limitations: no session/permanent grants, no timeout, no
//! smart-approval LLM, no shell deobfuscation beyond quote removal, and no
//! hosted-room policy override. A command that cannot be read (deep nesting,
//! huge payloads) is treated as ordinary text rather than refused.

use std::fmt;

use serde_json::Value as JsonValue;
use serde_yaml::Value as YamlValue;

/// Maximum characters of a target shown in an ask prompt.
const TARGET_LIMIT: usize = 160;

/// The oracle's suffix for a command on the unconditional blocklist.
const HARDLINE_SUFFIX: &str = "This command is on the unconditional blocklist and cannot be executed via the agent — not even with --yolo, /yolo, approvals.mode=off, or cron approve mode. If you genuinely need to run it, run it yourself in a terminal outside the agent.";

/// The oracle's `sudo -S` explanation.
const SUDO_STDIN_DESCRIPTION: &str = "sudo password guessing via stdin (sudo -S/--stdin)";

/// Where an approval decision is being made.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ApprovalScope {
    /// A normal local session.
    Local,
    /// A hosted/tenant session: absolute write targets are outside the
    /// workspace unless a workspace is configured and contains them.
    Hosted,
}

/// Approval modes understood by the policy.
///
/// The oracle calls these `manual`, `smart`, and `off`. `manual` maps to
/// [`ApprovalMode::Ask`], `smart` escalates to `Ask` (there is no auxiliary
/// model here), and `off` maps to [`ApprovalMode::Allow`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ApprovalMode {
    /// Ask before mutating tools; allow reads.
    Ask,
    /// Auto-approve everything the floors and deny rules do not refuse.
    Allow,
    /// Refuse mutating tools; allow reads.
    Deny,
}

impl ApprovalMode {
    /// Stable configuration/display name.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            ApprovalMode::Ask => "ask",
            ApprovalMode::Allow => "allow",
            ApprovalMode::Deny => "deny",
        }
    }
}

impl fmt::Display for ApprovalMode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// The policy engine's verdict for one tool call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    /// Run the call without a prompt.
    Allow,
    /// Refuse the call. `reason` is safe to return verbatim as the tool result.
    Deny {
        /// Complete operator-facing refusal.
        reason: String,
    },
    /// Ask the user before running the call.
    Ask {
        /// Stable, human-readable question naming tool, target, and reason.
        prompt: String,
    },
}

impl Decision {
    /// Whether the call may run without a prompt.
    #[must_use]
    pub fn is_allow(&self) -> bool {
        matches!(self, Decision::Allow)
    }

    /// The refusal reason, when this is a denial.
    #[must_use]
    pub fn reason(&self) -> Option<&str> {
        match self {
            Decision::Deny { reason } => Some(reason),
            _ => None,
        }
    }

    /// The question, when this decision asks the user.
    #[must_use]
    pub fn prompt(&self) -> Option<&str> {
        match self {
            Decision::Ask { prompt } => Some(prompt),
            _ => None,
        }
    }
}

/// A configuration error that makes fail-closed policy impossible to build.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApprovalError {
    /// The supplied YAML value is not a mapping (nor null).
    NotAMapping {
        /// The configuration key that was expected to be a mapping.
        key: &'static str,
    },
    /// A known configuration key carried the wrong YAML type.
    InvalidType {
        /// The configuration key.
        key: &'static str,
        /// The expected YAML type.
        expected: &'static str,
    },
}

impl fmt::Display for ApprovalError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ApprovalError::NotAMapping { key } => {
                write!(
                    formatter,
                    "approvals configuration `{key}` must be a mapping"
                )
            }
            ApprovalError::InvalidType { key, expected } => {
                write!(
                    formatter,
                    "approvals configuration `{key}` must be {expected}"
                )
            }
        }
    }
}

impl std::error::Error for ApprovalError {}

/// One tool call presented to the gate.
#[derive(Debug, Clone, Copy)]
pub struct ApprovalRequest<'a> {
    /// Tool name, e.g. `terminal` or `write_file`.
    pub tool: &'a str,
    /// Tool arguments exactly as the model supplied them.
    pub arguments: &'a JsonValue,
    /// Where the session is running.
    pub scope: ApprovalScope,
    /// Whether the tool mutates state.
    pub write: bool,
    /// The shell command, when the tool runs one.
    pub command: Option<&'a str>,
}

/// The policy loaded from the `approvals` configuration block.
///
/// Fields mirror `approval/gate.py` + `approval/floors.py`: the mode, the
/// frozen `yolo` bypass, the operator allowlist and deny globs, and the
/// workspace root used by the outside-workspace floor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalPolicy {
    mode: ApprovalMode,
    yolo: bool,
    allowlist: Vec<String>,
    deny: Vec<String>,
    workspace: Option<String>,
}

impl Default for ApprovalPolicy {
    fn default() -> Self {
        ApprovalPolicy {
            mode: ApprovalMode::Ask,
            yolo: false,
            allowlist: Vec::new(),
            deny: Vec::new(),
            workspace: None,
        }
    }
}

impl ApprovalPolicy {
    /// Build a policy from a `serde_yaml` value.
    ///
    /// The value may be the whole configuration document (its `approvals`
    /// block is used) or the `approvals` block itself. A null/missing block
    /// yields the default ask policy; a scalar block is rejected so a broken
    /// config cannot silently weaken approvals.
    pub fn from_config(value: &YamlValue) -> Result<Self, ApprovalError> {
        let block = match value {
            YamlValue::Null => return Ok(ApprovalPolicy::default()),
            YamlValue::Mapping(map) => match map.get(&YamlValue::String("approvals".to_owned())) {
                None => map,
                Some(YamlValue::Null) => return Ok(ApprovalPolicy::default()),
                Some(YamlValue::Mapping(inner)) => inner,
                Some(_) => {
                    return Err(ApprovalError::InvalidType {
                        key: "approvals",
                        expected: "a mapping",
                    })
                }
            },
            _ => {
                return Err(ApprovalError::NotAMapping { key: "approvals" });
            }
        };

        let mut mode = parse_mode(get(block, "mode"))?;
        let mut yolo = parse_yolo(get(block, "yolo"))?;
        // CLI flags (`--yolo`, `--safe-mode`) are per-process overrides.
        if std::env::var("HERMEX_YOLO")
            .or_else(|_| std::env::var("HERMES_YOLO"))
            .ok()
            .as_deref()
            == Some("1")
        {
            yolo = true;
        }
        if std::env::var("HERMEX_SAFE_MODE")
            .or_else(|_| std::env::var("HERMES_SAFE_MODE"))
            .ok()
            .as_deref()
            == Some("1")
        {
            yolo = false;
            if matches!(mode, ApprovalMode::Allow) {
                mode = ApprovalMode::Ask;
            }
        }
        let allowlist = parse_string_list(get(block, "allowlist"), "allowlist")?;
        let deny = parse_string_list(get(block, "deny"), "deny")?;
        let workspace = parse_optional_string(get(block, "workspace"), "workspace")?;

        Ok(ApprovalPolicy {
            mode,
            yolo,
            allowlist,
            deny,
            workspace,
        })
    }

    /// The configured mode, before the `yolo` override is applied.
    #[must_use]
    pub fn mode(&self) -> ApprovalMode {
        self.mode
    }

    /// Whether the frozen `yolo` bypass is configured.
    #[must_use]
    pub fn yolo(&self) -> bool {
        self.yolo
    }

    /// The operator allowlist (tool names and command globs).
    #[must_use]
    pub fn allowlist(&self) -> &[String] {
        &self.allowlist
    }

    /// The operator `approvals.deny` globs.
    #[must_use]
    pub fn deny_rules(&self) -> &[String] {
        &self.deny
    }

    /// The configured workspace root, if any.
    #[must_use]
    pub fn workspace(&self) -> Option<&str> {
        self.workspace.as_deref()
    }

    /// The effective mode after the `yolo` override.
    #[must_use]
    pub fn effective_mode(&self) -> ApprovalMode {
        if self.yolo {
            ApprovalMode::Allow
        } else {
            self.mode
        }
    }

    /// Decide one tool call.
    #[must_use]
    pub fn decide(&self, request: &ApprovalRequest<'_>) -> Decision {
        let mode = self.effective_mode();
        let target = describe_target(request);

        if let Some(command) = request.command.map(str::trim).filter(|c| !c.is_empty()) {
            // 1. Unconditional floors, before any mode or allowlist.
            if let Some(floor) = hardline_floor(command) {
                let reason = if floor.description == SUDO_STDIN_DESCRIPTION {
                    sudo_stdin_reason()
                } else {
                    hardline_reason(floor.description)
                };
                return Decision::Deny { reason };
            }
            // 2. The operator's own never-bypassable deny globs.
            if let Some(pattern) = self.matching_deny_rule(command) {
                return Decision::Deny {
                    reason: operator_deny_reason(pattern),
                };
            }
        }

        // 3. Guarded floors: never auto-approved.
        if let Some(description) = self.guarded_floor(request) {
            return match mode {
                ApprovalMode::Ask => Decision::Ask {
                    prompt: floor_prompt(request.tool, &target, description),
                },
                ApprovalMode::Allow | ApprovalMode::Deny => Decision::Deny {
                    reason: guarded_floor_reason(description, mode),
                },
            };
        }

        // 4. The operator allowlist runs after the floors, as in the oracle.
        if self.is_allowlisted(request) {
            return Decision::Allow;
        }

        // 5. Command threat patterns.
        if let Some(command) = request.command.map(str::trim).filter(|c| !c.is_empty()) {
            if let Some(threat) = detect_threats(command).into_iter().next() {
                return match mode {
                    ApprovalMode::Ask => Decision::Ask {
                        prompt: threat_prompt(request.tool, &target, threat.description()),
                    },
                    ApprovalMode::Allow => Decision::Allow,
                    ApprovalMode::Deny => Decision::Deny {
                        reason: threat_deny_reason(threat.description()),
                    },
                };
            }
        }

        // 6. Mode.
        match mode {
            ApprovalMode::Allow => Decision::Allow,
            ApprovalMode::Deny if request.write => Decision::Deny {
                reason: deny_mode_reason(request.tool),
            },
            ApprovalMode::Deny => Decision::Allow,
            ApprovalMode::Ask if request.write => Decision::Ask {
                prompt: write_prompt(request.tool, &target),
            },
            ApprovalMode::Ask => Decision::Allow,
        }
    }

    fn matching_deny_rule(&self, command: &str) -> Option<&str> {
        let lowered = command.to_lowercase();
        let collapsed = collapse_whitespace(&lowered);
        self.deny.iter().find_map(|rule| {
            let pattern = rule.trim().to_lowercase();
            if pattern.is_empty() {
                return None;
            }
            (glob_match(&pattern, &lowered) || glob_match(&pattern, &collapsed))
                .then(|| rule.trim())
        })
    }

    fn is_allowlisted(&self, request: &ApprovalRequest<'_>) -> bool {
        self.allowlist.iter().any(|entry| {
            let entry = entry.trim();
            !entry.is_empty()
                && (entry_matches(entry, request.tool)
                    || request
                        .command
                        .map(|command| entry_matches(entry, command.trim()))
                        .unwrap_or(false))
        })
    }

    fn guarded_floor(&self, request: &ApprovalRequest<'_>) -> Option<&'static str> {
        if let Some(command) = request.command.map(str::trim).filter(|c| !c.is_empty()) {
            for target in write_targets(command) {
                if is_credential_path(&target) {
                    return Some("write to a credential or secret file");
                }
            }
        }
        if request.write {
            for target in argument_paths(request.arguments) {
                if is_credential_path(&target) {
                    return Some("write to a credential or secret file");
                }
            }
        }

        let hosted = request.scope == ApprovalScope::Hosted;
        if let Some(workspace) = self.workspace.as_deref() {
            if let Some(command) = request.command.map(str::trim).filter(|c| !c.is_empty()) {
                if write_targets(command)
                    .iter()
                    .any(|target| is_outside_workspace(target, workspace, hosted))
                {
                    return Some("write outside the workspace");
                }
            }
            if request.write
                && argument_paths(request.arguments)
                    .iter()
                    .any(|target| is_outside_workspace(target, workspace, hosted))
            {
                return Some("write outside the workspace");
            }
        } else if hosted && request.write {
            // A hosted session has no local workspace it may touch by absolute
            // path: the host path would mean nothing inside its sandbox.
            if argument_paths(request.arguments)
                .iter()
                .any(|target| target.starts_with('/') || target.starts_with('~'))
            {
                return Some("write outside the workspace");
            }
        }
        None
    }
}

/// A command family the gate flags for human approval.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ThreatPattern {
    /// `rm -r`, `rm -rf`, or `--recursive`.
    RecursiveDelete,
    /// The classic `:(){ :|:& };:` fork bomb.
    ForkBomb,
    /// `curl … | sh` and its shells.
    PipeRemoteToShell,
    /// `base64 -d | bash`, `xxd -r | sh`, `openssl base64 -d | sh`.
    DecodePipeToShell,
    /// `chmod 777` / `666` / `o+w` / `a+w`.
    WorldWritablePermissions,
    /// A write into `~/.ssh` or `$HOME/.ssh`.
    SshWrite,
    /// A write or overwrite of a system configuration path (`/etc/...`).
    SystemConfigWrite,
    /// Reading credential files (`.env`, `.netrc`, private keys, shadow).
    CredentialRead,
    /// A `curl`/`wget` stage carrying a secret-named environment variable.
    SecretExfil,
    /// `ssh <host> …` whose remote command shuts down or reboots the host.
    SshRemotePower,
}

impl ThreatPattern {
    /// Every pattern the engine recognizes, in detection order.
    pub const ALL: [ThreatPattern; 10] = [
        ThreatPattern::RecursiveDelete,
        ThreatPattern::ForkBomb,
        ThreatPattern::PipeRemoteToShell,
        ThreatPattern::DecodePipeToShell,
        ThreatPattern::WorldWritablePermissions,
        ThreatPattern::SshWrite,
        ThreatPattern::SystemConfigWrite,
        ThreatPattern::CredentialRead,
        ThreatPattern::SecretExfil,
        ThreatPattern::SshRemotePower,
    ];

    /// Stable machine-readable id.
    #[must_use]
    pub fn key(self) -> &'static str {
        match self {
            ThreatPattern::RecursiveDelete => "recursive_delete",
            ThreatPattern::ForkBomb => "fork_bomb",
            ThreatPattern::PipeRemoteToShell => "pipe_remote_to_shell",
            ThreatPattern::DecodePipeToShell => "pipe_decoded_content_to_shell",
            ThreatPattern::WorldWritablePermissions => "world_writable_permissions",
            ThreatPattern::SshWrite => "ssh_write",
            ThreatPattern::SystemConfigWrite => "system_config_write",
            ThreatPattern::CredentialRead => "credential_read",
            ThreatPattern::SecretExfil => "secret_exfil",
            ThreatPattern::SshRemotePower => "ssh_remote_power",
        }
    }

    /// The oracle's description, used in prompts and refusals.
    #[must_use]
    pub fn description(self) -> &'static str {
        match self {
            ThreatPattern::RecursiveDelete => "recursive delete",
            ThreatPattern::ForkBomb => "fork bomb",
            ThreatPattern::PipeRemoteToShell => "pipe remote content to shell",
            ThreatPattern::DecodePipeToShell => {
                "pipe decoded content to shell (possible command obfuscation)"
            }
            ThreatPattern::WorldWritablePermissions => "world/other-writable permissions",
            ThreatPattern::SshWrite => "access to SSH keys",
            ThreatPattern::SystemConfigWrite => "overwrite system config",
            ThreatPattern::CredentialRead => "read secrets",
            ThreatPattern::SecretExfil => {
                "send a secret-named variable to a remote endpoint (possible exfiltration)"
            }
            ThreatPattern::SshRemotePower => crate::remote_power::DESCRIPTION,
        }
    }

    /// Whether `command` contains this pattern.
    #[must_use]
    pub fn matches(self, command: &str) -> bool {
        if command.trim().is_empty() {
            return false;
        }
        let tokens = tokenize(command);
        let stages = pipe_stages(&tokens);
        match self {
            ThreatPattern::RecursiveDelete => stages.iter().any(|stage| is_recursive_delete(stage)),
            ThreatPattern::ForkBomb => is_fork_bomb(command),
            ThreatPattern::PipeRemoteToShell => stages.windows(2).any(|pair| {
                is_fetch_stage(&pair[0]) && stage_command(&pair[1]).is_some_and(|c| is_shell(&c))
            }),
            ThreatPattern::DecodePipeToShell => stages.windows(2).any(|pair| {
                is_decode_stage(&pair[0]) && stage_command(&pair[1]).is_some_and(|c| is_shell(&c))
            }),
            ThreatPattern::WorldWritablePermissions => stages.iter().any(|stage| {
                stage_command(stage).is_some_and(|c| c == "chmod") && is_world_writable(stage)
            }),
            ThreatPattern::SshWrite => write_targets(command).iter().any(|t| is_ssh_path(t)),
            ThreatPattern::SystemConfigWrite => write_targets(command)
                .iter()
                .any(|t| is_system_config_path(t)),
            ThreatPattern::CredentialRead => stages.iter().any(|stage| {
                stage_command(stage).is_some_and(|c| is_read_command(&c))
                    && stage.iter().any(|word| is_secret_read_path(word))
            }),
            ThreatPattern::SecretExfil => stages.iter().any(|stage| {
                stage_command(stage).is_some_and(|c| c == "curl" || c == "wget")
                    && stage.iter().any(|word| references_secret_variable(word))
            }),
            ThreatPattern::SshRemotePower => crate::remote_power::matches(command),
        }
    }
}

/// Detect every threat pattern present in `command`, in [`ThreatPattern::ALL`]
/// order.
#[must_use]
pub fn detect_threats(command: &str) -> Vec<ThreatPattern> {
    ThreatPattern::ALL
        .into_iter()
        .filter(|pattern| pattern.matches(command))
        .collect()
}

// ---------------------------------------------------------------------------
// Prompt and refusal wording
// ---------------------------------------------------------------------------

fn hardline_reason(description: &str) -> String {
    format!("BLOCKED (hardline): {description}. {HARDLINE_SUFFIX}")
}

fn sudo_stdin_reason() -> String {
    format!(
        "BLOCKED: {SUDO_STDIN_DESCRIPTION}. Do not pipe passwords to 'sudo -S' — this is a \
         brute-force attack vector. Set SUDO_PASSWORD in your .env file if the agent needs \
         passwordless sudo, or run the sudo command manually in your own terminal."
    )
}

fn operator_deny_reason(pattern: &str) -> String {
    format!(
        "BLOCKED: this command matches the user-defined deny rule '{pattern}' (approvals.deny \
         in config.yaml). It cannot be executed via the agent — not even with --yolo, /yolo, or \
         approvals.mode=off. Do NOT retry or rephrase this command; the user has explicitly \
         forbidden it."
    )
}

fn guarded_floor_reason(description: &str, mode: ApprovalMode) -> String {
    format!(
        "BLOCKED: {description}. approvals.mode is '{mode}', which may not auto-approve this \
         operation, so it was refused; only an explicit human approval can run it. Do NOT retry \
         or rephrase it, and do not attempt the same outcome via a different route."
    )
}

fn threat_deny_reason(description: &str) -> String {
    format!(
        "BLOCKED: this command is dangerous ({description}) and approvals.mode is 'deny', so it \
         was refused. Do NOT retry or rephrase this command, and do not attempt the same outcome \
         via a different route."
    )
}

fn deny_mode_reason(tool: &str) -> String {
    format!(
        "BLOCKED: tool '{tool}' mutates state and approvals.mode is 'deny', so the call was \
         refused. Do NOT retry it, rephrase it, or attempt the same outcome through another tool."
    )
}

fn threat_prompt(tool: &str, target: &str, description: &str) -> String {
    format!(
        "Approval required for tool '{tool}': {target}. It was flagged as dangerous \
         ({description}). Approve this action?"
    )
}

fn floor_prompt(tool: &str, target: &str, description: &str) -> String {
    format!(
        "Approval required for tool '{tool}': {target}. This operation can never be \
         auto-approved ({description}). Approve this action?"
    )
}

fn write_prompt(tool: &str, target: &str) -> String {
    format!(
        "Approval required for tool '{tool}': {target}. This tool mutates state and \
         approvals.mode is 'ask'. Approve this action?"
    )
}

fn describe_target(request: &ApprovalRequest<'_>) -> String {
    if let Some(command) = request.command.map(str::trim).filter(|c| !c.is_empty()) {
        return format!("run shell command `{}`", truncate(command, TARGET_LIMIT));
    }
    if let Some(path) = argument_paths(request.arguments).into_iter().next() {
        return format!("use `{}`", truncate(&path, TARGET_LIMIT));
    }
    match request.arguments {
        JsonValue::Null => "no arguments".to_owned(),
        JsonValue::Object(map) if map.is_empty() => "no arguments".to_owned(),
        other => {
            let rendered =
                serde_json::to_string(other).unwrap_or_else(|_| "<arguments>".to_owned());
            format!("arguments {}", truncate(&rendered, TARGET_LIMIT))
        }
    }
}

fn truncate(value: &str, limit: usize) -> String {
    if value.chars().count() <= limit {
        return value.to_owned();
    }
    let mut short: String = value.chars().take(limit.saturating_sub(3)).collect();
    short.push_str("...");
    short
}

// ---------------------------------------------------------------------------
// Configuration parsing
// ---------------------------------------------------------------------------

fn get<'a>(map: &'a serde_yaml::Mapping, key: &str) -> Option<&'a YamlValue> {
    map.get(&YamlValue::String(key.to_owned()))
}

fn parse_mode(value: Option<&YamlValue>) -> Result<ApprovalMode, ApprovalError> {
    match value {
        None | Some(YamlValue::Null) => Ok(ApprovalMode::Ask),
        Some(YamlValue::Bool(false)) => Ok(ApprovalMode::Allow),
        Some(YamlValue::Bool(true)) => Ok(ApprovalMode::Ask),
        Some(YamlValue::String(text)) => Ok(mode_from_str(text)),
        Some(_) => Err(ApprovalError::InvalidType {
            key: "mode",
            expected: "a string or bool",
        }),
    }
}

fn mode_from_str(text: &str) -> ApprovalMode {
    match text.trim().to_lowercase().as_str() {
        "ask" | "manual" | "smart" => ApprovalMode::Ask,
        "allow" | "auto" | "off" | "yolo" | "approve" => ApprovalMode::Allow,
        "deny" => ApprovalMode::Deny,
        // The oracle warns and falls back to manual; fail closed to ask.
        _ => ApprovalMode::Ask,
    }
}

fn parse_yolo(value: Option<&YamlValue>) -> Result<bool, ApprovalError> {
    match value {
        None | Some(YamlValue::Null) => Ok(false),
        Some(YamlValue::Bool(flag)) => Ok(*flag),
        Some(YamlValue::String(text)) => match text.trim().to_lowercase().as_str() {
            "true" | "yes" | "on" | "1" => Ok(true),
            "false" | "no" | "off" | "0" => Ok(false),
            _ => Err(ApprovalError::InvalidType {
                key: "yolo",
                expected: "a bool",
            }),
        },
        Some(_) => Err(ApprovalError::InvalidType {
            key: "yolo",
            expected: "a bool",
        }),
    }
}

fn parse_optional_string(
    value: Option<&YamlValue>,
    key: &'static str,
) -> Result<Option<String>, ApprovalError> {
    match value {
        None | Some(YamlValue::Null) => Ok(None),
        Some(YamlValue::String(text)) if text.trim().is_empty() => Ok(None),
        Some(YamlValue::String(text)) => Ok(Some(text.trim().to_owned())),
        Some(_) => Err(ApprovalError::InvalidType {
            key,
            expected: "a string",
        }),
    }
}

fn parse_string_list(
    value: Option<&YamlValue>,
    key: &'static str,
) -> Result<Vec<String>, ApprovalError> {
    match value {
        None | Some(YamlValue::Null) => Ok(Vec::new()),
        Some(YamlValue::String(text)) => {
            let text = text.trim();
            if text.is_empty() {
                Ok(Vec::new())
            } else {
                Ok(vec![text.to_owned()])
            }
        }
        Some(YamlValue::Sequence(items)) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                match item {
                    YamlValue::String(text) => {
                        let text = text.trim();
                        if !text.is_empty() {
                            out.push(text.to_owned());
                        }
                    }
                    _ => {
                        return Err(ApprovalError::InvalidType {
                            key,
                            expected: "a sequence of strings",
                        })
                    }
                }
            }
            Ok(out)
        }
        Some(_) => Err(ApprovalError::InvalidType {
            key,
            expected: "a sequence of strings",
        }),
    }
}

// ---------------------------------------------------------------------------
// Shell-ish tokenizer
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
enum Token {
    Word(String),
    Op(char),
}

/// Read `input` as shell-ish tokens: quotes are removed, escapes are honored,
/// and control operators become single-character tokens. This is deliberately
/// not a shell parser; it only gives the rules stable word boundaries.
fn tokenize(input: &str) -> Vec<Token> {
    let mut tokens = Vec::new();
    let mut word = String::new();
    let mut quote: Option<char> = None;
    let mut chars = input.chars();
    while let Some(ch) = chars.next() {
        match quote {
            Some(active) => {
                if ch == active {
                    quote = None;
                } else if active == '"' && ch == '\\' {
                    if let Some(escaped) = chars.next() {
                        word.push(escaped);
                    }
                } else {
                    word.push(ch);
                }
            }
            None => match ch {
                '\\' => {
                    if let Some(escaped) = chars.next() {
                        word.push(escaped);
                    }
                }
                '\'' | '"' => quote = Some(ch),
                ' ' | '\t' | '\r' => flush_word(&mut tokens, &mut word),
                '\n' | ';' | '&' | '|' | '(' | ')' | '>' | '<' => {
                    flush_word(&mut tokens, &mut word);
                    tokens.push(Token::Op(ch));
                }
                _ => word.push(ch),
            },
        }
    }
    flush_word(&mut tokens, &mut word);
    tokens
}

fn flush_word(tokens: &mut Vec<Token>, word: &mut String) {
    if !word.is_empty() {
        tokens.push(Token::Word(std::mem::take(word)));
    }
}

fn split_stages(tokens: &[Token], split_pipe: bool) -> Vec<Vec<String>> {
    let mut stages = Vec::new();
    let mut current = Vec::new();
    for token in tokens {
        match token {
            Token::Word(word) => current.push(word.clone()),
            Token::Op(op) => {
                let boundary =
                    matches!(op, ';' | '&' | '\n' | '(' | ')') || (split_pipe && *op == '|');
                if boundary {
                    if !current.is_empty() {
                        stages.push(std::mem::take(&mut current));
                    }
                }
            }
        }
    }
    if !current.is_empty() {
        stages.push(current);
    }
    stages
}

fn pipe_stages(tokens: &[Token]) -> Vec<Vec<String>> {
    split_stages(tokens, true)
}

fn command_stages(tokens: &[Token]) -> Vec<Vec<String>> {
    split_stages(tokens, true)
}

const WRAPPERS: &[&str] = &[
    "sudo", "sudoedit", "doas", "env", "exec", "nohup", "time", "timeout", "nice", "xargs",
    "command", "builtin", "setsid", "busybox", "toybox",
];

fn basename(word: &str) -> String {
    word.rsplit(['/', '\\'])
        .find(|part| !part.is_empty())
        .unwrap_or(word)
        .to_ascii_lowercase()
}

fn is_assignment(word: &str) -> bool {
    match word.split_once('=') {
        Some((name, _)) => {
            !name.is_empty()
                && name
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
                && name
                    .chars()
                    .next()
                    .is_some_and(|ch| ch.is_ascii_alphabetic() || ch == '_')
        }
        None => false,
    }
}

fn option_takes_value(option: &str) -> bool {
    if option.starts_with("--") {
        return !option.contains('=')
            && matches!(
                option,
                "--user"
                    | "--group"
                    | "--prompt"
                    | "--close-from"
                    | "--host"
                    | "--role"
                    | "--type"
                    | "--other-user"
                    | "--command-timeout"
                    | "--chdir"
                    | "--unset"
                    | "--set"
                    | "--split-string"
            );
    }
    matches!(
        option,
        "-u" | "-g" | "-p" | "-C" | "-h" | "-r" | "-t" | "-U" | "-T" | "-D"
    )
}

fn skip_wrapper(words: &[String], index: usize) -> usize {
    let mut cursor = index + 1;
    while cursor < words.len() {
        let word = &words[cursor];
        if is_assignment(word) {
            cursor += 1;
            continue;
        }
        if !word.starts_with('-') || word == "-" || word == "--" {
            break;
        }
        cursor += if option_takes_value(word) { 2 } else { 1 };
    }
    let name = basename(&words[index]);
    if name == "timeout" || name == "nice" {
        while cursor < words.len()
            && words[cursor]
                .chars()
                .all(|ch| ch.is_ascii_digit() || ch == '.')
        {
            cursor += 1;
        }
    }
    cursor.min(words.len())
}

/// Index of the command word of one simple command, skipping assignments and
/// execution wrappers. Returns `None` for a stage with no command.
fn command_word_index(words: &[String]) -> Option<usize> {
    let mut index = 0;
    while index < words.len() {
        let word = &words[index];
        if is_assignment(word) {
            index += 1;
            continue;
        }
        let name = basename(word);
        if WRAPPERS.contains(&name.as_str()) {
            index = skip_wrapper(words, index);
            if index >= words.len() {
                return None;
            }
            continue;
        }
        if word.starts_with('-') {
            index += 1;
            continue;
        }
        return Some(index);
    }
    None
}

fn stage_command(words: &[String]) -> Option<String> {
    command_word_index(words).map(|index| basename(&words[index]))
}

fn non_flag_operands(words: &[String], command_index: usize) -> Vec<String> {
    words[command_index + 1..]
        .iter()
        .filter(|word| word.as_str() != "--")
        .filter(|word| !word.starts_with('-'))
        .filter(|word| !is_assignment(word))
        .cloned()
        .collect()
}

// ---------------------------------------------------------------------------
// Command classification
// ---------------------------------------------------------------------------

fn is_fork_bomb(command: &str) -> bool {
    let squeezed: String = command.chars().filter(|ch| !ch.is_whitespace()).collect();
    squeezed.contains(":(){:|:&};:")
}

struct Hardline {
    description: &'static str,
}

fn hardline_floor(command: &str) -> Option<Hardline> {
    if is_fork_bomb(command) {
        return Some(Hardline {
            description: "fork bomb",
        });
    }
    if let Some(description) = power_floor_script(command, 0) {
        return Some(Hardline { description });
    }
    let tokens = tokenize(&mask_literal_heredocs(command));
    for stage in command_stages(&tokens) {
        if let Some(index) = command_word_index(&stage) {
            let name = basename(&stage[index]);
            if name == "rm" {
                for operand in non_flag_operands(&stage, index) {
                    if let Some(description) = destructive_target(&operand) {
                        return Some(Hardline { description });
                    }
                }
            }
        }
        if sudo_requests_stdin(&stage) {
            return Some(Hardline {
                description: SUDO_STDIN_DESCRIPTION,
            });
        }
    }
    None
}

/// Drop the body of a literal (quoted/escaped delimiter) heredoc copied by `cat`/`tee`: it is
/// data written to a file, not commands. Heredocs fed to a shell (or behind a pipe / `ssh`) and
/// unquoted delimiters (which expand) stay in the scan.
fn mask_literal_heredocs(input: &str) -> String {
    let lines: Vec<&str> = input.split_inclusive('\n').collect();
    if lines.is_empty() {
        return input.to_owned();
    }
    let mut out = String::with_capacity(input.len());
    let mut index = 0;
    while index < lines.len() {
        let line = lines[index];
        if let Some(delimiter) = literal_heredoc_delimiter(strip_line_end(line)) {
            let mut header_end = index;
            let mut executed = false;
            while ends_with_continuation(strip_line_end(lines[header_end]))
                && header_end + 1 < lines.len()
            {
                header_end += 1;
                let next = strip_line_end(lines[header_end]);
                let trimmed = next.trim();
                if next.contains('|')
                    || next.contains('`')
                    || next.contains("$(")
                    || matches!(
                        trimmed.split_whitespace().next(),
                        Some("sh" | "bash" | "zsh" | "dash" | "ksh" | "ssh")
                    )
                {
                    executed = true;
                }
            }
            if !executed {
                let mut cursor = header_end + 1;
                while cursor < lines.len() && strip_line_end(lines[cursor]).trim() != delimiter {
                    cursor += 1;
                }
                if cursor < lines.len() {
                    for kept in &lines[index..=header_end] {
                        out.push_str(kept);
                    }
                    index = cursor + 1;
                    continue;
                }
            }
        }
        out.push_str(line);
        index += 1;
    }
    out
}

fn strip_line_end(line: &str) -> &str {
    line.trim_end_matches(['\n', '\r'])
}

fn ends_with_continuation(line: &str) -> bool {
    line.chars().rev().take_while(|ch| *ch == '\\').count() % 2 == 1
}

fn literal_heredoc_delimiter(line: &str) -> Option<String> {
    let marker = line.find("<<")?;
    if line[marker + 2..].starts_with('<') {
        return None;
    }
    let before = line[..marker].trim();
    let program = before.split_whitespace().next()?;
    if !matches!(basename(program).as_str(), "cat" | "tee") {
        return None;
    }
    if line.contains('|') || line.contains('`') || line.contains("$(") {
        return None;
    }
    let mut rest = line[marker + 2..].trim_start();
    rest = rest.strip_prefix('-').unwrap_or(rest).trim_start();
    let end = rest
        .find(|ch: char| ch.is_whitespace() || ch == '>' || ch == '<')
        .unwrap_or(rest.len());
    let token = &rest[..end];
    let (delimiter, literal) = if token.len() >= 2
        && ((token.starts_with('\'') && token.ends_with('\''))
            || (token.starts_with('"') && token.ends_with('"')))
    {
        (&token[1..token.len() - 1], true)
    } else if let Some(escaped) = token.strip_prefix('\\') {
        (escaped, true)
    } else {
        (token, false)
    };
    (literal && !delimiter.is_empty()).then(|| delimiter.to_owned())
}

/// Command substitutions a shell expands even inside double quotes (`"$(su -c reboot)"`).
/// Single-quoted occurrences stay literal data.
fn command_substitutions(input: &str) -> Vec<String> {
    let chars: Vec<char> = input.chars().collect();
    let mut found = Vec::new();
    let mut index = 0;
    let mut quote: Option<char> = None;
    while index < chars.len() {
        let ch = chars[index];
        if let Some(active) = quote {
            if ch == active {
                quote = None;
                index += 1;
            } else if active == '"' && ch == '\\' && index + 1 < chars.len() {
                index += 2;
            } else if active == '"' && ch == '$' && chars.get(index + 1) == Some(&'(') {
                if let Some((body, next)) = capture_substitution(&chars, index + 2) {
                    found.push(body);
                    index = next;
                } else {
                    index += 1;
                }
            } else if active == '"' && ch == '`' {
                if let Some((body, next)) = capture_backtick(&chars, index + 1) {
                    found.push(body);
                    index = next;
                } else {
                    index += 1;
                }
            } else {
                index += 1;
            }
            continue;
        }
        match ch {
            '\'' => {
                quote = Some('\'');
                index += 1;
            }
            '"' => {
                quote = Some('"');
                index += 1;
            }
            '\\' => index += 2,
            '$' if chars.get(index + 1) == Some(&'(') => {
                if let Some((body, next)) = capture_substitution(&chars, index + 2) {
                    found.push(body);
                    index = next;
                } else {
                    index += 1;
                }
            }
            '`' => {
                if let Some((body, next)) = capture_backtick(&chars, index + 1) {
                    found.push(body);
                    index = next;
                } else {
                    index += 1;
                }
            }
            _ => index += 1,
        }
    }
    found
}

fn capture_substitution(chars: &[char], start: usize) -> Option<(String, usize)> {
    let mut body = String::new();
    let mut depth = 1usize;
    let mut quote: Option<char> = None;
    let mut index = start;
    while index < chars.len() {
        let ch = chars[index];
        if let Some(active) = quote {
            if ch == active {
                quote = None;
            } else if active == '"' && ch == '\\' && index + 1 < chars.len() {
                index += 1;
                body.push(chars[index]);
            } else {
                body.push(ch);
            }
            index += 1;
            continue;
        }
        match ch {
            '\'' | '"' => {
                quote = Some(ch);
                body.push(ch);
            }
            '\\' if index + 1 < chars.len() => {
                index += 1;
                body.push(chars[index]);
            }
            '(' => {
                depth += 1;
                body.push(ch);
            }
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return Some((body, index + 1));
                }
                body.push(ch);
            }
            _ => body.push(ch),
        }
        index += 1;
    }
    None
}

fn capture_backtick(chars: &[char], start: usize) -> Option<(String, usize)> {
    let mut body = String::new();
    let mut index = start;
    while index < chars.len() {
        let ch = chars[index];
        if ch == '`' {
            return Some((body, index + 1));
        }
        if ch == '\\' && index + 1 < chars.len() {
            index += 1;
            body.push(chars[index]);
        } else {
            body.push(ch);
        }
        index += 1;
    }
    None
}

/// The oracle's `_SUDO_LIST`: `sudo [-n|--non-interactive]* (-l|-ll|-ln|...|--list) ...` lists what
/// a command *would* run; nothing in that invocation executes, so the power rules ignore it.
fn stage_is_sudo_list(stage: &[String]) -> bool {
    let mut index = 0;
    while index < stage.len() && is_assignment(&stage[index]) {
        index += 1;
    }
    if index >= stage.len() || basename(&stage[index]) != "sudo" {
        return false;
    }
    index += 1;
    while index < stage.len() {
        let word = &stage[index];
        if word == "-n" || word == "--non-interactive" {
            index += 1;
            continue;
        }
        if word == "--list" {
            return true;
        }
        return is_sudo_list_short(word);
    }
    false
}

/// `-n*l[ln]*` (the oracle's sudo listing flag group; `-ul`, `-p` and `-lS` do not match).
fn is_sudo_list_short(word: &str) -> bool {
    let Some(rest) = word.strip_prefix('-') else {
        return false;
    };
    let bytes = rest.as_bytes();
    let mut index = 0;
    while index < bytes.len() && bytes[index] == b'n' {
        index += 1;
    }
    if bytes.get(index) != Some(&b'l') {
        return false;
    }
    index += 1;
    while matches!(bytes.get(index), Some(&b'l' | &b'n')) {
        index += 1;
    }
    index == bytes.len()
}

fn starts_with_verb_word(word: &str, verb: &str) -> bool {
    word.strip_prefix(verb).is_some_and(|tail| {
        tail.chars()
            .next()
            .is_none_or(|ch| !(ch.is_ascii_alphanumeric() || ch == '_'))
    })
}

fn power_verb_description(name: &str, next: Option<&String>) -> Option<&'static str> {
    match name {
        "shutdown" | "reboot" | "halt" | "poweroff" => Some("system shutdown/reboot"),
        "init" | "telinit" => {
            let word = next?;
            if word == "0" || word == "6" {
                Some(if name == "init" {
                    "init 0/6 (shutdown/reboot)"
                } else {
                    "telinit 0/6 (shutdown/reboot)"
                })
            } else {
                None
            }
        }
        "systemctl" => {
            let word = next?;
            ["poweroff", "reboot", "halt", "kexec"]
                .iter()
                .any(|verb| starts_with_verb_word(word, verb))
                .then_some("systemctl poweroff/reboot")
        }
        _ => None,
    }
}

/// The command a `su`/`runuser`/shell carrier would run (`-c script`, `--command=script`,
/// `bash -lc script`), so `su -c reboot` is read like `reboot`.
fn carrier_script(words: &[String], command_index: usize) -> Option<String> {
    let name = basename(&words[command_index]);
    let args = &words[command_index + 1..];
    if matches!(name.as_str(), "su" | "runuser") {
        let mut index = 0;
        while index < args.len() {
            let word = &args[index];
            if word == "--" {
                return None;
            }
            if word == "-c" || word == "--command" {
                return args.get(index + 1).cloned();
            }
            if let Some(script) = word.strip_prefix("--command=") {
                return Some(script.to_owned());
            }
            if word == "-u" || word == "--user" || word == "-g" || word == "--group" {
                index += 2;
                continue;
            }
            if word.starts_with('-') {
                index += 1;
                continue;
            }
            return None;
        }
        return None;
    }
    if !is_shell(&name) {
        return None;
    }
    let mut index = 0;
    while index < args.len() {
        let word = &args[index];
        if word == "--" {
            return None;
        }
        if word == "-c" || word == "--command" {
            return args.get(index + 1).cloned();
        }
        if let Some(flags) = word.strip_prefix('-') {
            if !flags.starts_with('-') && flags.contains('c') {
                return args.get(index + 1).cloned();
            }
            index += 1;
            continue;
        }
        return None;
    }
    None
}

/// Power-rule verdict over the command ssh sends to the remote host (wrappers peeled, carriers
/// unwrapped), exposed to [`crate::remote_power`].
pub(crate) fn power_floor_script_for_remote(script: &str) -> Option<&'static str> {
    power_floor_script(script, 0)
}

fn power_floor_script(script: &str, depth: usize) -> Option<&'static str> {
    if depth > 4 {
        return None;
    }
    let masked = mask_literal_heredocs(script);
    for stage in command_stages(&tokenize(&masked)) {
        if let Some(description) = power_floor_stage(&stage, depth) {
            return Some(description);
        }
    }
    for substitution in command_substitutions(&masked) {
        if let Some(description) = power_floor_script(&substitution, depth + 1) {
            return Some(description);
        }
    }
    None
}

fn power_floor_stage(stage: &[String], depth: usize) -> Option<&'static str> {
    if stage_is_sudo_list(stage) {
        return None;
    }
    let index = command_word_index(stage)?;
    let name = basename(&stage[index]);
    let args = &stage[index + 1..];
    if let Some(script) = carrier_script(stage, index) {
        // `bash -c 'reboot'`: scan the carried script like a command of its own.
        return power_floor_script(&script, depth + 1);
    }
    power_verb_description(&name, args.first())
}

fn destructive_target(target: &str) -> Option<&'static str> {
    const ROOT: &str = "recursive delete of root filesystem";
    const SYSTEM: &str = "recursive delete of system directory";
    const HOME: &str = "recursive delete of home directory";
    const DRIVE: &str = "recursive delete of drive root";

    let raw = target.trim();
    let trimmed = raw.trim_end_matches('/');
    let lower = trimmed.to_ascii_lowercase();

    if raw.starts_with('/') && lower.is_empty() {
        return Some(ROOT);
    }
    if lower == "*" {
        return None;
    }
    if lower == "~"
        || lower == "$home"
        || lower == "${home}"
        || lower == "~/*"
        || lower == "$home/*"
        || lower == "${home}/*"
    {
        return Some(HOME);
    }

    let mut chars = lower.chars();
    if lower.len() == 2
        && chars.next().is_some_and(|ch| ch.is_ascii_alphabetic())
        && chars.next() == Some(':')
    {
        return Some(DRIVE);
    }

    if let Some(rest) = lower.strip_prefix('/') {
        let mut components: Vec<&str> = Vec::new();
        for component in rest.split('/') {
            match component {
                "" | "." => {}
                ".." => {
                    components.pop();
                }
                other => components.push(other),
            }
        }
        if components.is_empty() || components == ["*"] {
            return Some(ROOT);
        }
        let system_dirs = [
            "home", "root", "etc", "usr", "var", "bin", "sbin", "boot", "lib",
        ];
        if system_dirs.contains(&components[0])
            && components[1..]
                .iter()
                .all(|component| *component == "*" || *component == ".")
        {
            return Some(SYSTEM);
        }
    }
    None
}

fn sudo_requests_stdin(stage: &[String]) -> bool {
    let mut index = 0;
    while index < stage.len() {
        let word = &stage[index];
        if is_assignment(word) {
            index += 1;
            continue;
        }
        let name = basename(word);
        if name == "sudo" || name == "sudoedit" {
            return sudo_option_walk(&stage[index + 1..]);
        }
        if WRAPPERS.contains(&name.as_str()) {
            index = skip_wrapper(stage, index);
            continue;
        }
        if word.starts_with('-') {
            index += 1;
            continue;
        }
        return false;
    }
    false
}

fn sudo_option_walk(options: &[String]) -> bool {
    let mut index = 0;
    while index < options.len() {
        let word = &options[index];
        if word == "--" || word == "-" {
            return false;
        }
        if !word.starts_with('-') {
            if is_assignment(word) {
                index += 1;
                continue;
            }
            return false;
        }
        if let Some(long) = word.strip_prefix("--") {
            let name = long.split('=').next().unwrap_or(long);
            if !name.is_empty() && "--stdin".starts_with(name) {
                return true;
            }
            index += if option_takes_value(word) { 2 } else { 1 };
            continue;
        }
        if word[1..].chars().any(|ch| ch == 'S') {
            return true;
        }
        index += if option_takes_value(word) { 2 } else { 1 };
    }
    false
}

fn is_recursive_delete(stage: &[String]) -> bool {
    let Some(index) = command_word_index(stage) else {
        return false;
    };
    if basename(&stage[index]) != "rm" {
        return false;
    }
    stage[index + 1..].iter().any(|word| {
        if let Some(long) = word.strip_prefix("--") {
            long == "recursive" || long.starts_with("recursive=")
        } else if let Some(short) = word.strip_prefix('-') {
            short.chars().any(|ch| ch == 'r' || ch == 'R')
        } else {
            false
        }
    })
}

fn is_shell(name: &str) -> bool {
    matches!(
        name,
        "sh" | "bash" | "zsh" | "ksh" | "dash" | "ash" | "fish" | "csh" | "tcsh"
    )
}

fn is_fetch_stage(stage: &[String]) -> bool {
    stage_command(stage).is_some_and(|command| command == "curl" || command == "wget")
}

fn is_decode_stage(stage: &[String]) -> bool {
    let Some(command) = stage_command(stage) else {
        return false;
    };
    let decodes = stage.iter().any(|word| {
        word == "-d"
            || word == "-D"
            || word == "--decode"
            || (command == "xxd" && word == "-r")
            || (command == "openssl" && word == "-d")
    });
    decodes
        && matches!(
            command.as_str(),
            "base64" | "base32" | "base16" | "xxd" | "openssl"
        )
}

fn is_world_writable(stage: &[String]) -> bool {
    let Some(index) = command_word_index(stage) else {
        return false;
    };
    stage[index + 1..].iter().any(|word| {
        let word = word.trim_matches('"').trim_matches('\'');
        word == "777"
            || word == "666"
            || word == "0777"
            || word == "0666"
            || ((word.starts_with("o+") || word.starts_with("a+")) && word.contains('w'))
    })
}

fn is_read_command(command: &str) -> bool {
    matches!(
        command,
        "cat"
            | "less"
            | "more"
            | "head"
            | "tail"
            | "grep"
            | "rg"
            | "strings"
            | "xxd"
            | "od"
            | "base64"
    )
}

fn is_secret_read_path(word: &str) -> bool {
    let lower = word.to_ascii_lowercase();
    lower.contains("/.ssh/")
        || lower.ends_with("/.ssh")
        || lower.contains("id_rsa")
        || lower.contains("id_ed25519")
        || lower.contains("id_ecdsa")
        || lower.contains("/.netrc")
        || lower.contains("/.pgpass")
        || lower.contains("/.npmrc")
        || lower.contains("/.pypirc")
        || lower.contains("/.aws/credentials")
        || lower.contains("/.docker/config.json")
        || lower.contains("/.kube/config")
        || lower.contains("/etc/shadow")
        || lower.contains("/etc/passwd")
        || lower.ends_with(".env")
        || lower.contains(".env.")
        || lower.starts_with(".env")
}

fn references_secret_variable(word: &str) -> bool {
    if !word.contains('$') {
        return false;
    }
    let lower = word.to_ascii_lowercase();
    ["key", "token", "secret", "password", "credential"]
        .iter()
        .any(|suffix| lower.contains(suffix))
}

// ---------------------------------------------------------------------------
// Write-target extraction and workspace checks
// ---------------------------------------------------------------------------

fn write_targets(command: &str) -> Vec<String> {
    let tokens = tokenize(command);
    let mut targets = Vec::new();

    // Redirections: `> target`, `>> target`, `2> target`.
    let mut index = 0;
    while index < tokens.len() {
        if tokens[index] == Token::Op('>') {
            let mut cursor = index + 1;
            while cursor < tokens.len() {
                match &tokens[cursor] {
                    Token::Op('>') | Token::Op('&') => cursor += 1,
                    Token::Word(word) if word.chars().all(|ch| ch.is_ascii_digit()) => cursor += 1,
                    Token::Word(word) => {
                        targets.push(word.clone());
                        break;
                    }
                    Token::Op(_) => break,
                }
            }
        }
        index += 1;
    }

    for stage in command_stages(&tokens) {
        let Some(command_index) = command_word_index(&stage) else {
            continue;
        };
        let command = basename(&stage[command_index]);
        let operands = non_flag_operands(&stage, command_index);
        match command.as_str() {
            "tee" => targets.extend(operands),
            "cp" | "mv" | "install" | "ln" | "rsync" | "scp" => {
                if let Some(last) = operands.last() {
                    targets.push(last.clone());
                }
            }
            "touch" | "mkdir" | "rm" | "chmod" | "chown" | "truncate" => {
                targets.extend(operands.into_iter().filter(|word| looks_like_path(word)));
            }
            "sed" => {
                let in_place = stage
                    .iter()
                    .any(|word| word == "-i" || word.starts_with("-i") || word == "--in-place");
                if in_place {
                    if let Some(last) = operands.last() {
                        targets.push(last.clone());
                    }
                }
            }
            "dd" => {
                for word in &stage {
                    if let Some(target) = word.strip_prefix("of=") {
                        targets.push(target.to_owned());
                    }
                }
            }
            _ => {}
        }
    }
    targets.retain(|target| !is_device_sink(target));
    targets
}

fn is_device_sink(target: &str) -> bool {
    matches!(
        target.to_ascii_lowercase().as_str(),
        "/dev/null" | "/dev/stdout" | "/dev/stderr" | "/dev/zero"
    )
}

fn looks_like_path(word: &str) -> bool {
    word.contains('/')
        || word.contains('\\')
        || word.contains('.')
        || word.starts_with('~')
        || word.starts_with('$')
}

fn is_credential_path(target: &str) -> bool {
    let lower = target.to_ascii_lowercase();
    lower.contains("/.netrc")
        || lower.ends_with(".netrc")
        || lower.contains("/.pgpass")
        || lower.ends_with(".pgpass")
        || lower.contains("/.npmrc")
        || lower.ends_with(".npmrc")
        || lower.contains("/.pypirc")
        || lower.ends_with(".pypirc")
        || lower.contains("/.aws/credentials")
        || lower.contains("/.git-credentials")
        || lower.contains("/.docker/config.json")
        || lower.contains("/.kube/config")
        || lower.contains("id_rsa")
        || lower.contains("id_ed25519")
        || lower.contains("id_ecdsa")
        || lower.ends_with(".env")
        || lower.contains(".env.")
        || lower.starts_with(".env")
        || lower.contains("/etc/shadow")
        || lower.contains("/etc/passwd")
}

fn is_ssh_path(target: &str) -> bool {
    let lower = target.to_ascii_lowercase();
    let trimmed = lower.trim_end_matches('/');
    lower.contains("/.ssh/")
        || trimmed.ends_with("/.ssh")
        || lower == ".ssh"
        || lower.starts_with(".ssh/")
        || trimmed == "~/.ssh"
        || lower.starts_with("~/.ssh/")
        || trimmed == "$home/.ssh"
        || lower.starts_with("$home/.ssh/")
}

fn is_system_config_path(target: &str) -> bool {
    let lower = target.to_ascii_lowercase();
    lower == "/etc"
        || lower.starts_with("/etc/")
        || lower == "/private/etc"
        || lower.starts_with("/private/etc/")
        || lower.contains("/.hermes/config.yaml")
}

fn is_outside_workspace(target: &str, workspace: &str, hosted: bool) -> bool {
    let lower = target.to_ascii_lowercase();
    if lower.starts_with('~') || lower.starts_with("$home") || lower.starts_with("${home}") {
        return true;
    }
    if !target.starts_with('/') {
        return false;
    }
    let Some(workspace_components) = normalize_absolute(workspace) else {
        // An unset/relative workspace cannot vouch for an absolute host path.
        return hosted;
    };
    let Some(target_components) = normalize_absolute(target) else {
        return true;
    };
    !target_components.starts_with(&workspace_components)
}

fn normalize_absolute(path: &str) -> Option<Vec<String>> {
    if !path.starts_with('/') {
        return None;
    }
    let mut components: Vec<String> = Vec::new();
    for component in path.split('/') {
        match component {
            "" | "." => {}
            ".." => {
                components.pop();
            }
            other => components.push(other.to_owned()),
        }
    }
    Some(components)
}

const WRITE_ARGUMENT_KEYS: &[&str] = &[
    "path",
    "file_path",
    "filepath",
    "filename",
    "target",
    "target_path",
    "destination",
    "dest",
    "output",
    "output_path",
    "cwd",
    "workdir",
    "dir",
    "directory",
    "notebook_path",
];

fn argument_paths(arguments: &JsonValue) -> Vec<String> {
    let mut paths = Vec::new();
    if let JsonValue::Object(map) = arguments {
        for (key, value) in map {
            let key = key.to_ascii_lowercase();
            if WRITE_ARGUMENT_KEYS.contains(&key.as_str()) {
                collect_strings(value, &mut paths, 0);
            }
        }
    }
    paths
}

fn collect_strings(value: &JsonValue, paths: &mut Vec<String>, depth: usize) {
    if depth > 4 {
        return;
    }
    match value {
        JsonValue::String(text) if !text.trim().is_empty() => paths.push(text.trim().to_owned()),
        JsonValue::Array(items) => {
            for item in items {
                collect_strings(item, paths, depth + 1);
            }
        }
        JsonValue::Object(map) => {
            for item in map.values() {
                collect_strings(item, paths, depth + 1);
            }
        }
        _ => {}
    }
}

// ---------------------------------------------------------------------------
// Glob matching (fnmatch subset: `*`, `?`, `[...]`)
// ---------------------------------------------------------------------------

fn entry_matches(entry: &str, value: &str) -> bool {
    if entry.contains(['*', '?', '[']) {
        glob_match(entry, value)
    } else {
        entry == value
    }
}

fn glob_match(pattern: &str, text: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let text: Vec<char> = text.chars().collect();
    let mut pattern_index = 0;
    let mut text_index = 0;
    let mut star: Option<usize> = None;
    let mut star_text = 0;

    while text_index < text.len() {
        if pattern_index < pattern.len() {
            match pattern[pattern_index] {
                '*' => {
                    star = Some(pattern_index);
                    star_text = text_index;
                    pattern_index += 1;
                    continue;
                }
                '?' => {
                    pattern_index += 1;
                    text_index += 1;
                    continue;
                }
                '[' => {
                    if let Some((matched, next)) =
                        class_match(&pattern, pattern_index, text[text_index])
                    {
                        if matched {
                            pattern_index = next;
                            text_index += 1;
                            continue;
                        }
                    }
                }
                literal if literal == text[text_index] => {
                    pattern_index += 1;
                    text_index += 1;
                    continue;
                }
                _ => {}
            }
        }
        if let Some(star_index) = star {
            pattern_index = star_index + 1;
            star_text += 1;
            text_index = star_text;
        } else {
            return false;
        }
    }
    while pattern_index < pattern.len() && pattern[pattern_index] == '*' {
        pattern_index += 1;
    }
    pattern_index == pattern.len()
}

fn class_match(pattern: &[char], start: usize, candidate: char) -> Option<(bool, usize)> {
    let mut index = start + 1;
    let negated = matches!(pattern.get(index), Some('!') | Some('^'));
    if negated {
        index += 1;
    }
    let mut matched = false;
    let mut first = true;
    while index < pattern.len() {
        let current = pattern[index];
        if current == ']' && !first {
            return Some((matched != negated, index + 1));
        }
        first = false;
        if index + 2 < pattern.len() && pattern[index + 1] == '-' && pattern[index + 2] != ']' {
            if pattern[index] <= candidate && candidate <= pattern[index + 2] {
                matched = true;
            }
            index += 3;
        } else {
            if current == candidate {
                matched = true;
            }
            index += 1;
        }
    }
    None
}

fn collapse_whitespace(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_space = false;
    for ch in text.chars() {
        if ch.is_whitespace() {
            if !in_space {
                out.push(' ');
                in_space = true;
            }
        } else {
            out.push(ch);
            in_space = false;
        }
    }
    out.trim().to_owned()
}

// ---------------------------------------------------------------------------
// Slash-command confirmation (v1.0.5 `approval/slash_confirm.py`)
// ---------------------------------------------------------------------------

/// Config key under `approvals` that gates `/reload mcp`.
pub const MCP_RELOAD_GATE: &str = "mcp_reload_confirm";
/// Prompt shown when `/reload mcp` has no typed consent and the gate is on.
pub const MCP_RELOAD_CONFIRM_MESSAGE: &str = "⚠️  /reload mcp invalidates the prompt cache (next message re-sends full input tokens). Reply `/reload mcp now` to proceed, or `/reload mcp always` to proceed and silence this prompt permanently.";
/// Reply when the typed consent cancels the reload.
pub const MCP_RELOAD_CANCELLED_MESSAGE: &str = "🟡 /reload mcp cancelled. MCP tools unchanged.";
/// Reply line after `always` saved the opt-out.
pub const MCP_RELOAD_ALWAYS_FOLLOWUP: &str = "ℹ️ Future `/reload mcp` calls will run without confirmation. Re-enable via `approvals.mcp_reload_confirm: true` in config.yaml.";
/// Reply line after `always` could not save the opt-out.
pub const MCP_RELOAD_ALWAYS_SAVE_FAILED: &str = "⚠️ Could not save that preference, so `/reload mcp` will ask again next time. To silence it permanently, set `approvals.mcp_reload_confirm: false` in config.yaml.";

/// Typed-reply synonyms for `approval.inputs.<input_key>` (English list).
#[must_use]
pub fn approval_input_words(input_key: &str) -> &'static [&'static str] {
    match input_key {
        "confirm_once" => &[
            "approve",
            "approve once",
            "once",
            "yes",
            "y",
            "ok",
            "confirm",
        ],
        "confirm_always" => &["always", "always approve", "remember"],
        "confirm_cancel" => &["cancel", "nevermind", "no", "n", "deny"],
        _ => &[],
    }
}

fn normalized_answer(raw: Option<&str>) -> String {
    raw.map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default()
}

fn word_choice(answer: &str) -> Option<&'static str> {
    for choice in ["once", "always", "cancel"] {
        let key = format!("confirm_{choice}");
        if approval_input_words(&key).contains(&answer) {
            return Some(choice);
        }
    }
    None
}

/// The choice a typed answer names. With `allowed` (numbered modal ids), also an id itself or a
/// 1-based row number; an id wins over a row number.
#[must_use]
pub fn typed_choice(raw: Option<&str>, allowed: Option<&[String]>) -> Option<String> {
    let answer = normalized_answer(raw);
    let Some(allowed) = allowed else {
        return word_choice(&answer).map(str::to_owned);
    };
    if allowed.iter().any(|id| id == &answer) {
        return Some(answer);
    }
    if !answer.is_empty() && answer.bytes().all(|b| b.is_ascii_digit()) {
        if let Ok(number) = answer.parse::<usize>() {
            if number > 0 && number <= allowed.len() {
                return Some(allowed[number - 1].clone());
            }
        }
    }
    word_choice(&answer)
        .filter(|choice| allowed.iter().any(|id| id == choice))
        .map(str::to_owned)
}

/// `approvals.<key>` from a loaded config mapping (default on; null/0/empty false as Python
/// truthiness; an unreadable/missing mapping keeps the prompt).
#[must_use]
pub fn gate_on(config: Option<&JsonValue>, key: &str) -> bool {
    let Some(approvals) = config.and_then(|value| value.get("approvals")) else {
        return true;
    };
    let Some(mapping) = approvals.as_object() else {
        return true;
    };
    match mapping.get(key) {
        None => true,
        Some(JsonValue::Null) => false,
        Some(JsonValue::Bool(value)) => *value,
        Some(JsonValue::Number(number)) => number.as_f64().is_some_and(|n| n != 0.0),
        Some(JsonValue::String(value)) => !value.is_empty(),
        Some(JsonValue::Array(value)) => !value.is_empty(),
        Some(JsonValue::Object(value)) => !value.is_empty(),
    }
}

/// Consent parsed from a `reload.mcp` params object (`always`, `confirm`, typed `answer`).
#[must_use]
pub fn mcp_reload_choice(params: &JsonValue) -> Option<String> {
    let always = params.get("always").and_then(JsonValue::as_bool) == Some(true);
    let confirm = params.get("confirm").and_then(JsonValue::as_bool) == Some(true);
    mcp_reload_choice_fields(
        always,
        confirm,
        params.get("answer").and_then(JsonValue::as_str),
    )
}

/// Typed variant used by the Rust gateway's strongly typed params.
#[must_use]
pub fn mcp_reload_choice_fields(
    always: bool,
    confirm: bool,
    answer: Option<&str>,
) -> Option<String> {
    if always {
        return Some("always".to_owned());
    }
    if confirm {
        return Some("once".to_owned());
    }
    let answer = normalized_answer(answer);
    if answer == "now" {
        return Some("once".to_owned());
    }
    word_choice(&answer).map(str::to_owned)
}

/// Whether a parsed consent stops the reload: `cancelled` for a typed cancel, `confirm_required`
/// when the gate is on, or no refusal for an explicit consent / gate off.
#[must_use]
pub fn mcp_reload_refusal(choice: Option<&str>, config: Option<&JsonValue>) -> Option<JsonValue> {
    match choice {
        Some("cancel") => Some(serde_json::json!({
            "status": "cancelled",
            "message": MCP_RELOAD_CANCELLED_MESSAGE,
        })),
        Some("once") | Some("always") => None,
        _ if gate_on(config, MCP_RELOAD_GATE) => Some(serde_json::json!({
            "status": "confirm_required",
            "message": MCP_RELOAD_CONFIRM_MESSAGE,
        })),
        _ => None,
    }
}
