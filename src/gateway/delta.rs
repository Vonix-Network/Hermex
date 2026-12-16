//! v1.0.4 gateway delta: supervision, relay, voice/media, routing/pool helpers and the
//! profile/MCP/process/relay RPC surfaces layered over the gateway state.

use super::*;
use crate::home::ProfileHome;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

#[path = "delta_surfaces.rs"]
mod surfaces;

pub(crate) use surfaces::{dispatch, is_delta_method, profile_rows};

pub const DELTA_METHODS: &[&str] = &[
    "profiles.create",
    "profiles.describe",
    "profiles.configure",
    "profiles.set_asset",
    "profiles.get_asset",
    "mcp.catalog",
    "mcp.servers.list",
    "mcp.servers.status",
    "mcp.servers.add",
    "mcp.servers.set_api_key",
    "mcp.servers.test",
    "mcp.servers.remove",
    "mcp.servers.oauth.start",
    "mcp.servers.oauth.poll",
    "mcp.servers.oauth.cancel",
    "mcp.servers.oauth.callback",
    "process.list",
    "process.kill",
    "process.stop",
    "agents.list",
    "system.battery",
    "prompt.history.list",
    "prompt.history.add",
    "bot_relay.roster.sync",
    "bot_relay.outbox.drain",
    "bot_relay.deliver",
    "bot_relay.reply",
];

pub(crate) fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let temp = path.with_extension(format!("tmp-{}", std::process::id()));
    fs::write(&temp, bytes)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&temp, fs::Permissions::from_mode(0o600));
    }
    fs::rename(&temp, path)
}

pub mod supervision {
    use super::BTreeMap;

    pub const GATEWAY_FATAL_CONFIG_EXIT_CODE: i32 = 78;
    pub const GATEWAY_SERVICE_RESTART_EXIT_CODE: i32 = 75;
    pub const EXTERNAL_GATEWAY_SUPERVISOR_ENV: &str = "HERMES_GATEWAY_EXTERNAL_SUPERVISOR";
    pub const LAUNCHD_LABEL_ENV: &str = "HERMES_LAUNCHD_LABEL";

    fn truthy(value: &str) -> bool {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    }

    pub fn launchd_job_label(env: &BTreeMap<String, String>) -> Option<String> {
        for key in ["XPC_SERVICE_NAME", LAUNCHD_LABEL_ENV] {
            let value = env.get(key).map(|v| v.trim()).unwrap_or("");
            if !value.is_empty() && value.starts_with("ai.hermes") {
                return Some(value.to_owned());
            }
        }
        None
    }

    /// Translate gateway EX_CONFIG into a clean launchd stop (KeepAlive.SuccessfulExit=false),
    /// while exit 75 and other statuses pass through so launchd relaunches them.
    pub fn map_fatal_config_exit_for_launchd(returncode: i32) -> i32 {
        if returncode == GATEWAY_FATAL_CONFIG_EXIT_CODE {
            0
        } else {
            returncode
        }
    }

    pub fn launchd_service_label(
        env: &BTreeMap<String, String>,
        platform: &str,
    ) -> Option<String> {
        if platform != "darwin" {
            return None;
        }
        launchd_job_label(env)
    }

    pub fn is_supervised_gateway_launch(env: &BTreeMap<String, String>) -> bool {
        env.get("HERMES_SUPERVISED_CHILD")
            .is_some_and(|v| !v.is_empty())
            || is_gateway_supervisor_process(env)
    }

    pub fn is_gateway_supervisor_process(env: &BTreeMap<String, String>) -> bool {
        env.get("INVOCATION_ID").is_some_and(|v| !v.is_empty())
            || env
                .get("HERMES_S6_SUPERVISED_CHILD")
                .is_some_and(|v| !v.is_empty())
            || env
                .get("XPC_SERVICE_NAME")
                .is_some_and(|v| !v.is_empty() && v != "0")
            || launchd_job_label(env).is_some()
            || env
                .get(EXTERNAL_GATEWAY_SUPERVISOR_ENV)
                .is_some_and(|v| truthy(v))
    }

    pub fn detect_supervisor(env: &BTreeMap<String, String>) -> &'static str {
        if env.get("INVOCATION_ID").is_some_and(|v| !v.is_empty()) {
            return "systemd";
        }
        if launchd_job_label(env).is_some()
            || env.get("LAUNCHD_SOCKET").is_some_and(|v| !v.is_empty())
        {
            return "launchd";
        }
        if env.get("HERMES_DESKTOP_MANAGED").is_some_and(|v| truthy(v)) {
            return "desktop";
        }
        if env
            .get(EXTERNAL_GATEWAY_SUPERVISOR_ENV)
            .is_some_and(|v| truthy(v))
            || std::env::args().any(|arg| arg == "--external-supervisor")
        {
            return "external";
        }
        "manual"
    }

    pub fn process_supervisor() -> &'static str {
        let env = std::env::vars().collect::<BTreeMap<_, _>>();
        detect_supervisor(&env)
    }

    /// launchd's `ExitTimeOut` from `launchctl print` output (`exit timeout = 60`).
    pub fn parse_launchd_exit_timeout(print_output: &str) -> Option<f64> {
        for line in print_output.lines() {
            let trimmed = line.trim();
            let Some(rest) = trimmed.strip_prefix("exit timeout") else {
                continue;
            };
            let Some(rest) = rest.trim_start().strip_prefix('=') else {
                continue;
            };
            let rest = rest.trim();
            if !rest.is_empty() && rest.bytes().all(|byte| byte.is_ascii_digit()) {
                return rest.parse::<f64>().ok();
            }
        }
        None
    }

    /// Cap a graceful-stop drain so it finishes before launchd's `ExitTimeOut` kill point.
    pub fn resolve_launchd_capped_drain(
        drain_timeout: f64,
        launchd_exit_timeout_s: Option<f64>,
        cleanup_reserve_s: f64,
    ) -> f64 {
        let drain = if drain_timeout.is_finite() {
            drain_timeout.max(0.0)
        } else {
            0.0
        };
        let budget = launchd_exit_timeout_s
            .filter(|value| value.is_finite())
            .map(|value| value.max(0.0))
            .unwrap_or(0.0);
        if budget <= 0.0 {
            return drain;
        }
        let reserve = if cleanup_reserve_s.is_finite() {
            cleanup_reserve_s.max(0.0)
        } else {
            0.0
        };
        drain.min((budget - reserve).max(0.0))
    }
}

pub mod restart_loop {
    use super::*;

    pub const DEFAULT_MAX_RESTARTS: usize = 3;
    pub const DEFAULT_WINDOW_SECONDS: f64 = 60.0;
    pub const DEFAULT_MAX_GAP_SECONDS: f64 = 300.0;
    const MAX_STORED_BOOTS: usize = 50;

    fn state_path(root: &Path) -> PathBuf {
        root.join("gateway").join("restart_loop.json")
    }

    fn read_boots(root: &Path) -> Vec<f64> {
        let raw = fs::read_to_string(state_path(root)).unwrap_or_default();
        let raw = raw.trim_start_matches('\u{feff}');
        let value: Value = serde_json::from_str(raw).unwrap_or_else(|_| json!({}));
        value
            .get("boots")
            .and_then(Value::as_array)
            .map(|rows| rows.iter().filter_map(Value::as_f64).collect())
            .unwrap_or_default()
    }

    fn chain_gap(window_seconds: f64, max_gap_seconds: f64) -> f64 {
        window_seconds.max(max_gap_seconds).max(1.0)
    }

    fn chain_ending_at(boots: &[f64], now: f64, gap: f64) -> Vec<f64> {
        let mut sorted = boots.to_vec();
        sorted.sort_by(|a, b| b.partial_cmp(a).unwrap_or(std::cmp::Ordering::Equal));
        let mut chain = Vec::new();
        let mut anchor = now;
        for ts in sorted {
            if ts > now {
                chain.push(ts);
                continue;
            }
            if anchor - ts > gap {
                break;
            }
            chain.push(ts);
            anchor = ts;
        }
        chain.reverse();
        chain
    }

    fn save_boots(root: &Path, mut boots: Vec<f64>) {
        if boots.len() > MAX_STORED_BOOTS {
            let excess = boots.len() - MAX_STORED_BOOTS;
            boots.drain(0..excess);
        }
        let _ = write_private(
            &state_path(root),
            json!({"boots": boots}).to_string().as_bytes(),
        );
    }

    pub fn check_and_record(
        root: &Path,
        max_restarts: usize,
        window_seconds: f64,
        now: f64,
        max_gap_seconds: f64,
    ) -> bool {
        let gap = chain_gap(window_seconds, max_gap_seconds);
        let mut chain = chain_ending_at(&read_boots(root), now, gap);
        chain.push(now);
        save_boots(root, chain.clone());
        max_restarts > 0 && chain.len() >= max_restarts
    }

    fn notice_state_path(root: &Path) -> PathBuf {
        root.join("gateway").join("lifecycle_notice_loop.json")
    }

    struct NoticeState {
        boots: Vec<f64>,
        sent: Vec<f64>,
        start: Option<f64>,
    }

    fn read_notice_state(root: &Path) -> NoticeState {
        let raw = fs::read_to_string(notice_state_path(root)).unwrap_or_default();
        let raw = raw.trim_start_matches('\u{feff}');
        let value: Value = serde_json::from_str(raw).unwrap_or_else(|_| json!({}));
        NoticeState {
            boots: value
                .get("boots")
                .and_then(Value::as_array)
                .map(|rows| rows.iter().filter_map(Value::as_f64).collect())
                .unwrap_or_default(),
            sent: value
                .get("sent")
                .and_then(Value::as_array)
                .map(|rows| rows.iter().filter_map(Value::as_f64).collect())
                .unwrap_or_default(),
            start: value.get("start").and_then(Value::as_f64),
        }
    }

    fn save_notice_state(
        root: &Path,
        start: Option<f64>,
        mut boots: Vec<f64>,
        mut sent: Vec<f64>,
    ) {
        if boots.len() > MAX_STORED_BOOTS {
            let excess = boots.len() - MAX_STORED_BOOTS;
            boots.drain(0..excess);
        }
        if sent.len() > MAX_STORED_BOOTS {
            let excess = sent.len() - MAX_STORED_BOOTS;
            sent.drain(0..excess);
        }
        let start = start.map(Value::from).unwrap_or(Value::Null);
        let _ = write_private(
            &notice_state_path(root),
            json!({"boots": boots, "sent": sent, "start": start})
                .to_string()
                .as_bytes(),
        );
    }

    /// Record `now` in the lifecycle-notice loop and report whether enough lifecycle notices
    /// have already been delivered inside the same restart chain.
    pub fn notice_loop_tripped(
        root: &Path,
        max_restarts: usize,
        window_seconds: f64,
        now: f64,
        max_gap_seconds: f64,
    ) -> bool {
        let gap = chain_gap(window_seconds, max_gap_seconds);
        let state = read_notice_state(root);
        let chain = chain_ending_at(&state.boots, now, gap);
        let start = if chain.is_empty() {
            now
        } else {
            let oldest = state
                .boots
                .iter()
                .copied()
                .fold(f64::INFINITY, f64::min);
            if state.start.is_some() && chain[0] == oldest {
                state.start.unwrap_or(chain[0]).min(chain[0])
            } else {
                chain[0]
            }
        };
        let sent: Vec<f64> = if chain.is_empty() {
            Vec::new()
        } else {
            state
                .sent
                .iter()
                .copied()
                .filter(|ts| *ts >= start)
                .collect()
        };
        let mut boots = chain;
        boots.push(now);
        let count = sent.len();
        save_notice_state(root, Some(start), boots, sent);
        max_restarts > 0 && count >= max_restarts
    }

    pub fn record_notice_delivered(root: &Path, now: f64) {
        let state = read_notice_state(root);
        let mut sent = state.sent;
        sent.push(now);
        save_notice_state(root, state.start, state.boots, sent);
    }

    pub fn clear(root: &Path) {
        let _ = fs::remove_file(state_path(root));
    }
}

pub mod lock_dir {
    use super::*;
    use std::sync::Mutex;

    static REPORTED: Mutex<Option<BTreeSet<PathBuf>>> = Mutex::new(None);

    fn with_set<T>(f: impl FnOnce(&mut BTreeSet<PathBuf>) -> T) -> T {
        let mut guard = REPORTED.lock().unwrap_or_else(|e| e.into_inner());
        let set = guard.get_or_insert_with(BTreeSet::new);
        f(set)
    }

    pub fn reset_unusable_lock_dir_reports() {
        with_set(|set| set.clear());
    }

    pub fn unusable_lock_dir_reported(lock_dir: &Path) -> bool {
        with_set(|set| set.contains(lock_dir))
    }

    pub fn unusable_lock_dir_recovered(lock_dir: &Path) {
        with_set(|set| {
            set.remove(lock_dir);
        });
    }

    pub fn report_unusable_lock_dir(lock_dir: &Path, error: &str) -> String {
        with_set(|set| {
            set.insert(lock_dir.to_path_buf());
        });
        format!(
            "gateway lock directory is not usable: {error}: {}",
            lock_dir.display()
        )
    }
}

pub mod notifications {
    use super::*;

    fn event(type_name: &str, payload: Value) -> Value {
        json!({
            "jsonrpc": "2.0",
            "method": "event",
            "params": {"type": type_name, "payload": payload}
        })
    }

    pub fn notification_show_event(
        id: &str,
        text: &str,
        level: &str,
        kind: &str,
        key: Option<&str>,
        ttl_ms: Option<u64>,
        detail: Option<&str>,
    ) -> Value {
        let mut payload = json!({"text": text, "level": level, "kind": kind});
        if let Some(object) = payload.as_object_mut() {
            if let Some(key) = key {
                object.insert("key".to_owned(), json!(key));
            }
            if let Some(ttl_ms) = ttl_ms {
                object.insert("ttl_ms".to_owned(), json!(ttl_ms));
            }
            if let Some(detail) = detail {
                object.insert("detail".to_owned(), json!(detail));
            }
            object.insert("id".to_owned(), json!(id));
        }
        event("notification.show", payload)
    }

    pub fn notification_clear_event(key: &str, scope: Option<&str>) -> Value {
        let mut payload = json!({"key": key});
        if let Some(scope) = scope {
            payload
                .as_object_mut()
                .unwrap()
                .insert("scope".to_owned(), json!(scope));
        }
        event("notification.clear", payload)
    }
}

pub mod relay {
    use super::*;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use base64::Engine as _;

    pub const CONTRACT_VERSION: u32 = 1;
    pub const UNAUTHORIZED_CLOSE_CODE: u16 = 4401;
    pub const EXPIRED_CLOSE_REASON: &str = "expired";

    /// HMAC-SHA256 hex digest over UTF-8 message bytes.
    pub fn sign(payload: &str, secret: &str) -> String {
        const BLOCK: usize = 64;
        let mut key = [0_u8; BLOCK];
        let bytes = secret.as_bytes();
        if bytes.len() > BLOCK {
            let digest = Sha256::digest(bytes);
            key[..digest.len()].copy_from_slice(&digest);
        } else {
            key[..bytes.len()].copy_from_slice(bytes);
        }
        let mut inner = Sha256::new();
        let mut ipad = [0x36_u8; BLOCK];
        for (slot, byte) in ipad.iter_mut().zip(key.iter()) {
            *slot ^= *byte;
        }
        inner.update(ipad);
        inner.update(payload.as_bytes());
        let inner_digest = inner.finalize();
        let mut outer = Sha256::new();
        let mut opad = [0x5c_u8; BLOCK];
        for (slot, byte) in opad.iter_mut().zip(key.iter()) {
            *slot ^= *byte;
        }
        outer.update(opad);
        outer.update(inner_digest);
        outer
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    pub fn make_token_now(payload: &str, secret: &str, ttl_seconds: i64, now: i64) -> String {
        let exp = if ttl_seconds > 0 {
            now.saturating_add(ttl_seconds)
        } else {
            0
        };
        let signed = format!("{payload}:{exp}");
        let signature = sign(&signed, secret);
        URL_SAFE_NO_PAD.encode(format!("{signed}:{signature}"))
    }

    pub fn make_token(payload: &str, secret: &str, ttl_seconds: i64, now: i64) -> String {
        make_token_now(payload, secret, ttl_seconds, now)
    }

    pub fn make_upgrade_token(gateway_id: &str, secret: &str, now: i64) -> String {
        make_token_now(gateway_id, secret, 300, now)
    }

    pub fn verify_token(secret: &str, token: &str, now: i64) -> Option<String> {
        let decoded = URL_SAFE_NO_PAD.decode(token).ok()?;
        let text = String::from_utf8(decoded).ok()?;
        let (signed, signature) = text.rsplit_once(':')?;
        let (payload, exp_text) = signed.rsplit_once(':')?;
        let exp: i64 = exp_text.parse().ok()?;
        if exp > 0 && now > exp {
            return None;
        }
        if sign(signed, secret) != signature {
            return None;
        }
        Some(payload.to_owned())
    }

    pub fn normalize_dial_url(url: &str) -> String {
        let mut raw = url.trim().to_owned();
        if let Some(rest) = raw.strip_prefix("https://") {
            raw = format!("wss://{rest}");
        } else if let Some(rest) = raw.strip_prefix("http://") {
            raw = format!("ws://{rest}");
        }
        while raw.ends_with('/') {
            raw.pop();
        }
        if !raw.ends_with("/relay") {
            raw.push_str("/relay");
        }
        raw
    }

    #[derive(Clone, Debug, PartialEq)]
    pub struct CapabilityDescriptor {
        pub contract_version: u32,
        pub platform: String,
        pub label: String,
        pub max_message_length: i64,
        pub supports_draft_streaming: bool,
        pub supports_edit: bool,
        pub supports_threads: bool,
        pub markdown_dialect: String,
        pub len_unit: String,
        pub emoji: String,
        pub platform_hint: String,
        pub pii_safe: bool,
        pub supports_context: bool,
        pub supports_inchannel_continuable: bool,
        pub supports_block_formatting: bool,
        pub supported_ops: Vec<String>,
    }

    impl Default for CapabilityDescriptor {
        fn default() -> Self {
            Self {
                contract_version: CONTRACT_VERSION,
                platform: String::new(),
                label: String::new(),
                max_message_length: 4096,
                supports_draft_streaming: false,
                supports_edit: false,
                supports_threads: false,
                markdown_dialect: String::new(),
                len_unit: String::new(),
                emoji: "🔌".to_owned(),
                platform_hint: String::new(),
                pii_safe: false,
                supports_context: false,
                supports_inchannel_continuable: false,
                supports_block_formatting: false,
                supported_ops: Vec::new(),
            }
        }
    }

    impl CapabilityDescriptor {
        pub const LEGACY_OPS: [&'static str; 4] = ["send", "edit", "typing", "follow_up"];

        pub fn supports_op(&self, op: &str) -> bool {
            if self.supported_ops.is_empty() {
                Self::LEGACY_OPS.contains(&op)
            } else {
                self.supported_ops.iter().any(|value| value == op)
            }
        }

        pub fn from_json(data: &str) -> Self {
            let value: Value = serde_json::from_str(data).unwrap_or(Value::Null);
            let mut out = Self::default();
            let Some(object) = value.as_object() else {
                return out;
            };
            macro_rules! string_field {
                ($key:literal, $field:ident) => {
                    if let Some(v) = object.get($key).and_then(Value::as_str) {
                        out.$field = v.to_owned();
                    }
                };
            }
            macro_rules! bool_field {
                ($key:literal, $field:ident) => {
                    if let Some(v) = object.get($key).and_then(Value::as_bool) {
                        out.$field = v;
                    }
                };
            }
            if let Some(v) = object.get("contract_version").and_then(Value::as_u64) {
                out.contract_version = v as u32;
            }
            string_field!("platform", platform);
            string_field!("label", label);
            string_field!("markdown_dialect", markdown_dialect);
            string_field!("len_unit", len_unit);
            string_field!("emoji", emoji);
            string_field!("platform_hint", platform_hint);
            bool_field!("supports_draft_streaming", supports_draft_streaming);
            bool_field!("supports_edit", supports_edit);
            bool_field!("supports_threads", supports_threads);
            bool_field!("pii_safe", pii_safe);
            bool_field!("supports_context", supports_context);
            bool_field!(
                "supports_inchannel_continuable",
                supports_inchannel_continuable
            );
            bool_field!("supports_block_formatting", supports_block_formatting);
            if let Some(raw) = object.get("max_message_length") {
                let parsed = raw
                    .as_f64()
                    .map(|v| v as i64)
                    .or_else(|| raw.as_str().and_then(|s| s.parse::<i64>().ok()));
                out.max_message_length = parsed.filter(|v| *v > 0).unwrap_or(4096);
            }
            if let Some(ops) = object.get("supported_ops").and_then(Value::as_array) {
                out.supported_ops = ops
                    .iter()
                    .filter_map(Value::as_str)
                    .filter(|value| !value.is_empty())
                    .map(str::to_owned)
                    .collect();
            }
            out
        }

        pub fn to_json(&self) -> String {
            json!({
                "contract_version": self.contract_version,
                "platform": self.platform,
                "label": self.label,
                "max_message_length": self.max_message_length,
                "supports_draft_streaming": self.supports_draft_streaming,
                "supports_edit": self.supports_edit,
                "supports_threads": self.supports_threads,
                "markdown_dialect": self.markdown_dialect,
                "len_unit": self.len_unit,
                "emoji": self.emoji,
                "platform_hint": self.platform_hint,
                "pii_safe": self.pii_safe,
                "supports_context": self.supports_context,
                "supports_inchannel_continuable": self.supports_inchannel_continuable,
                "supports_block_formatting": self.supports_block_formatting,
                "supported_ops": self.supported_ops,
            })
            .to_string()
        }
    }

    pub fn encode_gateway_frame(frame: &Value) -> String {
        format!("{}\n", frame)
    }

    pub fn decode_frame(line: &str) -> Option<Value> {
        serde_json::from_str(line.trim()).ok()
    }

    pub fn is_expired_close(reason: &str) -> bool {
        reason == EXPIRED_CLOSE_REASON
    }
}

pub mod voice {
    pub const DEFAULT_WAKE: &str = "Hermes";
    pub const NOT_ADDRESSED_NOTE: &str =
        "The user was not addressing you. Do not speak or hand off.";
    pub const ASK_TOOL: &str = "ask_user";

    pub fn wake_gate_active(policy: &str, human_count: usize) -> bool {
        match policy.trim().to_ascii_lowercase().as_str() {
            "false" | "never" | "off" | "0" | "no" => false,
            "true" | "always" | "on" | "1" | "yes" => true,
            _ => human_count >= 2,
        }
    }

    pub fn normalize_wake_names(names: &[String]) -> Vec<String> {
        let mut out = Vec::new();
        for raw in names {
            let parts = raw.split_whitespace().take(2).collect::<Vec<_>>();
            if parts.is_empty() {
                continue;
            }
            let label = parts.join(" ");
            if !out
                .iter()
                .any(|existing: &String| existing.eq_ignore_ascii_case(&label))
            {
                out.push(label);
            }
        }
        out.sort_by(|a, b| {
            b.split_whitespace()
                .count()
                .cmp(&a.split_whitespace().count())
                .then_with(|| b.len().cmp(&a.len()))
                .then_with(|| a.to_ascii_lowercase().cmp(&b.to_ascii_lowercase()))
        });
        out
    }

    /// Mirrors `speech.voice.wake_gate.apply_wake_gate`: returns `(accepted, text)`.
    pub fn apply_wake_gate(
        text: &str,
        policy: &str,
        human_count: usize,
        names: &[String],
    ) -> (bool, String) {
        let cleaned = text.trim();
        if cleaned.is_empty() {
            return (false, String::new());
        }
        if !wake_gate_active(policy, human_count) {
            return (true, cleaned.to_owned());
        }
        let labels = normalize_wake_names(names);
        let labels = if labels.is_empty() {
            vec![DEFAULT_WAKE.to_owned()]
        } else {
            labels
        };
        let lower = cleaned.to_ascii_lowercase();
        for label in &labels {
            let needle = label.to_ascii_lowercase();
            if let Some(rest) = strip_leading(lower.as_str(), cleaned, &needle) {
                return (true, rest);
            }
            if let Some(rest) = strip_trailing(cleaned, &needle) {
                return (true, rest);
            }
        }
        (false, cleaned.to_owned())
    }

    fn strip_leading(lower: &str, original: &str, label: &str) -> Option<String> {
        let mut offset = 0;
        for soft in ["hey ", "ok ", "okay ", "yo "] {
            if lower[offset..].starts_with(soft) {
                offset += soft.len();
                break;
            }
        }
        let rest = lower[offset..].strip_prefix(label)?;
        if !rest.is_empty()
            && rest
                .chars()
                .next()
                .is_some_and(|c| c.is_alphanumeric() || c == '_')
        {
            return None;
        }
        let after = &original[offset + label.len()..];
        Some(
            after
                .trim_start_matches(|c: char| {
                    c.is_whitespace() || matches!(c, ',' | '.' | ':' | ';' | '!' | '-')
                })
                .trim()
                .to_owned(),
        )
    }

    fn strip_trailing(original: &str, lower_label: &str) -> Option<String> {
        let trimmed = original.trim_end_matches(|c: char| {
            c.is_whitespace() || matches!(c, ',' | '.' | ':' | ';' | '!' | '?')
        });
        let lower = trimmed.to_ascii_lowercase();
        let start = lower.len().checked_sub(lower_label.len())?;
        if &lower[start..] != lower_label {
            return None;
        }
        if start > 0 {
            let before = trimmed[..start].chars().next_back();
            if before.is_some_and(|c| c.is_alphanumeric() || c == '_') {
                return None;
            }
        }
        Some(trimmed[..start].trim().to_owned())
    }
}

pub mod media {
    use super::*;
    use base64::engine::general_purpose::STANDARD;
    use base64::Engine as _;

    #[derive(Clone, Debug, PartialEq)]
    pub struct MediaError {
        pub code: &'static str,
        pub message: String,
    }

    fn err(code: &'static str, message: impl Into<String>) -> MediaError {
        MediaError {
            code,
            message: message.into(),
        }
    }

    fn json_truthy(value: Option<&Value>) -> bool {
        match value {
            None | Some(Value::Null) => false,
            Some(Value::Bool(flag)) => *flag,
            Some(Value::Number(number)) => number.as_f64().is_some_and(|value| value != 0.0),
            Some(Value::String(text)) => !text.is_empty(),
            Some(Value::Array(items)) => !items.is_empty(),
            Some(Value::Object(map)) => !map.is_empty(),
        }
    }

    fn audio_format_for_mime(mime: &str) -> Option<&'static str> {
        match mime {
            "audio/wav" | "audio/x-wav" | "audio/wave" => Some("wav"),
            "audio/mpeg" | "audio/mp3" => Some("mp3"),
            _ => None,
        }
    }

    fn audio_format_for_name(name: &str) -> Option<&'static str> {
        match name.trim().to_ascii_lowercase().as_str() {
            "wav" => Some("wav"),
            "mp3" => Some("mp3"),
            _ => None,
        }
    }

    fn decode_strict_base64(data: &str) -> Option<String> {
        let trimmed = data.trim();
        if trimmed.is_empty() {
            return None;
        }
        STANDARD.decode(trimmed).ok().map(|_| trimmed.to_owned())
    }

    pub fn normalize_image_part(part: &Value) -> Result<Value, MediaError> {
        let image_ref = part.get("image_url");
        let detail_fallback = part.get("detail");
        let (url_value, detail) = match image_ref {
            Some(Value::Object(object)) => (
                object.get("url"),
                object.get("detail").or(detail_fallback),
            ),
            other => (other, detail_fallback),
        };
        let Some(url) = url_value.and_then(Value::as_str) else {
            return Err(err(
                "invalid_image_url",
                "Image parts must include a non-empty image URL.",
            ));
        };
        let url = url.trim();
        if url.is_empty() {
            return Err(err(
                "invalid_image_url",
                "Image parts must include a non-empty image URL.",
            ));
        }
        let lowered = url.to_ascii_lowercase();
        if lowered.starts_with("data:") {
            if !lowered.starts_with("data:image/") || !url.contains(',') {
                return Err(err(
                    "unsupported_content_type",
                    "Only image data URLs are supported. Non-image data payloads are not supported.",
                ));
            }
        } else if !lowered.starts_with("https://") && !lowered.starts_with("http://") {
            return Err(err(
                "invalid_image_url",
                "Image inputs must use http(s) URLs or data:image/... URLs.",
            ));
        }
        let detail = match detail {
            None | Some(Value::Null) => None,
            Some(Value::String(text)) if !text.trim().is_empty() => Some(text.trim().to_owned()),
            Some(_) => {
                return Err(err(
                    "invalid_content_part",
                    "Image detail must be a non-empty string when provided.",
                ))
            }
        };
        let mut image_url = json!({"url": url});
        if let Some(detail) = detail {
            image_url["detail"] = json!(detail);
        }
        Ok(json!({"type": "image_url", "image_url": image_url}))
    }

    pub fn normalize_audio_part(part: &Value) -> Result<Value, MediaError> {
        if json_truthy(part.get("file_id")) {
            return Err(err(
                "unsupported_content_type",
                "Audio file_id references are not supported; send the clip inline.",
            ));
        }
        let payload = part.get("input_audio");
        let url = part.get("audio_url").and_then(Value::as_str).map(str::trim);
        let (data_text, format): (Option<String>, Option<&'static str>) =
            if let Some(object) = payload.and_then(Value::as_object) {
                let format = object
                    .get("format")
                    .and_then(Value::as_str)
                    .and_then(audio_format_for_name);
                (
                    object.get("data").and_then(Value::as_str).map(str::to_owned),
                    format,
                )
            } else if let Some(url) =
                url.filter(|url| url.to_ascii_lowercase().starts_with("data:"))
            {
                let (header, data) = url.split_once(',').unwrap_or((url, ""));
                let format = if header.to_ascii_lowercase().contains(";base64") {
                    let mime = header[5..]
                        .split(';')
                        .next()
                        .unwrap_or("")
                        .trim()
                        .to_ascii_lowercase();
                    audio_format_for_mime(&mime)
                } else {
                    None
                };
                (Some(data.to_owned()), format)
            } else {
                return Err(err(
                    "invalid_content_part",
                    "Audio parts must carry input_audio {data, format} or a base64 audio_url data URL.",
                ));
            };
        let Some(format) = format else {
            return Err(err("unsupported_content_type", "Audio must be wav or mp3."));
        };
        let Some(data) = data_text.filter(|data| !data.trim().is_empty()) else {
            return Err(err(
                "invalid_content_part",
                "Audio parts must include non-empty base64 data.",
            ));
        };
        let Some(data) = decode_strict_base64(&data) else {
            return Err(err("invalid_content_part", "Audio data must be valid base64."));
        };
        Ok(json!({"type": "input_audio", "input_audio": {"data": data, "format": format}}))
    }

    pub fn messages_carry_audio(messages: &[Value]) -> bool {
        messages.iter().any(|message| {
            message
                .get("content")
                .and_then(Value::as_array)
                .is_some_and(|parts| {
                    parts.iter().any(|part| {
                        part.get("type").and_then(Value::as_str) == Some("input_audio")
                    })
                })
        })
    }
}

pub mod routing {
    use super::*;

    pub const ROUTING_DB_RETRY_INTERVAL_S: f64 = 5.0;

    #[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
    pub struct RoutingIndexState {
        #[serde(default)]
        pub entries: BTreeMap<String, Value>,
        #[serde(default)]
        pub unparsed_routes: BTreeMap<String, Value>,
        #[serde(default)]
        pub routing_generation: u64,
        #[serde(default)]
        pub last_full_snapshot_generation: u64,
        #[serde(default)]
        pub db_replace_floor: u64,
        #[serde(default)]
        pub key_revisions: BTreeMap<String, u64>,
        #[serde(default)]
        pub key_persistence_fences: BTreeMap<String, Value>,
        #[serde(default)]
        pub persisted_routing_generation: u64,
        #[serde(default)]
        pub fast_persisted_entries: BTreeMap<String, Value>,
        #[serde(default)]
        pub routing_db_sync_pending: bool,
        #[serde(default)]
        pub routing_db_retry_at: f64,
    }

    impl RoutingIndexState {
        pub fn next_generation(&mut self) -> u64 {
            self.routing_generation = self.routing_generation.saturating_add(1);
            self.routing_generation
        }

        pub fn bump_key_revision(&mut self, session_key: &str) -> u64 {
            let revision = self.next_generation();
            self.key_revisions.insert(session_key.to_owned(), revision);
            revision
        }

        pub fn fence_route(&mut self, session_key: &str, entry_json: &str) -> u64 {
            let revision = self.bump_key_revision(session_key);
            self.key_persistence_fences.retain(|_, value| {
                value
                    .get("revision")
                    .and_then(Value::as_u64)
                    .is_some_and(|rev| rev > self.persisted_routing_generation)
            });
            self.key_persistence_fences.insert(
                session_key.to_owned(),
                json!({"revision": revision, "entry": entry_json}),
            );
            revision
        }

        pub fn mark_db_sync(&mut self, failed: bool, now: f64) {
            self.routing_db_sync_pending = failed;
            if failed {
                self.routing_db_retry_at = now + ROUTING_DB_RETRY_INTERVAL_S;
            }
        }

        pub fn db_retry_due(&self, now: f64) -> bool {
            self.routing_db_sync_pending && now >= self.routing_db_retry_at
        }

        pub fn db_index_replace_allowed(&self, generation: u64) -> bool {
            if self.routing_generation > self.db_replace_floor {
                generation > self.db_replace_floor
            } else {
                true
            }
        }
    }

    pub fn save_routing_state(path: &Path, state: &RoutingIndexState) -> std::io::Result<()> {
        let bytes = serde_json::to_vec(state)
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
        write_private(path, &bytes)
    }

    pub fn load_routing_state(path: &Path) -> std::io::Result<RoutingIndexState> {
        let raw = fs::read(path)?;
        serde_json::from_slice(&raw)
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))
    }
}

pub mod pool_claim {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::fs::OpenOptionsExt;

    pub const POOL_CLAIM_SECRET_ENV: &str = "HERMES_POOL_CLAIM_SECRET";
    const MAX_BODY_BYTES: usize = 1024 * 1024;

    #[derive(Clone, Debug, PartialEq)]
    pub struct ClaimResponse {
        pub status: u16,
        pub body: Value,
    }

    fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
        if left.len() != right.len() {
            return false;
        }
        left.iter()
            .zip(right.iter())
            .fold(0_u8, |acc, (a, b)| acc | (a ^ b))
            == 0
    }

    fn unclaimed_secret(root: &Path, secret: Option<&str>) -> Option<String> {
        let secret = secret?.trim();
        if secret.len() < 32 || root.join(".pool_claimed").exists() {
            return None;
        }
        Some(secret.to_owned())
    }

    pub fn available_claim_secret(root: &Path, env_secret: Option<&str>) -> Option<String> {
        let secret = unclaimed_secret(root, env_secret)?;
        if root.join(".pool_claim_started").exists() {
            return None;
        }
        Some(secret)
    }

    fn flatten_config_keys(map: &serde_json::Map<String, Value>) -> Vec<String> {
        fn walk(
            map: &serde_json::Map<String, Value>,
            prefix: &str,
            keys: &mut Vec<String>,
        ) {
            for (name, value) in map {
                let dotted = if prefix.is_empty() {
                    name.clone()
                } else {
                    format!("{prefix}.{name}")
                };
                match value.as_object() {
                    Some(child) if !child.is_empty() => walk(child, &dotted, keys),
                    _ => keys.push(dotted),
                }
            }
        }
        let mut keys = Vec::new();
        walk(map, "", &mut keys);
        keys
    }

    fn deep_merge(base: &mut Value, overlay: &Value) {
        match (base, overlay) {
            (Value::Object(base_map), Value::Object(overlay_map)) => {
                for (key, value) in overlay_map {
                    deep_merge(base_map.entry(key.clone()).or_insert(Value::Null), value);
                }
            }
            (base, overlay) => *base = overlay.clone(),
        }
    }

    /// Mirrors `gateway/pool_claim/http.py` without the HTTP server: status 404 (not a slot),
    /// 401 (bad secret), 413/422 (bad body), 409 (already claimed), 200 `{ok:true}`.
    pub fn claim_response(
        root: &Path,
        env_secret: Option<&str>,
        authorization: Option<&str>,
        body_bytes: &[u8],
    ) -> ClaimResponse {
        let Some(secret) = available_claim_secret(root, env_secret) else {
            return ClaimResponse {
                status: 404,
                body: json!({"detail": "Not Found"}),
            };
        };
        let expected = format!("Bearer {secret}");
        if !authorization
            .is_some_and(|value| constant_time_eq(value.as_bytes(), expected.as_bytes()))
        {
            return ClaimResponse {
                status: 401,
                body: json!({"detail": "A valid pool claim secret is required."}),
            };
        }
        if body_bytes.len() > MAX_BODY_BYTES {
            return ClaimResponse {
                status: 413,
                body: json!({"detail": "Invalid claim size."}),
            };
        }
        let Ok(body) = serde_json::from_slice::<Value>(body_bytes) else {
            return ClaimResponse {
                status: 422,
                body: json!({"detail": "Invalid claim."}),
            };
        };
        let Some(object) = body.as_object() else {
            return ClaimResponse {
                status: 422,
                body: json!({"detail": "Invalid claim."}),
            };
        };
        if object
            .keys()
            .any(|key| !matches!(key.as_str(), "auth_json" | "env" | "config" | "soul"))
        {
            return ClaimResponse {
                status: 422,
                body: json!({"detail": "Invalid claim."}),
            };
        }
        let env = match object.get("env") {
            None => BTreeMap::new(),
            Some(Value::Object(map)) => {
                let mut out = BTreeMap::new();
                for (key, value) in map {
                    let Some(value) = value.as_str() else {
                        return ClaimResponse {
                            status: 422,
                            body: json!({"detail": "Invalid claim."}),
                        };
                    };
                    out.insert(key.clone(), value.to_owned());
                }
                out
            }
            Some(_) => {
                return ClaimResponse {
                    status: 422,
                    body: json!({"detail": "Invalid claim."}),
                }
            }
        };
        if object
            .get("auth_json")
            .is_some_and(|value| !value.is_object() && !value.is_null())
            || object.get("config").is_some_and(|value| !value.is_object())
            || object
                .get("soul")
                .is_some_and(|value| !value.is_string() && !value.is_null())
        {
            return ClaimResponse {
                status: 422,
                body: json!({"detail": "Invalid claim."}),
            };
        }
        let mut locked: Vec<String> = Vec::new();
        if let Some(dir) = crate::config::managed_config_dir() {
            for key in env.keys() {
                if crate::profile_lifecycle::is_env_managed(&dir, key).unwrap_or(false) {
                    let source = dir.join(".env");
                    locked.push(format!(
                        "Cannot set {key}: it is managed by your administrator ({}) and cannot be changed.",
                        source.display()
                    ));
                }
            }
            let overlay_keys = object
                .get("config")
                .and_then(Value::as_object)
                .map(flatten_config_keys)
                .unwrap_or_default();
            if !overlay_keys.is_empty() {
                let pins = crate::profile_lifecycle::managed_config_keys(&dir).unwrap_or_default();
                let mut overlapping: Vec<String> = overlay_keys
                    .iter()
                    .filter(|key| {
                        pins.iter().any(|pin| {
                            format!("{key}.").starts_with(&format!("{pin}."))
                                || format!("{pin}.").starts_with(&format!("{key}."))
                        })
                    })
                    .cloned()
                    .collect();
                overlapping.sort();
                locked.extend(overlapping);
            }
        }
        if !locked.is_empty() {
            return ClaimResponse {
                status: 409,
                body: json!({"detail": format!("Locked settings cannot be claimed: {}", locked.join(", "))}),
            };
        }
        let started = root.join(".pool_claim_started");
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        crate::util::fs_permissions::set_open_options_mode(&mut options, 0o600);
        if options.open(&started).is_err() {
            return ClaimResponse {
                status: 409,
                body: json!({"detail": "This instance has already been claimed."}),
            };
        }
        if let Some(auth_json) = object.get("auth_json").filter(|value| !value.is_null()) {
            let mut store = auth_json.as_object().cloned().unwrap_or_default();
            store.insert("version".to_owned(), json!(1));
            store.insert(
                "updated_at".to_owned(),
                json!(chrono::Utc::now()
                    .to_rfc3339_opts(chrono::SecondsFormat::Micros, false)),
            );
            let bytes = serde_json::to_vec_pretty(&Value::Object(store))
                .unwrap_or_else(|_| b"{}".to_vec());
            if write_private(&root.join("auth.json"), &bytes).is_err() {
                return ClaimResponse {
                    status: 502,
                    body: json!({"detail": "The gateway did not apply the claim."}),
                };
            }
        }
        for (key, value) in &env {
            if crate::memory_providers::save_env_value(root, key, value).is_err() {
                return ClaimResponse {
                    status: 502,
                    body: json!({"detail": "The gateway did not apply the claim."}),
                };
            }
        }
        if let Some(config_overlay) = object
            .get("config")
            .and_then(Value::as_object)
            .filter(|overlay| !overlay.is_empty())
        {
            let home = ProfileHome {
                root: root.to_path_buf(),
                home: root.to_path_buf(),
                name: "default".to_owned(),
            };
            let existing = crate::config::load_explicit(&home, false)
                .unwrap_or_else(|_| serde_yaml::Value::Mapping(serde_yaml::Mapping::new()));
            let mut current: Value = serde_json::to_value(existing).unwrap_or_else(|_| json!({}));
            if !current.is_object() {
                current = json!({});
            }
            deep_merge(&mut current, &Value::Object(config_overlay.clone()));
            let persisted: serde_yaml::Value = serde_json::from_value(current)
                .unwrap_or_else(|_| serde_yaml::Value::Mapping(serde_yaml::Mapping::new()));
            if crate::config::atomic_write(&home.config_path(), &persisted).is_err() {
                return ClaimResponse {
                    status: 502,
                    body: json!({"detail": "The gateway did not apply the claim."}),
                };
            }
        }
        if let Some(soul) = object.get("soul").and_then(Value::as_str) {
            if write_private(&root.join("SOUL.md"), soul.as_bytes()).is_err() {
                return ClaimResponse {
                    status: 502,
                    body: json!({"detail": "The gateway did not apply the claim."}),
                };
            }
        }
        if write_private(&root.join(".pool_claimed"), b"").is_err() {
            return ClaimResponse {
                status: 502,
                body: json!({"detail": "The gateway did not apply the claim."}),
            };
        }
        ClaimResponse {
            status: 200,
            body: json!({"ok": true}),
        }
    }
}
