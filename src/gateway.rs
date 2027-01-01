//! Small, native Rust foundation for the Hermes `hermes-gateway-v1` socket.
//!
//! The wire shapes in this module are copied from the v1.0.2 oracle's
//! `tui_gateway/contracts` models. Admission is deterministic and in-memory; one
//! explicitly configured loopback provider route can additionally run a bounded,
//! gateway-owned provider turn for a session that negotiated the single
//! `clarify` capability. That worker owns the durable store, the capability-scoped
//! tool registry (exactly the negotiated definitions), and the bounded tool loop,
//! and commits its one terminal outcome back under the gateway lock. The module
//! also owns a bounded, session-scoped approval / clarify / secret control
//! lifecycle in memory, including a producer seam that pushes one JSON-RPC server
//! request to attached authenticated viewers and replays unanswered requests in
//! resume/events/hello metadata. Controls never perform vault access, provider
//! execution, or an external effect.
#![allow(clippy::result_large_err)]

mod compat;
pub mod delta;
pub(crate) mod vault;

use crate::agent::{
    build_session_title_input, derive_session_title, extract_model_session_title,
    is_provisional_session_title, is_titleable_user_message, persistent_rejection,
    session_title_prompt, tool_loop_cancelled, Agent, AgentToolOptions, ReasoningConfig,
    ToolRoundCommitFence, TurnEvent,
};
use crate::config;
use crate::controls::{
    ApprovalPrompt, CancelReason, ClarifyPrompt, ControlError, ControlPlane, ControlView,
    SecretKind, SecretPrompt, SessionHandle,
};
use crate::error::AppError;
use crate::home::ProfileHome;
use crate::persistence::{
    now_seconds, MessageInput, RetentionPolicy, SessionMessage, SessionStore, SessionUsageTotals,
    UsageRecord,
};
use crate::provider::{
    default_provider_registry, CompletionMode, Provider, ProviderConversationRequest,
    ProviderMessage, ProviderRoute, MAX_TOOL_CONVERSATION_MESSAGES,
};
use crate::tools::{
    gateway_registry_for_toolsets_with_code_config, CancelToken, CodeExecutionConfig,
    DispatchLimits, DispatchOutcome as ToolDispatchOutcome, DispatchRequest,
    DispatchStatus as ToolDispatchStatus, Scope, ToolRuntime, CLARIFY_TOOLSET,
    CODE_EXECUTION_TOOLSET, MAX_TOOL_TIMEOUT,
};
use crate::turns::{
    InteractiveControlOpener, InteractiveToolHost, PendingTurn, TurnBinding, TurnError,
    TurnExecutor,
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use futures_util::{SinkExt, StreamExt};
use rand::{rngs::OsRng, RngCore};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{json, Map, Number, Value};
use sha2::{Digest, Sha256};
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fmt::{Display, Formatter};
use std::fs;
use std::future::Future;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex, OnceLock,
};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot, watch, Semaphore};
use tokio::task::JoinSet;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tokio_tungstenite::tungstenite::http::{HeaderValue, StatusCode};
use tokio_tungstenite::tungstenite::protocol::Message;
use tokio_tungstenite::{accept_hdr_async_with_config, tungstenite};

pub const GATEWAY_WS_PATH: &str = "/api/ws";
pub const GATEWAY_WS_PROTOCOL: &str = "hermes-gateway-v1";
pub const GATEWAY_WS_TICKET_PREFIX: &str = "hermes-gateway-ticket.";
pub const INVALID_PARAMS_CODE: i32 = 4001;
pub const STORAGE_UNAVAILABLE_CODE: i32 = 5001;
pub const INTERNAL_ERROR_CODE: i32 = -32603;
const MAX_RPC_BYTES: usize = 256 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
const CONTROL_PROTOCOL_VERSION: u64 = 1;
const CONTROL_MAX_REQUEST_BYTES: usize = 64 * 1024;
const CONTROL_MAX_RESPONSE_BYTES: usize = 512 * 1024;
const CONTROL_IO_TIMEOUT: Duration = Duration::from_secs(2);
const WS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_PENDING_CONNECTIONS: usize = 64;
const MAX_PENDING_CONTROL_CONNECTIONS: usize = 32;
/// Bounded server-to-client request/notification queue per WebSocket connection. A viewer that
/// stops reading cannot make the gateway allocate without limit; at least one successful enqueue
/// is required before a producer-created control is kept open.
const MAX_SERVER_REQUEST_QUEUE: usize = 64;
const SERVER_REQUEST_METHODS: &[&str] = &["approval", "clarify", "secret", "sudo"];
const MAX_OUTBOUND_BYTES: usize = 512 * 1024;
const OUTBOUND_IO_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_SESSIONS: usize = 256;
/// Closed sessions retained only until their provider worker reports back. Bounded like the live
/// set; a tombstone is retired by the worker's terminal transition.
const MAX_DRAINING_SESSIONS: usize = MAX_SESSIONS;
/// Steer/redirect texts one running turn may queue before refusing with a quota error.
const MAX_PENDING_CORRECTIONS: usize = 16;
const MAX_MESSAGES_PER_SESSION: usize = 256;
const MAX_EVENT_RING_ENTRIES: usize = 512;
const MAX_EVENT_BYTES_PER_SESSION: usize = 4 * 1024 * 1024;
const MAX_TOTAL_EVENT_BYTES: usize = 64 * 1024 * 1024;
const MAX_SESSION_TEXT_BYTES: usize = 4 * 1024 * 1024;
const MAX_TOTAL_TEXT_BYTES: usize = 64 * 1024 * 1024;
/// The bounded session toolsets this candidate negotiates. Either one is an
/// explicit provider-turn opt-in; `clarify` never implies `code_execution`.
const GATEWAY_TOOLSET_CLARIFY: &str = CLARIFY_TOOLSET;
const GATEWAY_TOOLSET_CODE_EXECUTION: &str = CODE_EXECUTION_TOOLSET;
const GATEWAY_MAX_TOOL_ROUNDS: u32 = 4;
const GATEWAY_MAX_TOOL_CALLS: u32 = 8;
const GATEWAY_MAX_TOOL_CALLS_PER_ROUND: u32 = 4;
const MAX_GATEWAY_PROVIDER_MODEL_BYTES: usize = 128;
const MAX_GATEWAY_FAILURE_BYTES: usize = 2048;
const INTERACTIVE_CAPABILITIES: &[&str] = &[
    "session:create",
    "session:read",
    "session:submit",
    "session:control",
];

// ── JSON-RPC wire primitives ────────────────────────────────────────────────────────────────

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum JsonRpcId {
    String(String),
    Number(Number),
    Null,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct JsonRpcError {
    pub code: i32,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct JsonRpcRequest {
    pub jsonrpc: String,
    pub id: JsonRpcId,
    pub method: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct JsonRpcNotification {
    pub jsonrpc: String,
    pub method: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct JsonRpcResponse {
    pub jsonrpc: String,
    pub id: JsonRpcId,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<JsonRpcError>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GatewayEventParams {
    #[serde(rename = "type")]
    pub event_type: String,
    pub payload: Value,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GatewayEvent {
    pub jsonrpc: String,
    pub method: String,
    pub params: GatewayEventParams,
}

#[derive(Clone, Debug, PartialEq)]
pub enum IncomingRpc {
    Request(JsonRpcRequest),
    Notification(JsonRpcNotification),
    /// A client's answer to a backend-initiated request. This candidate has no execution path that
    /// emits one yet, so the transport only classifies and drops it (the oracle drops an answer for
    /// an id that is no longer open instead of answering the frame with a JSON-RPC error).
    Response(JsonRpcResponse),
}

#[derive(Clone, Debug, PartialEq)]
pub enum RpcParseError {
    Parse,
    InvalidRequest { id: JsonRpcId, message: String },
}

pub fn parse_rpc_frame(raw: &str) -> Result<IncomingRpc, RpcParseError> {
    let value: Value = serde_json::from_str(raw).map_err(|_| RpcParseError::Parse)?;
    let object = value
        .as_object()
        .ok_or_else(|| RpcParseError::InvalidRequest {
            id: JsonRpcId::Null,
            message: "invalid request: expected an object".to_owned(),
        })?;
    let id = object
        .get("id")
        .cloned()
        .map(|value| serde_json::from_value(value).unwrap_or(JsonRpcId::Null))
        .unwrap_or(JsonRpcId::Null);
    if object.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return Err(RpcParseError::InvalidRequest {
            id,
            message: "invalid request: jsonrpc must be \"2.0\"".to_owned(),
        });
    }
    let Some(method) = object.get("method").and_then(Value::as_str) else {
        if !object.contains_key("method")
            && object.contains_key("id")
            && (object.contains_key("result") || object.contains_key("error"))
        {
            // A client answer to a backend-initiated request: no method member, an id, and a
            // result or error member in the oracle's grammar (``is_response_frame``). The
            // candidate has no open-request producer, so every id is unknown and is dropped
            // without a reply.
            return serde_json::from_value(value)
                .map(IncomingRpc::Response)
                .map_err(|_| RpcParseError::InvalidRequest {
                    id,
                    message: "invalid request".to_owned(),
                });
        }
        return Err(RpcParseError::InvalidRequest {
            id,
            message: "invalid request: method must be a non-empty string".to_owned(),
        });
    };
    if method.is_empty() {
        return Err(RpcParseError::InvalidRequest {
            id,
            message: "invalid request: method must be a non-empty string".to_owned(),
        });
    }
    if object.contains_key("id") {
        serde_json::from_value(value)
            .map(IncomingRpc::Request)
            .map_err(|_| RpcParseError::InvalidRequest {
                id,
                message: "invalid request".to_owned(),
            })
    } else {
        serde_json::from_value(value)
            .map(IncomingRpc::Notification)
            .map_err(|_| RpcParseError::InvalidRequest {
                id: JsonRpcId::Null,
                message: "invalid request".to_owned(),
            })
    }
}

// ── Contract models ─────────────────────────────────────────────────────────────────────────

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SkinPayload {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub colors: BTreeMap<String, String>,
    #[serde(default)]
    pub light_colors: BTreeMap<String, String>,
    #[serde(default)]
    pub dark_colors: BTreeMap<String, String>,
    #[serde(default)]
    pub branding: BTreeMap<String, String>,
    #[serde(default)]
    pub banner_logo: String,
    #[serde(default)]
    pub banner_hero: String,
    #[serde(default)]
    pub tool_prefix: String,
    #[serde(default)]
    pub help_header: String,
    #[serde(default)]
    pub profile: Option<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GatewayReadyPayload {
    pub skin: SkinPayload,
    pub change_events: bool,
    pub replay_epoch: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub heartbeat: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_authority: Option<bool>,
    #[serde(default)]
    pub skin_etag: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skin_profile: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile_skins: Option<BTreeMap<String, SkinPayload>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resumed_handshake: Option<bool>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeDescribeParams {}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionCreateDescriptor {
    pub sources: Vec<String>,
    pub parameters: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RuntimeDescribeResult {
    pub instance_id: String,
    pub profile_id: String,
    pub authority_epoch: u64,
    pub capabilities: Vec<String>,
    pub session_create: SessionCreateDescriptor,
    #[serde(default)]
    pub skin: Option<SkinPayload>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CanonicalClientIdentity {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UserDeviceDescriptor {
    pub device_id: String,
    pub mode: String,
    pub os: String,
    pub os_version: String,
    pub arch: String,
    pub hostname: String,
    pub username: String,
    pub home: String,
    pub shell: String,
    pub shell_available: bool,
    pub cwd: String,
    pub temp_dir: String,
    #[serde(default)]
    pub computer_use: bool,
    #[serde(default)]
    pub app_version: String,
    #[serde(default)]
    pub off_profiles: Vec<String>,
    #[serde(default)]
    pub connection_id: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UserDeviceOff {
    pub device_id: String,
    pub mode: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum UserDeviceCapability {
    Descriptor(Box<UserDeviceDescriptor>),
    Off(UserDeviceOff),
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClientCapabilitiesParams {
    #[serde(default)]
    pub server_requests: bool,
    #[serde(default)]
    pub desktop_local: bool,
    #[serde(default)]
    pub client: Option<CanonicalClientIdentity>,
    #[serde(default)]
    pub device: Option<UserDeviceCapability>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ClientCapabilitiesResult {
    pub server_requests: Vec<String>,
    #[serde(default)]
    pub declines_not_shown: bool,
    #[serde(default)]
    pub canonical_clarify_batch: bool,
    #[serde(default)]
    pub client_activity: bool,
    #[serde(default)]
    pub client_activity_connection: bool,
    #[serde(default)]
    pub project_sessions_paging: bool,
    #[serde(default)]
    pub device_bridge: bool,
    #[serde(default)]
    pub device_bridge_profiles: bool,
    #[serde(default)]
    pub device_bridge_connections: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClientHelloParams {
    #[serde(default)]
    pub capabilities: Option<ClientCapabilitiesParams>,
    #[serde(default)]
    pub replay_epoch: Option<String>,
    #[serde(default)]
    pub watermarks: BTreeMap<String, i64>,
    #[serde(default)]
    pub session_epochs: BTreeMap<String, String>,
    #[serde(default)]
    pub session_profiles: BTreeMap<String, String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OpenRequestEntry {
    pub id: String,
    pub method: String,
    pub params: BTreeMap<String, Value>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionResumedResult {
    pub capabilities_result: ClientCapabilitiesResult,
    #[serde(default)]
    pub skin_etag: String,
    #[serde(default)]
    pub per_session_replay: Vec<SessionReplaySnapshot>,
    #[serde(default)]
    pub open_requests: Vec<OpenRequestEntry>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionReplaySnapshot {
    pub session_id: String,
    pub events: Vec<CanonicalReplayEvent>,
    pub latest_seq: u64,
    pub last_sequence: u64,
    pub epoch: String,
    pub replay_epoch: String,
    pub truncated: bool,
    pub snapshot_required: bool,
    pub count: usize,
    #[serde(default)]
    pub open_requests: Option<Vec<OpenRequestEntry>>,
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProfileListParams {
    #[serde(default)]
    pub profile: Option<String>,
    #[serde(default = "default_true")]
    pub include_sessions: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ProfileSessionPreview {
    pub id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub preview: String,
    #[serde(default)]
    pub started_at: f64,
    #[serde(default)]
    pub last_active: f64,
    #[serde(default)]
    pub message_count: u64,
    #[serde(default)]
    pub live_message_count: Option<u64>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ProfileWorkerSession {
    pub id: String,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub last_active: f64,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ProfileCanonicalSession {
    pub id: String,
    pub resolved_id: String,
    #[serde(default)]
    pub root_title: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub preview: String,
    #[serde(default)]
    pub started_at: f64,
    #[serde(default)]
    pub last_active: f64,
    #[serde(default)]
    pub message_count: u64,
    #[serde(default)]
    pub live_message_count: Option<u64>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct CanonicalProfileRow {
    pub name: String,
    pub path: String,
    #[serde(default)]
    pub is_default: bool,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub provider: Option<String>,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub display_name: String,
    #[serde(default)]
    pub skill_count: u64,
    #[serde(default)]
    pub previous_names: Vec<String>,
    #[serde(default)]
    pub last_session: Option<ProfileSessionPreview>,
    #[serde(default)]
    pub worker_session: Option<ProfileWorkerSession>,
    #[serde(default)]
    pub canonical_session: Option<ProfileCanonicalSession>,
    #[serde(default)]
    pub ui_meta_revisions: BTreeMap<String, i64>,
    #[serde(default)]
    pub ui_meta: Option<Value>,
    #[serde(default)]
    pub has_avatar: bool,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CanonicalProfilesResult {
    #[serde(default)]
    pub profiles: Vec<CanonicalProfileRow>,
    #[serde(default = "default_true")]
    pub bot_mode_protocol: bool,
    #[serde(default)]
    pub install_id: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionCreateParams {
    #[serde(default)]
    pub profile: Option<String>,
    #[serde(default)]
    pub cols: Option<i64>,
    #[serde(default)]
    pub messages: Option<Vec<Value>>,
    #[serde(default)]
    pub parent_session_id: Option<String>,
    #[serde(default)]
    pub reasoning_effort: Option<String>,
    #[serde(default)]
    pub fast: Option<bool>,
    #[serde(default)]
    pub close_on_disconnect: bool,
    #[serde(default)]
    pub room_plumbing: bool,
    #[serde(default)]
    pub idempotency_key: Option<String>,
    #[serde(default)]
    pub request_id: Option<String>,
    #[serde(default = "default_source")]
    pub source: String,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub row_cwd: Option<String>,
    #[serde(default)]
    pub project_id: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub provider: Option<String>,
    #[serde(default)]
    pub base_url: Option<String>,
    #[serde(default)]
    pub api_key: Option<String>,
    #[serde(default)]
    pub toolsets: Option<Vec<String>>,
    #[serde(default)]
    pub reasoning: Option<String>,
    #[serde(default)]
    pub max_turns: Option<MaxTurns>,
    #[serde(default)]
    pub ignore_rules: bool,
    #[serde(default)]
    pub yolo: bool,
    #[serde(default)]
    pub safe_mode: bool,
    #[serde(default)]
    pub ignore_user_config: bool,
    #[serde(default)]
    pub skills: Option<Vec<String>>,
    #[serde(default)]
    pub checkpoints: bool,
    #[serde(default)]
    pub accept_hooks: bool,
    #[serde(default)]
    pub pass_session_id: bool,
    #[serde(default)]
    pub editor: Option<BTreeMap<String, Value>>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub hidden: bool,
    #[serde(default)]
    pub follow_profile_config: Option<bool>,
    #[serde(default)]
    pub service_tier: Option<String>,
    #[serde(default)]
    pub cwd_explicit: Option<bool>,
    #[serde(default)]
    pub run_budget: Option<f64>,
    #[serde(default)]
    pub verbose: bool,
    #[serde(default)]
    pub client_env: Option<BTreeMap<String, String>>,
    #[serde(default)]
    pub client: Option<CanonicalClientIdentity>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CanonicalSessionRef {
    pub profile_id: String,
    pub session_id: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AdmissionStatus {
    pub admission_id: String,
    #[serde(rename = "ref")]
    pub reference: CanonicalSessionRef,
    pub sequence: u64,
    pub status: String,
    #[serde(default)]
    pub outcome: Option<String>,
    pub authority_epoch: u64,
    #[serde(default)]
    pub execution_generation: Option<u64>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionResumeParams {
    #[serde(default)]
    pub profile: Option<String>,
    #[serde(default)]
    pub session_id: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub latest: Option<String>,
    #[serde(default)]
    pub workspace: Option<String>,
    #[serde(default)]
    pub source: Option<String>,
    #[serde(default)]
    pub editor: Option<BTreeMap<String, Value>>,
    #[serde(default)]
    pub api_key: Option<String>,
    #[serde(default)]
    pub defer_history: bool,
    #[serde(default)]
    pub omit_messages: bool,
    #[serde(default)]
    pub cols: Option<i64>,
    #[serde(default)]
    pub display_projection: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionCloseParams {
    #[serde(default)]
    pub profile: Option<String>,
    pub session_id: String,
    /// Optional replacement session created by `/new`; when the old live record closes,
    /// clients treat this as one reset transition instead of an unrelated close.
    #[serde(default)]
    pub reset_to_session_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionCloseResult {
    pub closed: bool,
    pub messages: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionDetachParams {
    pub session_id: String,
    pub subscription_id: String,
    #[serde(default)]
    pub end_reason: Option<String>,
    /// Replacement live session this connection already holds, paired with `end_reason`.
    #[serde(default)]
    pub reset_to_session_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionDetachResult {
    pub session_id: String,
    pub subscription_id: String,
    pub detached: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PromptReceiptParams {
    #[serde(default)]
    pub profile: Option<String>,
    pub session_id: String,
    pub admission_id: String,
    #[serde(default)]
    pub include_result: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PromptCancelParams {
    #[serde(default)]
    pub profile: Option<String>,
    pub session_id: String,
    pub admission_id: String,
}

/// Open one bounded approval, clarify, or secret control on an attached session.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ControlOpenParams {
    #[serde(default)]
    pub profile: Option<String>,
    pub session_id: String,
    pub method: String,
    #[serde(default)]
    pub prompt: Value,
    #[serde(default)]
    pub ttl_ms: Option<u64>,
}

/// List pending controls for an attached session.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ControlListParams {
    #[serde(default)]
    pub profile: Option<String>,
    pub session_id: String,
    /// Optional binding generation returned by `control.request`.
    #[serde(default)]
    pub generation: Option<u64>,
}

/// Read one control's lifecycle state for an attached session.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ControlStatusParams {
    #[serde(default)]
    pub profile: Option<String>,
    pub session_id: String,
    pub request_id: String,
    /// Optional binding generation returned by `control.request`.
    #[serde(default)]
    pub generation: Option<u64>,
}

// ── Canonical snapshot/replay models ─────────────────────────────────────────────────────────

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CanonicalSnapshotInfo {
    pub desktop_protocol: String,
    #[serde(default)]
    pub source: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub lazy: Option<bool>,
    #[serde(default)]
    pub profile_id: Option<String>,
    #[serde(default)]
    pub profile_name: Option<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub archived: Option<bool>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct TranscriptMessage {
    pub role: String,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub content: Option<Value>,
    #[serde(default)]
    pub row_id: Option<u64>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CanonicalPendingAdmission {
    pub admission_id: String,
    #[serde(rename = "ref")]
    pub reference: CanonicalSessionRef,
    pub sequence: u64,
    pub status: String,
    #[serde(default)]
    pub outcome: Option<String>,
    pub authority_epoch: u64,
    #[serde(default)]
    pub execution_generation: Option<u64>,
    pub input_id: String,
    pub text: String,
    #[serde(default)]
    pub controls: Option<Vec<String>>,
    #[serde(default)]
    pub steering: Option<bool>,
    #[serde(default)]
    pub display_kind: Option<String>,
    #[serde(default)]
    pub client: Option<CanonicalClientIdentity>,
    #[serde(default)]
    pub automation: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CanonicalSnapshot {
    pub session_id: String,
    pub stored_session_id: String,
    pub messages: Vec<TranscriptMessage>,
    #[serde(default)]
    pub messages_omitted: Option<bool>,
    #[serde(default)]
    pub display_messages: Option<Vec<TranscriptMessage>>,
    pub message_count: u64,
    pub running: bool,
    pub authority_epoch: u64,
    pub replay_epoch: String,
    pub last_sequence: u64,
    pub subscription_id: String,
    pub revision: u64,
    pub execution_generation: u64,
    pub pending: Vec<CanonicalPendingAdmission>,
    #[serde(default)]
    pub queue_held: Option<bool>,
    #[serde(default)]
    pub prompts: Vec<Value>,
    pub info: CanonicalSnapshotInfo,
    #[serde(default)]
    pub pending_connection: Option<Value>,
    #[serde(default)]
    pub todo_state: Option<Value>,
    #[serde(default)]
    pub open_requests: Option<Vec<OpenRequestEntry>>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionListParams {
    #[serde(default)]
    pub profile: Option<String>,
    #[serde(default = "default_scope")]
    pub scope: String,
    #[serde(default = "default_limit")]
    pub limit: i64,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub include_hidden: bool,
    #[serde(default)]
    pub include_archived: bool,
    #[serde(default)]
    pub workspace: Option<String>,
    #[serde(default)]
    pub picker: bool,
    #[serde(default)]
    pub query: Option<String>,
    #[serde(default)]
    pub cursor: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CanonicalSessionListRow {
    pub session_id: String,
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub source: Option<String>,
    #[serde(default)]
    pub started_at: Option<f64>,
    pub message_count: u64,
    pub running: bool,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub resolved_id: Option<String>,
    #[serde(default)]
    pub root_title: Option<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CanonicalListResult {
    pub sessions: Vec<CanonicalSessionListRow>,
    pub scope: String,
    #[serde(default)]
    pub next_cursor: Option<String>,
}

/// `Usage` from the oracle's `tui_gateway/contracts/common.py`: token/cost counters for a
/// session's status bar and `/usage`. Token counters come from the durable ledger written
/// atomically with each provider call's transcript rows; optional fields the oracle omits when
/// unknown stay `None`, and a metered call with no catalog rate sets `pricing_unavailable`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct CanonicalUsage {
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub input: u64,
    #[serde(default)]
    pub output: u64,
    #[serde(default)]
    pub reasoning: u64,
    #[serde(default)]
    pub prompt: u64,
    #[serde(default)]
    pub completion: u64,
    #[serde(default)]
    pub total: u64,
    #[serde(default)]
    pub calls: u64,
    #[serde(default)]
    pub compressions: Option<u64>,
    #[serde(default)]
    pub context_used: Option<u64>,
    #[serde(default)]
    pub context_max: Option<u64>,
    #[serde(default)]
    pub context_percent: Option<u64>,
    #[serde(default)]
    pub context_source: Option<String>,
    #[serde(default)]
    pub context_estimated: Option<bool>,
    #[serde(default)]
    pub cache_hit_pct: Option<u64>,
    #[serde(default)]
    pub cache_read: Option<u64>,
    #[serde(default)]
    pub cache_write: Option<u64>,
    #[serde(default)]
    pub avg_latency_s: Option<f64>,
    #[serde(default)]
    pub avg_tps: Option<f64>,
    #[serde(default)]
    pub active_subagents: Option<u64>,
    #[serde(default)]
    pub dev_credits_spent_micros: Option<i64>,
    #[serde(default)]
    pub cost_usd: Option<f64>,
    #[serde(default)]
    pub cost_status: Option<String>,
    /// Set when a call was metered but its model has no catalog rate, so `cost_usd` is `null`
    /// because pricing is unavailable rather than because the session was free.
    #[serde(default)]
    pub pricing_unavailable: Option<bool>,
    #[serde(default)]
    pub plan_gauge: Option<Value>,
    #[serde(default)]
    pub cache_warm_until: Option<f64>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionInfoParams {
    /// The canonical dispatcher strips a matching `profile` before contract validation, so a
    /// routed client may send it; this gateway validates it like every other session verb.
    #[serde(default)]
    pub profile: Option<String>,
    pub session_id: String,
}

/// `CanonicalSessionInfo` from `tui_gateway/contracts/canonical.py` plus the live counters the
/// TUI reads from the same reply (`message_count`, execution generation, running).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CanonicalSessionInfoResult {
    pub source: String,
    #[serde(default)]
    pub model: Option<String>,
    pub lazy: bool,
    pub profile_id: String,
    pub desktop_protocol: String,
    pub profile_name: String,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub archived: Option<bool>,
    /// The creator's self-declared client label, absent when it sent none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client: Option<CanonicalClientIdentity>,
    #[serde(default)]
    pub started_at: Option<f64>,
    #[serde(default)]
    pub last_active_at: Option<f64>,
    #[serde(default)]
    pub yolo: Option<bool>,
    #[serde(default)]
    pub approval_mode: Option<String>,
    #[serde(default)]
    pub tool_count: Option<u64>,
    pub message_count: u64,
    pub live_message_count: u64,
    pub running: bool,
    #[serde(default)]
    pub turn_started_at: Option<f64>,
    pub stored_session_id: String,
    pub session_key: String,
    pub execution_generation: u64,
    pub revision: u64,
    pub replay_epoch: String,
    pub usage: CanonicalUsage,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionActiveListParams {
    #[serde(default)]
    pub profile: Option<String>,
    #[serde(default)]
    pub current_session_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionActiveItem {
    pub current: bool,
    pub id: String,
    pub last_active: f64,
    pub message_count: u64,
    pub model: String,
    pub preview: String,
    pub session_key: String,
    #[serde(default)]
    pub source: Option<String>,
    pub started_at: f64,
    pub status: String,
    pub title: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionActiveListResult {
    pub sessions: Vec<SessionActiveItem>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionUsageParams {
    #[serde(default)]
    pub profile: Option<String>,
    /// Absent: aggregate every live session this caller owns.
    #[serde(default)]
    pub session_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionUsageResult {
    #[serde(flatten)]
    pub usage: CanonicalUsage,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub sessions: Option<u64>,
    #[serde(default)]
    pub message_count: Option<u64>,
    #[serde(default)]
    pub user_messages: Option<u64>,
    #[serde(default)]
    pub assistant_messages: Option<u64>,
    #[serde(default)]
    pub credits_lines: Option<Vec<String>>,
    #[serde(default)]
    pub credits_usage_window: Option<bool>,
    #[serde(default)]
    pub nous_route: Option<bool>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionTitleParams {
    #[serde(default)]
    pub profile: Option<String>,
    pub session_id: String,
    #[serde(default)]
    pub title: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionTitleResult {
    pub title: String,
    /// Read replies carry the key; set replies carry `pending` instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending: Option<bool>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionInterruptParams {
    #[serde(default)]
    pub profile: Option<String>,
    pub session_id: String,
    /// Canonical Desktop sends the generation it is stopping; omit it for the TUI's
    /// generation-free Stop.
    #[serde(default)]
    pub execution_generation: Option<u64>,
    #[serde(default)]
    pub hold_queue: Option<bool>,
    #[serde(default)]
    pub resume: Option<bool>,
    #[serde(default)]
    pub expected_hosted_task_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionInterruptResult {
    pub status: String,
    #[serde(default)]
    pub interrupted: Option<bool>,
    #[serde(default)]
    pub turn_isolation: Option<bool>,
}

/// `session.steer` / `session.redirect`: text aimed at the turn that currently holds
/// `execution_generation`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionCorrectionParams {
    #[serde(default)]
    pub profile: Option<String>,
    pub session_id: String,
    pub text: String,
    pub execution_generation: u64,
    /// Accepted for wire compatibility; this candidate has no voice chat to stop or speak in.
    #[serde(default)]
    pub voice_aside: Option<Value>,
    /// `session.steer` only: staged `[{path, mime}]` uploads (1–10) from the profile image cache
    /// dir. `session.redirect` refuses the field: attachments are only accepted by a steer.
    #[serde(default)]
    pub attachments: Option<Vec<Attachment>>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionCorrectionResult {
    /// `queued`, `redirected`, or `rejected`.
    pub status: String,
    pub text: String,
    pub execution_generation: u64,
    pub authority_epoch: u64,
    /// Present only on a `rejected` verdict that no live turn could take; safe to submit anew.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivered: Option<bool>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionStatusParams {
    #[serde(default)]
    pub profile: Option<String>,
    pub session_id: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionStatusResult {
    pub output: String,
}

/// `tui_gateway/contracts/tools_commands.py::SlashExecParams`. `command` carries the raw slash
/// input (`/status`, `status`, `/status with args`); the leading slash is optional.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SlashExecParams {
    #[serde(default)]
    pub profile: Option<String>,
    pub session_id: String,
    pub command: String,
    #[serde(default)]
    pub ask_owner: Option<String>,
    #[serde(default)]
    pub attachments: Option<Vec<Attachment>>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionStatsParams {
    #[serde(default)]
    pub profile: Option<String>,
    pub session_id: String,
}

/// `gateway/session_usage.py::usage_stats` and the canonical `SessionStats` contract. Fields the
/// live state cannot know (context compressor figures, latency history, rate limits, subagents)
/// are reported as zero/absent rather than fabricated.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionStatsResult {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub total_tokens: u64,
    pub reasoning_tokens: u64,
    pub api_calls: u64,
    pub last_prompt_tokens: u64,
    pub context_tokens: u64,
    #[serde(default)]
    pub context_length: Option<u64>,
    #[serde(default)]
    pub config_context_length: Option<u64>,
    #[serde(default)]
    pub context_source: Option<String>,
    pub compression_count: u64,
    #[serde(default)]
    pub avg_latency_s: Option<f64>,
    #[serde(default)]
    pub tokens_per_s: Option<f64>,
    pub last_turn_tokens: u64,
    #[serde(default)]
    pub rate_limit: Option<Value>,
    pub active_subagents: u64,
    pub model: String,
    pub provider: String,
    #[serde(default)]
    pub fallback_model: Option<String>,
    #[serde(default)]
    pub plan_gauge: Option<Value>,
    #[serde(default)]
    pub prompt_cache_warm_until: Option<f64>,
    #[serde(default)]
    pub prompt_cache_miss: Option<Value>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionDeleteParams {
    #[serde(default)]
    pub profile: Option<String>,
    pub session_id: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionDeleteResult {
    pub deleted: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionArchiveParams {
    #[serde(default)]
    pub profile: Option<String>,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub session_key: Option<String>,
    #[serde(default)]
    pub archived: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionArchiveResult {
    pub archived: bool,
    pub session_key: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionPruneParams {
    #[serde(default)]
    pub profile: Option<String>,
    #[serde(default)]
    pub filters: Option<BTreeMap<String, Value>>,
    #[serde(default)]
    pub never_active_days: Option<f64>,
    #[serde(default)]
    pub ids: Option<Vec<String>>,
    #[serde(default)]
    pub empty: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionPruneResult {
    pub deleted: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub routing_deleted: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skipped: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skipped_ids: Option<Vec<String>>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionCompressParams {
    #[serde(default)]
    pub profile: Option<String>,
    pub session_id: String,
    #[serde(default)]
    pub focus_topic: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GroupsListParams {
    #[serde(default)]
    pub profile: Option<String>,
    #[serde(default)]
    pub include_disbanded: Option<bool>,
    #[serde(default)]
    pub limit: Option<u64>,
    #[serde(default)]
    pub offset: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GroupsListResult {
    pub rooms: Vec<Value>,
    #[serde(default)]
    pub next_offset: Option<u64>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GroupsCapabilitiesParams {
    #[serde(default)]
    pub profile: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RoomLinkStatus {
    pub enabled: bool,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GroupsCapabilitiesResult {
    pub protocol_version: u64,
    pub driver: bool,
    pub persistent_process: bool,
    pub authority_gateway_id: String,
    pub room_link: RoomLinkStatus,
    pub features: Vec<String>,
    pub methods: Vec<String>,
    pub max_log_limit: u64,
    #[serde(default)]
    pub seatable_profiles: Option<Vec<String>>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApprovalModeParams {
    #[serde(default)]
    pub profile: Option<String>,
    /// Absent: read. Present: persist the new mode (`manual`, `smart`, or `off`).
    #[serde(default)]
    pub mode: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ApprovalModeResult {
    pub key: String,
    pub value: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SkillsChangedParams {
    #[serde(default)]
    pub profile: Option<String>,
    /// The revision the caller last observed; the reply reports whether it moved.
    #[serde(default)]
    pub known_revision: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SkillsChangedResult {
    pub revision: u64,
    pub changed: bool,
    pub signature: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReloadMcpParams {
    #[serde(default)]
    pub profile: Option<String>,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub confirm: bool,
    #[serde(default)]
    pub always: bool,
    /// Word typed after `/reload mcp` (`now`, `always`, `cancel`, …).
    #[serde(default)]
    pub answer: Option<String>,
    #[serde(default)]
    pub rev: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PreviewVaultOperation {
    pub operation: String,
    #[serde(default)]
    pub target: Option<String>,
    #[serde(default)]
    pub expression: Option<String>,
}

/// Server-request shape (`tui_gateway/contracts/server_requests.py`); exposed here as a client
/// call only so an absent desktop bridge is refused explicitly instead of looking unknown.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PreviewActParams {
    pub session_id: String,
    pub action: String,
    #[serde(default, rename = "ref")]
    pub reference: Option<String>,
    #[serde(default)]
    pub selector: Option<String>,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub key: Option<String>,
    #[serde(default)]
    pub submit: Option<bool>,
    #[serde(default)]
    pub full: Option<bool>,
    #[serde(default)]
    pub to: Option<String>,
    #[serde(default)]
    pub amount: Option<i64>,
    #[serde(default)]
    pub max: Option<i64>,
    #[serde(default)]
    pub allow_shortcut: Option<bool>,
    #[serde(default)]
    pub vault: Option<PreviewVaultOperation>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NotificationShowParams {
    #[serde(default)]
    pub profile: Option<String>,
    #[serde(default)]
    pub session_id: Option<String>,
    pub text: String,
    #[serde(default)]
    pub level: Option<String>,
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub ttl_ms: Option<u64>,
    #[serde(default)]
    pub key: Option<String>,
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub detail: Option<String>,
}

// ── Gateway surface parameters ──────────────────────────────────────────────────────────────
//
// Every surface verb validates with a `deny_unknown_fields` struct: an unknown or mistyped
// member is the JSON-RPC invalid-params error (-32602) with the offending field named.

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CronListParams {
    #[serde(default)]
    pub profile: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CronJobParams {
    #[serde(default)]
    pub profile: Option<String>,
    /// Job id, or a unique case-insensitive job name (the tool's own resolution rule).
    #[serde(alias = "name")]
    pub job_id: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KanbanBoardsParams {
    #[serde(default)]
    pub profile: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KanbanListParams {
    #[serde(default)]
    pub profile: Option<String>,
    /// Only the profile's default board exists in this runtime; any other slug is refused.
    #[serde(default)]
    pub board: Option<String>,
    #[serde(default)]
    pub assignee: Option<String>,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub tenant: Option<String>,
    #[serde(default)]
    pub include_archived: Option<bool>,
    #[serde(default)]
    pub limit: Option<u64>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KanbanShowParams {
    #[serde(default)]
    pub profile: Option<String>,
    #[serde(default)]
    pub board: Option<String>,
    pub task_id: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryListParams {
    #[serde(default)]
    pub profile: Option<String>,
    /// `memory` (default) or `user`.
    #[serde(default)]
    pub target: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryAddParams {
    #[serde(default)]
    pub profile: Option<String>,
    #[serde(default)]
    pub target: Option<String>,
    pub content: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryRemoveParams {
    #[serde(default)]
    pub profile: Option<String>,
    #[serde(default)]
    pub target: Option<String>,
    pub old_text: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FilesListParams {
    #[serde(default)]
    pub profile: Option<String>,
    /// Explicit workspace root; absent uses the filesystem tools' own default
    /// (`HERMES_WORKSPACE`, else the process working directory).
    #[serde(default)]
    pub workspace: Option<String>,
    pub path: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FilesReadParams {
    #[serde(default)]
    pub profile: Option<String>,
    #[serde(default)]
    pub workspace: Option<String>,
    pub path: String,
    #[serde(default)]
    pub offset: Option<i64>,
    #[serde(default)]
    pub limit: Option<u64>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionHistoryParams {
    #[serde(default)]
    pub profile: Option<String>,
    pub session_id: String,
    #[serde(default)]
    pub offset: Option<u64>,
    #[serde(default)]
    pub limit: Option<u64>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionSearchParams {
    #[serde(default)]
    pub profile: Option<String>,
    pub query: String,
    #[serde(default)]
    pub limit: Option<u64>,
    #[serde(default)]
    pub session_id: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionEventsSinceParams {
    #[serde(default)]
    pub profile: Option<String>,
    pub session_id: String,
    #[serde(default)]
    pub last_sequence: u64,
    #[serde(default)]
    pub last_seen: u64,
    #[serde(default)]
    pub replay_epoch: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CanonicalReplayEvent {
    #[serde(rename = "type")]
    pub event_type: String,
    pub session_id: String,
    pub payload: BTreeMap<String, Value>,
    pub replay_epoch: String,
    pub seq: u64,
    #[serde(default)]
    pub authority_epoch: Option<u64>,
    #[serde(default)]
    pub execution_generation: Option<u64>,
    #[serde(default)]
    pub admission_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CanonicalEventsResult {
    pub events: Vec<CanonicalReplayEvent>,
    pub latest_seq: u64,
    pub last_sequence: u64,
    pub epoch: String,
    pub replay_epoch: String,
    pub truncated: bool,
    pub snapshot_required: bool,
    pub count: usize,
    #[serde(default)]
    pub open_requests: Option<Vec<OpenRequestEntry>>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Attachment {
    pub path: String,
    pub mime: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionSubmitParams {
    #[serde(default)]
    pub profile: Option<String>,
    pub session_id: String,
    pub text: String,
    #[serde(default)]
    pub submission_id: Option<String>,
    #[serde(default)]
    pub input_id: Option<String>,
    #[serde(default)]
    pub queued: bool,
    #[serde(default)]
    pub attachments: Option<Vec<Attachment>>,
    /// Optional cancel-and-submit: when this names the session's active admission, `prompt.submit`
    /// claims that turn terminal (`cancelled`/`interrupted`) under the same lock before admitting
    /// the new prompt. An admission that is not active is ignored.
    #[serde(default)]
    pub interrupt_admission_id: Option<String>,
    #[serde(default)]
    pub finite: bool,
    #[serde(default)]
    pub unattended: bool,
    #[serde(default)]
    pub hermes_launched: bool,
    #[serde(default)]
    pub surface: Option<String>,
    #[serde(default)]
    pub voice_context: Option<String>,
    #[serde(default)]
    pub interrupted: bool,
    #[serde(default)]
    pub voice_turn: bool,
    #[serde(default)]
    pub display_kind: Option<String>,
    #[serde(default)]
    pub title_preview: Option<String>,
    #[serde(default)]
    pub turn_author: Option<CanonicalTurnAuthor>,
    #[serde(default)]
    pub api_text: Option<String>,
    #[serde(default)]
    pub model_override: Option<CanonicalModelOverride>,
    #[serde(default)]
    pub clarify_batch: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CanonicalTurnAuthor {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub is_bot: bool,
    #[serde(default)]
    pub origin: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CanonicalModelOverride {
    pub model: String,
    #[serde(default)]
    pub provider: Option<String>,
    #[serde(default)]
    pub reasoning: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum CanonicalSubmitResult {
    Admission(AdmissionStatus),
    VoiceStopped(BTreeMap<String, bool>),
}

pub type PromptSubmitParams = SessionSubmitParams;
pub type PromptSubmitResult = CanonicalSubmitResult;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum MaxTurns {
    Integer(i64),
    Text(String),
}

fn default_true() -> bool {
    true
}

fn default_source() -> String {
    "cli".to_owned()
}

fn default_scope() -> String {
    "live".to_owned()
}

fn default_limit() -> i64 {
    200
}

fn normalized_submission_params(params: &SessionSubmitParams) -> Result<Value, String> {
    let mut value = serde_json::to_value(params).map_err(|error| error.to_string())?;
    if let Some(object) = value.as_object_mut() {
        object.remove("submission_id");
        object.remove("input_id");
        object.remove("interrupt_admission_id");
    }
    Ok(value)
}

const MAX_ATTACHMENTS_PER_REQUEST: usize = 10;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SideAgentParams {
    #[serde(default)]
    pub profile: Option<String>,
    pub session_id: String,
    pub text: String,
    /// `prompt.btw` only (the oracle's side-question contract): staged `[{path, mime}]` uploads.
    #[serde(default)]
    pub attachments: Option<Vec<Attachment>>,
}

fn admissible_attachment_mime(mime: &str) -> bool {
    matches!(
        mime,
        "image/png" | "image/jpeg" | "image/gif" | "image/webp"
    ) || mime.starts_with("audio/")
        || mime.starts_with("video/")
}

/// Wire `attachments: [{path, mime}]` → resolved `(staged_path, mime)` pairs. Mirrors the
/// oracle's `admit_attachments` shape and staging rule: 1–10 entries, admissible MIME, absolute
/// path whose resolved parent is this profile's image cache staging dir (symlinks cannot escape
/// it), regular readable file.
fn validate_attachments(
    home: &ProfileHome,
    attachments: Option<&[Attachment]>,
) -> Result<Vec<(PathBuf, String)>, String> {
    let Some(attachments) = attachments else {
        return Ok(Vec::new());
    };
    if attachments.is_empty() || attachments.len() > MAX_ATTACHMENTS_PER_REQUEST {
        return Err("attachments must contain 1 to 10 entries".to_owned());
    }
    let staging = fs::canonicalize(crate::home::HomeLayout::for_home(&home.home).image_cache_dir())
        .map_err(|_| "attachment staging directory is unavailable".to_owned())?;
    let mut resolved = Vec::with_capacity(attachments.len());
    for attachment in attachments {
        if !admissible_attachment_mime(&attachment.mime) {
            return Err("unsupported attachment type".to_owned());
        }
        let path = Path::new(&attachment.path);
        if attachment.path.is_empty() || !path.is_absolute() {
            return Err("attachment path must be an absolute path".to_owned());
        }
        let canonical =
            fs::canonicalize(path).map_err(|_| "attachment file is not available".to_owned())?;
        if canonical.parent() != Some(staging.as_path()) {
            return Err("attachment path is outside the image staging directory".to_owned());
        }
        let metadata =
            fs::metadata(&canonical).map_err(|_| "attachment file is not available".to_owned())?;
        if !metadata.is_file() {
            return Err("attachment path is not a regular file".to_owned());
        }
        fs::File::open(&canonical).map_err(|_| "attachment file is not readable".to_owned())?;
        resolved.push((canonical, attachment.mime.clone()));
    }
    Ok(resolved)
}

/// Display name for an audio/video note: the original name embedded in a
/// `<id>_<id>_<original>` staging filename, else the basename.
fn attachment_display_name(path: &Path) -> String {
    let basename = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("");
    let name = basename
        .split_once('_')
        .and_then(|(_, rest)| rest.split_once('_').map(|(_, original)| original))
        .unwrap_or(basename);
    let cleaned: String = name
        .chars()
        .map(|character| {
            if character.is_alphanumeric() || matches!(character, '.' | '-' | '_' | ' ') {
                character
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() {
        basename.to_owned()
    } else {
        cleaned
    }
}

/// Non-native media fallback: the oracle's `steer_media_text` wording for image, audio and video
/// attachments. The provider message path carries text only (`ProviderMessage::to_wire` rejects
/// native parts), so each file rides as an agent-readable path note ahead of the user's text.
fn attachment_delivery_text(text: &str, attachments: &[(PathBuf, String)]) -> String {
    if attachments.is_empty() {
        return text.trim().to_owned();
    }
    let images: Vec<&PathBuf> = attachments
        .iter()
        .filter(|(_, mime)| mime.starts_with("image/"))
        .map(|(path, _)| path)
        .collect();
    let audio: Vec<&PathBuf> = attachments
        .iter()
        .filter(|(_, mime)| mime.starts_with("audio/"))
        .map(|(path, _)| path)
        .collect();
    let video: Vec<&PathBuf> = attachments
        .iter()
        .filter(|(_, mime)| mime.starts_with("video/"))
        .map(|(path, _)| path)
        .collect();
    let mut media_notes = String::new();
    for (kind, noun, verb, tool, paths) in [
        (
            "an audio file attachment",
            "audio",
            "transcribe or process",
            "a transcription or media tool",
            &audio,
        ),
        (
            "a video attachment",
            "video",
            "inspect or process",
            "a video analysis or media tool",
            &video,
        ),
    ] {
        for path in paths {
            let display = attachment_display_name(path);
            let agent_path = path.display();
            media_notes = format!(
                "[The user sent {kind}: '{display}'. It is saved at: {agent_path}. Its content is not inlined here. If the user's request involves what the {noun} contains, {verb} it yourself — for example by passing the path to {tool} — instead of asking the user to describe it. Only ask what to do with it if their intent is genuinely unclear.]\n\n{media_notes}"
            );
        }
    }
    let notes = media_notes.trim();
    let image_notes = images
        .iter()
        .map(|path| {
            format!(
                "[The user attached an image with this message. It is saved at: {path}. Its content is not inlined here: look at it yourself with vision_analyze using image_url: {path} instead of asking the user to describe it.]",
                path = path.display()
            )
        })
        .collect::<Vec<_>>()
        .join("\n\n");
    [image_notes.as_str(), notes, text.trim()]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn next_side_task_suffix() -> u32 {
    let mut bytes = [0u8; 4];
    OsRng.fill_bytes(&mut bytes);
    u32::from_le_bytes(bytes) & 0x00ff_ffff
}

/// Text-only transcript rows (user / assistant) rebuilt as provider conversation messages,
/// keeping the newest `keep_last` rows so the provider's bounded conversation window holds.
fn provider_history_from_transcript(
    messages: &[TranscriptMessage],
    keep_last: usize,
) -> (Vec<ProviderMessage>, Vec<(String, String)>) {
    let mut rows: Vec<(String, String)> = messages
        .iter()
        .filter_map(|message| match message.role.as_str() {
            "user" | "assistant" => message
                .text
                .as_deref()
                .filter(|text| !text.trim().is_empty())
                .map(|text| (message.role.clone(), text.to_owned())),
            _ => None,
        })
        .collect();
    if rows.len() > keep_last {
        rows.drain(..rows.len() - keep_last);
    }
    let wire = rows
        .iter()
        .map(|(role, text)| match role.as_str() {
            "assistant" => ProviderMessage::assistant_tool_calls(text.clone(), Vec::new()),
            _ => ProviderMessage::user(text.clone()),
        })
        .collect();
    (wire, rows)
}

const PROMPT_SUGGESTION_PROMPT: &str = "Predict the next message the user will type in this chat, in their own voice. Reply with only that message: one line of 2 to 12 words, no quotes, no tools. Reply NONE only if there is no plausible follow-up.";
const PROMPT_SUGGESTION_MAX_CHARS: usize = 120;
const PROMPT_SUGGESTION_MAX_WORDS: usize = 14;

/// `display.prompt_suggestions`, default on; an unreadable config keeps the oracle's off default.
fn prompt_suggestions_enabled(home: &ProfileHome) -> bool {
    let Ok(loaded) = config::load_explicit(home, false) else {
        return false;
    };
    match config::get(&loaded, "display.prompt_suggestions") {
        None | Some(serde_yaml::Value::Null) => true,
        Some(serde_yaml::Value::Bool(enabled)) => *enabled,
        Some(serde_yaml::Value::Number(number)) => number.as_f64().unwrap_or(1.0) != 0.0,
        Some(serde_yaml::Value::String(text)) => !matches!(
            text.trim().to_ascii_lowercase().as_str(),
            "false" | "0" | "off" | "no" | ""
        ),
        _ => true,
    }
}

/// Oracle `_worth_predicting`: a text-only assistant ending, at least two assistant messages,
/// and a cache-hit prompt so the prediction replays the cached transcript cheaply. The oracle's
/// local-server suppression is omitted on purpose: this candidate's gateway provider route is
/// loopback-only, so honoring it would disable suggestions for every route.
fn prompt_suggestion_eligible(messages: &[TranscriptMessage], usage: Option<UsageRecord>) -> bool {
    let Some(last) = messages.last() else {
        return false;
    };
    if last.role != "assistant"
        || last
            .text
            .as_deref()
            .map_or(true, |text| text.trim().is_empty())
    {
        return false;
    }
    if messages
        .iter()
        .filter(|message| message.role == "assistant")
        .count()
        < 2
    {
        return false;
    }
    let Some(usage) = usage else {
        return false;
    };
    usage
        .cached_tokens
        .saturating_add(usage.cache_creation_tokens)
        > 0
        && usage.completion_tokens <= 8000
}

/// Oracle `clean_suggestion`: the model's reply as a composer suggestion, or None when it is
/// empty/NONE, multi-line, too long, markup, the assistant's voice, or the last user message.
fn clean_prompt_suggestion(raw: &str, history: &[(String, String)]) -> Option<String> {
    let trimmed = raw.trim();
    let mut candidate = trimmed;
    if let Some((label, rest)) = candidate.split_once(':') {
        if matches!(
            label.trim().to_ascii_lowercase().as_str(),
            "suggestion" | "prediction" | "next" | "user" | "me"
        ) {
            candidate = rest.trim_start();
        }
    }
    let candidate = candidate
        .trim()
        .trim_matches(|character| matches!(character, '"' | '\'' | '“' | '”' | '‘' | '’' | '`'))
        .trim();
    if candidate.is_empty() {
        return None;
    }
    let no_answer = candidate
        .to_ascii_lowercase()
        .trim_end_matches(['.', '!'])
        .to_owned();
    if matches!(
        no_answer.as_str(),
        "none" | "no suggestion" | "nothing" | "n/a"
    ) {
        return None;
    }
    if candidate.contains('\n')
        || candidate.chars().count() > PROMPT_SUGGESTION_MAX_CHARS
        || candidate.split_whitespace().count() > PROMPT_SUGGESTION_MAX_WORDS
    {
        return None;
    }
    if candidate.starts_with(['[', '(', '<', '#', '*', '>', '-', '|']) || candidate.contains("**") {
        return None;
    }
    let lower = candidate.to_ascii_lowercase();
    const ASSISTANT_VOICE: [&str; 8] = [
        "i'll",
        "i will",
        "let me",
        "here's",
        "here is",
        "you can",
        "you could",
        "you should",
    ];
    for prefix in ASSISTANT_VOICE {
        if lower == prefix || lower.starts_with(&format!("{prefix} ")) {
            return None;
        }
    }
    if let Some((_, last_user)) = history.iter().rev().find(|(role, _)| role == "user") {
        if last_user.trim().to_lowercase() == candidate.to_lowercase() {
            return None;
        }
    }
    Some(candidate.to_owned())
}

/// The candidate negotiates at most the two explicit session capabilities.
/// An absent or empty list is the ordinary no-capability session; duplicates,
/// unknown values, and anything outside this set fail closed.
fn normalize_toolsets(toolsets: Option<&[String]>) -> Result<Vec<String>, &'static str> {
    let Some(toolsets) = toolsets.filter(|toolsets| !toolsets.is_empty()) else {
        return Ok(Vec::new());
    };
    let mut clarify = false;
    let mut code_execution = false;
    for toolset in toolsets {
        if toolset == GATEWAY_TOOLSET_CLARIFY && !clarify {
            clarify = true;
        } else if toolset == GATEWAY_TOOLSET_CODE_EXECUTION && !code_execution {
            code_execution = true;
        } else {
            return Err(
                "toolsets may contain only the distinct bounded session capabilities \"clarify\" and \"code_execution\"",
            );
        }
    }
    let mut normalized = Vec::with_capacity(2);
    if clarify {
        normalized.push(GATEWAY_TOOLSET_CLARIFY.to_owned());
    }
    if code_execution {
        normalized.push(GATEWAY_TOOLSET_CODE_EXECUTION.to_owned());
    }
    Ok(normalized)
}

// ── Ticket/auth foundation ─────────────────────────────────────────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TicketPurpose {
    Interactive,
    NativeHttp,
    NativeProfileCreate,
    NativeProfileRegistry,
    Exposure,
    WorkerAdoption,
    LocalControl,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TicketGrant {
    pub instance_id: String,
    pub profile_id: String,
    pub subject: String,
    pub purpose: TicketPurpose,
    pub scope: String,
    pub capabilities: Vec<String>,
    pub via: Option<String>,
    pub refuse_restart_wait: bool,
    pub expires_at: Instant,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TicketError {
    Invalid,
    Expired,
    BindingMismatch,
    Capacity,
}

impl Display for TicketError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid => f.write_str("invalid ticket"),
            Self::Expired => f.write_str("expired ticket"),
            Self::BindingMismatch => f.write_str("ticket binding rejected"),
            Self::Capacity => f.write_str("ticket capacity exhausted"),
        }
    }
}

impl std::error::Error for TicketError {}

struct TicketEntry {
    grant: TicketGrant,
}

pub struct TicketStore {
    instance_id: String,
    profile_id: String,
    ttl: Duration,
    max_entries: usize,
    entries: Mutex<HashMap<[u8; 32], TicketEntry>>,
    revoked: AtomicBool,
}

impl TicketStore {
    pub fn new(instance_id: impl Into<String>, profile_id: impl Into<String>) -> Self {
        Self {
            instance_id: instance_id.into(),
            profile_id: profile_id.into(),
            ttl: Duration::from_secs(30),
            max_entries: 1024,
            entries: Mutex::new(HashMap::new()),
            revoked: AtomicBool::new(false),
        }
    }

    pub fn with_ttl(
        instance_id: impl Into<String>,
        profile_id: impl Into<String>,
        ttl: Duration,
    ) -> Self {
        Self {
            ttl,
            ..Self::new(instance_id, profile_id)
        }
    }

    pub fn mint(&self, purpose: TicketPurpose) -> Result<String, TicketError> {
        self.mint_for(&self.profile_id, "local", purpose, "profile")
    }

    pub fn mint_at(&self, purpose: TicketPurpose, now: Instant) -> Result<String, TicketError> {
        self.mint_for_at_with_options(
            &self.profile_id,
            "local",
            purpose,
            "profile",
            false,
            None,
            now,
        )
    }

    pub fn mint_for(
        &self,
        profile_id: &str,
        subject: &str,
        purpose: TicketPurpose,
        scope: &str,
    ) -> Result<String, TicketError> {
        self.mint_for_at_with_options(
            profile_id,
            subject,
            purpose,
            scope,
            false,
            None,
            Instant::now(),
        )
    }

    pub fn mint_for_options(
        &self,
        profile_id: &str,
        subject: &str,
        purpose: TicketPurpose,
        scope: &str,
        refuse_restart_wait: bool,
        via: Option<&str>,
    ) -> Result<String, TicketError> {
        self.mint_for_at_with_options(
            profile_id,
            subject,
            purpose,
            scope,
            refuse_restart_wait,
            via,
            Instant::now(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn mint_for_at_with_options(
        &self,
        profile_id: &str,
        subject: &str,
        purpose: TicketPurpose,
        scope: &str,
        refuse_restart_wait: bool,
        via: Option<&str>,
        now: Instant,
    ) -> Result<String, TicketError> {
        if self.revoked.load(Ordering::Acquire)
            || profile_id != self.profile_id
            || subject.is_empty()
            || subject.len() > 256
            // This candidate has only the profile-scoped interactive WebSocket consumer. Do not
            // mint grants for the oracle's other consumers until their authorization paths exist.
            || scope != "profile"
            || purpose != TicketPurpose::Interactive
            || via.is_some_and(|value| {
                value != "dashboard-login" || purpose != TicketPurpose::Interactive
            })
        {
            return Err(TicketError::BindingMismatch);
        }
        let mut entries = self.entries.lock().map_err(|_| TicketError::Capacity)?;
        entries.retain(|_, entry| entry.grant.expires_at > now);
        if entries.len() >= self.max_entries {
            return Err(TicketError::Capacity);
        }
        let mut bytes = [0_u8; 32];
        OsRng.fill_bytes(&mut bytes);
        let ticket = URL_SAFE_NO_PAD.encode(bytes);
        let digest: [u8; 32] = Sha256::digest(ticket.as_bytes()).into();
        let capabilities = INTERACTIVE_CAPABILITIES
            .iter()
            .map(|value| (*value).to_owned())
            .collect();
        entries.insert(
            digest,
            TicketEntry {
                grant: TicketGrant {
                    instance_id: self.instance_id.clone(),
                    profile_id: profile_id.to_owned(),
                    subject: subject.to_owned(),
                    purpose,
                    scope: scope.to_owned(),
                    capabilities,
                    via: via.map(str::to_owned),
                    refuse_restart_wait,
                    expires_at: now + self.ttl,
                },
            },
        );
        Ok(ticket)
    }

    pub fn redeem(
        &self,
        ticket: &str,
        instance_id: &str,
        profile_id: &str,
        purpose: TicketPurpose,
    ) -> Result<TicketGrant, TicketError> {
        self.redeem_at(ticket, instance_id, profile_id, purpose, Instant::now())
    }

    pub fn redeem_at(
        &self,
        ticket: &str,
        instance_id: &str,
        profile_id: &str,
        purpose: TicketPurpose,
        now: Instant,
    ) -> Result<TicketGrant, TicketError> {
        if self.revoked.load(Ordering::Acquire) || !valid_ticket_text(ticket) {
            return Err(TicketError::Invalid);
        }
        let digest: [u8; 32] = Sha256::digest(ticket.as_bytes()).into();
        let mut entries = self.entries.lock().map_err(|_| TicketError::Invalid)?;
        let entry = entries.get(&digest).ok_or(TicketError::Invalid)?;
        if entry.grant.expires_at <= now {
            entries.remove(&digest);
            return Err(TicketError::Expired);
        }
        if entry.grant.instance_id != instance_id
            || entry.grant.profile_id != profile_id
            || entry.grant.purpose != purpose
            || entry.grant.scope != "profile"
        {
            return Err(TicketError::BindingMismatch);
        }
        let entry = entries.remove(&digest).ok_or(TicketError::Invalid)?;
        Ok(entry.grant)
    }

    pub fn outstanding(&self) -> bool {
        if self.revoked.load(Ordering::Acquire) {
            return false;
        }
        let now = Instant::now();
        self.entries
            .lock()
            .map(|entries| entries.values().any(|entry| entry.grant.expires_at > now))
            .unwrap_or(false)
    }

    pub fn revoke(&self) {
        self.revoked.store(true, Ordering::Release);
        if let Ok(mut entries) = self.entries.lock() {
            entries.clear();
        }
    }
}

pub fn validate_gateway_subprotocols(protocols: &[String]) -> Result<String, TicketError> {
    if protocols.len() != 2
        || protocols
            .iter()
            .filter(|value| value.as_str() == GATEWAY_WS_PROTOCOL)
            .count()
            != 1
    {
        return Err(TicketError::Invalid);
    }
    let tickets: Vec<&str> = protocols
        .iter()
        .filter_map(|value| value.strip_prefix(GATEWAY_WS_TICKET_PREFIX))
        .collect();
    if tickets.len() != 1 || tickets[0].is_empty() {
        return Err(TicketError::Invalid);
    }
    Ok(tickets[0].to_owned())
}

pub fn query_contains_ticket(query: Option<&str>) -> bool {
    query.is_some_and(|value| {
        value.split('&').any(|part| {
            let mut fields = part.splitn(2, '=');
            let key = percent_decode_query_component(fields.next().unwrap_or_default());
            let value = percent_decode_query_component(fields.next().unwrap_or_default());
            key.is_none()
                || value.is_none()
                || key.as_deref() == Some("ticket")
                || value.as_deref().is_some_and(|text| text.contains("ticket"))
        })
    })
}

fn valid_ticket_text(ticket: &str) -> bool {
    !ticket.is_empty()
        && ticket.len() <= 256
        && ticket
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

fn valid_authenticated_subject(subject: &str) -> bool {
    let Some(encoded) = subject.strip_prefix("auth:v1:") else {
        return false;
    };
    serde_json::from_str::<Vec<String>>(encoded)
        .map(|parts| parts.len() == 3)
        .unwrap_or(false)
}

// ── Canonical client identity and user device declaration ──────────────────────────────────
//
// `client.capabilities` and the folded `client.hello` apply one declaration through the same
// rule: a malformed client label or device descriptor refuses the whole call (4001) before any
// part of it takes effect. The identity is attribution only; the device bridge itself is not
// served here, so this candidate validates the descriptor and reports the bridge as absent.

fn canonical_client_problem(client: &CanonicalClientIdentity) -> Option<String> {
    let mut name = client.name.chars();
    let valid_name = matches!(name.next(), Some(first) if first.is_ascii_lowercase() || first.is_ascii_digit())
        && client.name.len() <= 64
        && name.all(|value| {
            value.is_ascii_lowercase() || value.is_ascii_digit() || matches!(value, '.' | '_' | '-')
        });
    if !valid_name {
        return Some(
            "name must be 1-64 characters of a-z, 0-9, \".\", \"_\" or \"-\" starting with a letter or digit"
                .to_owned(),
        );
    }
    if let Some(version) = client.version.as_deref() {
        if version.is_empty()
            || version.len() > 64
            || !version.bytes().all(|byte| (0x21..=0x7e).contains(&byte))
        {
            return Some(
                "version must be 1-64 printable ASCII characters without spaces".to_owned(),
            );
        }
    }
    if let Some(kind) = client.kind.as_deref() {
        if kind.is_empty() || kind.chars().count() > 32 {
            return Some("kind must be a string of 1-32 characters".to_owned());
        }
    }
    None
}

fn normalized_client_identity(client: &CanonicalClientIdentity) -> CanonicalClientIdentity {
    CanonicalClientIdentity {
        name: client.name.clone(),
        version: client.version.clone(),
        kind: client
            .kind
            .clone()
            .filter(|kind| matches!(kind.as_str(), "desktop" | "webapp" | "tui" | "mobile")),
    }
}

fn valid_device_text(value: &str, limit: usize) -> bool {
    value.chars().count() <= limit
}

fn user_device_problem(device: &UserDeviceCapability) -> Option<String> {
    let (device_id, mode) = match device {
        UserDeviceCapability::Descriptor(descriptor) => {
            (&descriptor.device_id, descriptor.mode.as_str())
        }
        UserDeviceCapability::Off(off) => (&off.device_id, off.mode.as_str()),
    };
    if device_id.len() < 8
        || device_id.len() > 64
        || !device_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    {
        return Some(
            "device_id must be 8-64 characters of A-Z, a-z, 0-9, \"_\" or \"-\"".to_owned(),
        );
    }
    match device {
        UserDeviceCapability::Off(_) => {
            if mode != "off" {
                return Some("device mode must be off, ask, or always".to_owned());
            }
        }
        UserDeviceCapability::Descriptor(descriptor) => {
            if !matches!(mode, "ask" | "always") {
                return Some("device mode must be off, ask, or always".to_owned());
            }
            if !matches!(descriptor.os.as_str(), "windows" | "macos" | "linux") {
                return Some("device os must be windows, macos, or linux".to_owned());
            }
            if !valid_device_text(&descriptor.os_version, 512)
                || !valid_device_text(&descriptor.hostname, 512)
                || !valid_device_text(&descriptor.username, 512)
                || !valid_device_text(&descriptor.home, 512)
                || !valid_device_text(&descriptor.shell, 512)
                || !valid_device_text(&descriptor.cwd, 512)
                || !valid_device_text(&descriptor.temp_dir, 512)
            {
                return Some("device text fields must be at most 512 characters".to_owned());
            }
            if !valid_device_text(&descriptor.arch, 32) {
                return Some("device arch must be at most 32 characters".to_owned());
            }
            if !valid_device_text(&descriptor.app_version, 64) {
                return Some("device app_version must be at most 64 characters".to_owned());
            }
            if descriptor.off_profiles.len() > 512
                || descriptor
                    .off_profiles
                    .iter()
                    .any(|profile| !valid_device_text(profile, 128))
            {
                return Some(
                    "device off_profiles must contain at most 512 names of at most 128 characters"
                        .to_owned(),
                );
            }
            if !valid_device_text(&descriptor.connection_id, 128) {
                return Some("device connection_id must be at most 128 characters".to_owned());
            }
        }
    }
    None
}

/// Validate and apply one capability declaration to the connection. Validation runs before any
/// mutation, so a refused client or device leaves the connection's previous declaration intact.
fn apply_client_capabilities(
    connection: &mut ConnectionContext,
    params: ClientCapabilitiesParams,
) -> Result<ClientCapabilitiesResult, String> {
    if let Some(client) = params.client.as_ref() {
        if let Some(problem) = canonical_client_problem(client) {
            return Err(format!("client {problem}"));
        }
    }
    if let Some(device) = params.device.as_ref() {
        if let Some(problem) = user_device_problem(device) {
            return Err(problem);
        }
    }
    if let Some(client) = params.client.as_ref() {
        connection.client_identity = Some(normalized_client_identity(client));
    }
    if let Some(device) = params.device.clone() {
        connection.device = Some(device);
    }
    connection.client_capabilities = Some(params);
    Ok(client_capabilities_result())
}

fn percent_decode_query_component(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'+' => decoded.push(b' '),
            b'%' if index + 2 < bytes.len() => {
                let hi = hex_value(bytes[index + 1])?;
                let lo = hex_value(bytes[index + 2])?;
                decoded.push((hi << 4) | lo);
                index += 2;
            }
            byte => decoded.push(byte),
        }
        index += 1;
    }
    String::from_utf8(decoded).ok()
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

// ── In-memory authority and WebSocket runtime ───────────────────────────────────────────────

/// Explicit, gateway-owned OpenAI-compatible provider route. Only a loopback `http://`
/// endpoint with an explicit port is accepted; no credential or client-supplied route exists.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GatewayProviderConfig {
    pub base_url: String,
    pub model: String,
    pub provider_timeout: Duration,
    pub turn_timeout: Duration,
    pub api_key: Option<String>,
    /// Catalog provider slug (e.g. `openai-codex`, `anthropic`, `openrouter`). `None` keeps the
    /// historical loopback OpenAI-compatible `custom` route.
    pub provider: Option<String>,
    /// Selected profile for credential lookup/refresh (gateway-owned turns).
    pub profile: Option<ProfileHome>,
}

impl GatewayProviderConfig {
    pub fn new(base_url: impl Into<String>, model: impl Into<String>) -> Self {
        Self {
            base_url: base_url.into(),
            model: model.into(),
            provider_timeout: Duration::from_secs(5),
            turn_timeout: Duration::from_secs(60),
            api_key: None,
            provider: None,
            profile: None,
        }
    }

    pub fn with_api_key(mut self, api_key: Option<String>) -> Self {
        self.api_key = api_key;
        self
    }

    pub fn with_provider(mut self, provider: impl Into<String>) -> Self {
        self.provider = Some(provider.into());
        self
    }

    pub fn with_profile_home(mut self, profile: ProfileHome) -> Self {
        self.profile = Some(profile);
        self
    }

    pub fn with_timeouts(mut self, provider_timeout: Duration, turn_timeout: Duration) -> Self {
        self.provider_timeout = provider_timeout;
        self.turn_timeout = turn_timeout;
        self
    }

    pub fn route(&self) -> ProviderRoute {
        ProviderRoute {
            provider: self.provider.clone().unwrap_or_else(|| "custom".to_owned()),
            model: self.model.clone(),
            base_url: Some(self.base_url.clone()),
        }
    }

    /// Build the real provider implementation for this gateway route.
    pub fn build_provider(&self, timeout: Duration) -> Result<Box<dyn Provider>, AppError> {
        crate::provider::runtime::build_gateway_provider(
            self.profile.as_ref(),
            self.provider.as_deref().unwrap_or("custom"),
            &self.model,
            &self.base_url,
            self.api_key.clone(),
            self.provider_timeout,
            timeout,
        )
    }

    /// Reject a plaintext non-loopback endpoint, a credential-bearing URL, or an
    /// out-of-bounds deadline before any listener or provider connection exists.
    pub fn validate(&self) -> Result<(), GatewayError> {
        if self.model.trim().is_empty()
            || self.model.len() > MAX_GATEWAY_PROVIDER_MODEL_BYTES
            || self.model.chars().any(char::is_control)
        {
            return Err(GatewayError::Protocol(
                "gateway provider model is empty, too long, or contains control characters"
                    .to_owned(),
            ));
        }
        if self.provider_timeout.is_zero() || self.provider_timeout > Duration::from_secs(30) {
            return Err(GatewayError::Protocol(
                "gateway provider timeout must be between 1 ms and 30 s".to_owned(),
            ));
        }
        if self.turn_timeout.is_zero() || self.turn_timeout > Duration::from_secs(600) {
            return Err(GatewayError::Protocol(
                "gateway turn timeout must be between 1 ms and 600 s".to_owned(),
            ));
        }
        let route = self.route();
        if let Err(error) = default_provider_registry().validate_route(&route) {
            let named_custom = self.profile.as_ref().is_some_and(|home| {
                crate::custom_endpoints::provider_entry(
                    home,
                    self.provider.as_deref().unwrap_or(""),
                )
                .is_some()
            });
            if named_custom {
                crate::provider::runtime::validate_custom_endpoint_route(&route).map_err(|_| {
                    GatewayError::Protocol(format!("gateway provider route rejected: {error}"))
                })?;
            } else {
                crate::provider::runtime::validate_route(&route).map_err(|_| {
                    GatewayError::Protocol(format!("gateway provider route rejected: {error}"))
                })?;
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug)]
pub struct GatewayConfig {
    pub bind_addr: SocketAddr,
    pub instance_id: String,
    /// Logical profile identity used for authorization and protocol payloads.
    pub profile_id: String,
    /// Filesystem location retained separately from the logical profile identity.
    pub profile_home: PathBuf,
    pub control_socket_path: PathBuf,
    pub control_pointer_path: PathBuf,
    pub readiness_path: PathBuf,
    /// Gateway-owned provider turn route. `None` keeps every `session.submit` terminal
    /// `provider_unavailable`, including a session that negotiated a toolset.
    pub provider: Option<GatewayProviderConfig>,
}

#[derive(Debug)]
pub enum GatewayError {
    Io(std::io::Error),
    Ticket(TicketError),
    Protocol(String),
    Unsupported(String),
}

impl Display for GatewayError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(error) => write!(f, "gateway I/O: {error}"),
            Self::Ticket(error) => write!(f, "gateway ticket: {error}"),
            Self::Protocol(message) => write!(f, "gateway protocol: {message}"),
            Self::Unsupported(message) => write!(f, "gateway unsupported: {message}"),
        }
    }
}

impl std::error::Error for GatewayError {}

impl From<std::io::Error> for GatewayError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<TicketError> for GatewayError {
    fn from(error: TicketError) -> Self {
        Self::Ticket(error)
    }
}

#[derive(Debug)]
struct StoredEvent {
    event: CanonicalReplayEvent,
    size: usize,
}

#[derive(Debug)]
struct SessionRecord {
    id: String,
    creation_sequence: u64,
    source: String,
    cwd: Option<String>,
    workspace: Option<String>,
    title: String,
    /// The exact instant derived title this session holds, when the current title was written
    /// automatically. `None` means the title is explicit (user-set) or empty; automatic model
    /// upgrades only replace a title whose value still matches this marker.
    auto_title_derived: Option<String>,
    /// Model title upgrade waiting for the session's turn to settle, so the auxiliary call never
    /// races the turn's own provider request on single-slot/loopback routes.
    pending_title_upgrade: Option<AutoTitleUpgradeJob>,
    hidden: bool,
    archived: bool,
    owner_subject: String,
    /// Profile that owns this live session; one gateway process serves every profile in its home.
    profile_id: String,
    started_at: f64,
    last_active_at: f64,
    /// Provider API calls this session's turns have made (one per response read).
    api_calls: u64,
    model: Option<String>,
    provider: Option<String>,
    /// Session-scoped reasoning effort reported to Desktop (`""` = unset/profile default,
    /// `"none"` = thinking disabled). Without this key the renderer leaves its reasoning
    /// pill in the resumed-session loading state forever.
    reasoning_effort: String,
    reasoning_effort_wire: String,
    service_tier: String,
    fast: bool,
    replay_epoch: String,
    messages: Vec<TranscriptMessage>,
    /// Staged image paths for the next provider turn, in attach order.
    attached_images: Vec<String>,
    /// Staged audio/video paths for the next provider turn, in attach order.
    attached_media: Vec<String>,
    events: VecDeque<StoredEvent>,
    event_bytes: usize,
    submissions: HashMap<String, StoredSubmission>,
    revision: u64,
    next_sequence: u64,
    execution_generation: u64,
    /// The exact negotiated session capability. Empty for an ordinary session.
    toolsets: Vec<String>,
    /// Durable row id owned by this live gateway session (process-random, so two gateway
    /// processes never share a durable transcript for the same `session-N`).
    durable_session_id: String,
    active_turn: Option<ActiveTurn>,
    /// `session.steer` / `session.redirect` text accepted while a turn runs. The provider loop
    /// has no mid-turn injection seam, so the text is delivered as the immediate follow-up
    /// turn(s) when this turn ends rather than dropped; a redirect also claims the running
    /// admission terminal first.
    pending_corrections: Vec<TurnCorrection>,
    /// Local prompt-cache miss ledger from the latest provider turn (content-free).
    cache_miss: Option<Value>,
    /// The creator's self-declared client label. Attribution only: it grants nothing and no
    /// authorization path reads it.
    client: Option<CanonicalClientIdentity>,
}

#[derive(Clone, Debug)]
struct TitleGenerationSettings {
    enabled: bool,
    model_upgrade_enabled: bool,
    language: String,
}

fn truthy_title_setting(value: Option<&Value>, default: bool) -> bool {
    match value {
        Some(Value::Bool(flag)) => *flag,
        Some(Value::String(text)) => matches!(
            text.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        ),
        Some(Value::Number(number)) => number.as_f64().is_some_and(|value| value != 0.0),
        Some(Value::Null) | None => default,
        Some(_) => default,
    }
}

fn load_title_generation_settings(
    profile_home: &Path,
    profile_id: &str,
) -> TitleGenerationSettings {
    let home = ProfileHome {
        root: profile_home.to_path_buf(),
        home: profile_home.to_path_buf(),
        name: profile_id.to_owned(),
    };
    let config_value = config::load(&home, false)
        .ok()
        .and_then(|value| serde_json::to_value(value).ok())
        .unwrap_or_else(|| json!({}));
    let section = config_value
        .get("auxiliary")
        .and_then(|auxiliary| auxiliary.get("title_generation"));
    TitleGenerationSettings {
        enabled: truthy_title_setting(section.and_then(|section| section.get("enabled")), true),
        model_upgrade_enabled: truthy_title_setting(
            section.and_then(|section| section.get("model_upgrade_enabled")),
            true,
        ),
        language: section
            .and_then(|section| section.get("language"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned(),
    }
}

#[derive(Debug)]
struct AutoTitleUpgradeJob {
    provider: GatewayProviderConfig,
    session_id: String,
    durable_session_id: String,
    derived_title: String,
    user_message: String,
    language: String,
}

#[derive(Debug, Default)]
struct AutoTitleTurnUpdate {
    event_title: Option<String>,
    upgrade: Option<AutoTitleUpgradeJob>,
}

#[derive(Debug)]
struct ActiveTurn {
    admission_id: String,
    execution_generation: u64,
    started_at: f64,
    cancel: CancelToken,
    /// Clarify controls opened by this admission that have not reached a terminal state.
    /// `prompt.cancel` invalidates every entry under the gateway lock before returning.
    pending_controls: BTreeSet<String>,
}

#[derive(Clone, Debug)]
struct TurnCorrection {
    text: String,
    /// A redirect claims the running admission terminal first; a steer only queues.
    redirect: bool,
}

#[derive(Clone, Debug)]
struct GatewayTurnJob {
    state: Arc<Mutex<GatewayState>>,
    provider: GatewayProviderConfig,
    profile_id: String,
    subject: String,
    session_id: String,
    execution_generation: u64,
    admission_id: String,
    durable_session_id: String,
    text: String,
    title: String,
    cancel: CancelToken,
    profile_home: PathBuf,
    toolsets: Vec<String>,
    /// Desktop renders live provider text from `message.delta`; other routes keep the
    /// buffered provider contract unchanged.
    stream_deltas: bool,
}

struct GatewayTurnAdmission {
    request_id: String,
    frozen_params: Value,
    provider: GatewayProviderConfig,
    state: Arc<Mutex<GatewayState>>,
}

/// Tool-round commit fence owned by one gateway provider turn.
///
/// `prompt.cancel` and this fence take the same gateway-state lock. The fence checks the
/// admission's terminal claim and appends the round before releasing that lock, so a round
/// either commits before cancellation claims the admission or writes nothing. No separate
/// cooperative-token observation is part of this decision.
#[derive(Debug)]
struct GatewayToolRoundFence {
    state: Arc<Mutex<GatewayState>>,
    session_id: String,
    durable_session_id: String,
    execution_generation: u64,
    admission_id: String,
}

impl ToolRoundCommitFence for GatewayToolRoundFence {
    fn commit_tool_round(
        &self,
        store: &SessionStore,
        session_id: &str,
        batch: &[MessageInput],
        usage: &UsageRecord,
    ) -> Result<(), AppError> {
        if session_id != self.durable_session_id {
            return Err(AppError::InvalidInput(
                "gateway tool-round commit targeted a different durable session".to_owned(),
            ));
        }
        let mut state = self
            .state
            .lock()
            .map_err(|_| AppError::Gateway("gateway state unavailable".to_owned()))?;
        let active = state.sessions.get(&self.session_id).is_some_and(|session| {
            let exact_turn = session.active_turn.as_ref().is_some_and(|turn| {
                turn.admission_id == self.admission_id
                    && turn.execution_generation == self.execution_generation
            });
            let terminal = session.submissions.values().any(|submission| {
                submission.receipt.admission_id == self.admission_id
                    && submission.receipt.status == "terminal"
            });
            exact_turn && !terminal
        });
        if !active {
            return Err(tool_loop_cancelled());
        }
        // The same state lock still guards this append, so `prompt.cancel` cannot claim
        // the admission between the check above and the durable rows.
        store.append_messages_with_usage(&self.durable_session_id, batch, Some(usage))?;
        if let Some(session) = state.sessions.get_mut(&self.session_id) {
            // Each committed batch is one provider response (the round's tool-call reply).
            session.api_calls = session.api_calls.saturating_add(1);
            session.last_active_at = unix_timestamp();
        }
        state.emit_tool_round_events(&self.session_id, batch);
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq)]
enum GatewayTurnFinish {
    Completed {
        text: String,
        /// Final provider call's usage, when the worker reached a response. Tool-round usage is
        /// already in the ledger; this record is committed with the deferred assistant row.
        usage: Option<UsageRecord>,
        /// Local prompt-cache miss ledger payload after the turn, when observed.
        cache_miss: Option<Value>,
    },
    Failed {
        reason: String,
        message: String,
    },
    Cancelled {
        reason: String,
    },
}

#[derive(Clone, Debug)]
struct StoredSubmission {
    frozen_params: Value,
    receipt: AdmissionStatus,
    /// The admission's own input identifier (`input_id`, else `submission_id`, else request id).
    input_id: String,
    /// Final assistant text, saved only for a completed turn and returned by
    /// `prompt.receipt include_result`.
    result_text: Option<String>,
    /// Usage committed with that final assistant row.
    usage: Option<UsageRecord>,
}

/// One authenticated WebSocket connection that can receive a server-initiated request.
///
/// The record is state-owned so a producer can enqueue a frame without holding the socket. It is
/// removed by the connection's own drop guard; pending controls deliberately survive a viewer
/// disconnect so `session.resume` / `client.hello` can replay them, matching the oracle.
#[derive(Debug)]
struct ConnectionRecord {
    profile_id: String,
    subject: String,
    attached_sessions: HashSet<String>,
    answers_server_requests: bool,
    outbound: mpsc::Sender<Value>,
}

#[derive(Debug)]
struct GatewayState {
    config: GatewayConfig,
    sessions: BTreeMap<String, SessionRecord>,
    /// Closed sessions whose provider worker has not yet reported back. Kept only long enough for
    /// the worker to durably record the input it was admitted for and observe cancellation; no
    /// client-facing verb can see them. See `session_close`.
    draining_sessions: BTreeMap<String, SessionRecord>,
    create_requests: HashMap<(String, String, String), (Value, String)>,
    connections: BTreeMap<u64, ConnectionRecord>,
    next_connection: u64,
    next_session: u64,
    next_admission: u64,
    authority_epoch: u64,
    replay_epoch: String,
    /// Monotonic skill-tree revision, moved when the profile's `skills/` signature changes.
    skills_revision: u64,
    skills_signature: Option<String>,
    total_text_bytes: usize,
    total_event_bytes: usize,
    controls: ControlPlane,
    control_bindings: BTreeMap<String, SessionHandle>,
    turns: Arc<TurnExecutor>,
    compat: compat::CompatState,
}

#[derive(Debug)]
pub struct GatewayServer {
    config: GatewayConfig,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ControlTransport {
    /// The authenticated private control channel used by a real gateway process.
    PrivateUnix,
    /// A control-free mode for the loopback transport harness. It publishes no discovery records.
    Loopback,
}

#[derive(Clone)]
pub struct ControlProtocol {
    tickets: Arc<TicketStore>,
    config: GatewayConfig,
    readiness: Arc<Mutex<Value>>,
    expected_peer_uid: u32,
}

impl ControlProtocol {
    pub fn new(
        config: &GatewayConfig,
        tickets: Arc<TicketStore>,
        readiness: Value,
        expected_peer_uid: u32,
    ) -> Self {
        Self::with_shared_readiness(
            config.clone(),
            tickets,
            Arc::new(Mutex::new(readiness)),
            expected_peer_uid,
        )
    }

    fn with_shared_readiness(
        config: GatewayConfig,
        tickets: Arc<TicketStore>,
        readiness: Arc<Mutex<Value>>,
        expected_peer_uid: u32,
    ) -> Self {
        Self {
            tickets,
            config,
            readiness,
            expected_peer_uid,
        }
    }

    pub fn request(&self, raw: &[u8], peer_uid: Option<u32>) -> Value {
        if peer_uid != Some(self.expected_peer_uid) {
            return json!({
                "ok": false,
                "error": "authenticated private request required",
                "protocol": CONTROL_PROTOCOL_VERSION
            });
        }
        let readiness = self
            .readiness
            .lock()
            .map(|value| value.clone())
            .unwrap_or_else(|_| json!({"state": "failed"}));
        control_request(
            raw,
            &self.tickets,
            &self.config,
            &readiness,
            self.expected_peer_uid,
        )
    }

    pub async fn serve<S>(&self, stream: S, peer_uid: Option<u32>) -> Result<(), GatewayError>
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    {
        let mut stream = stream;
        let (line, terminated) = timeout(CONTROL_IO_TIMEOUT, read_control_line(&mut stream))
            .await
            .map_err(|_| {
                GatewayError::Protocol("control request deadline exceeded".to_owned())
            })??;
        let response = if peer_uid != Some(self.expected_peer_uid) {
            json!({
                "ok": false,
                "error": "authenticated private request required",
                "protocol": CONTROL_PROTOCOL_VERSION
            })
        } else if line.is_empty() || line.len() > CONTROL_MAX_REQUEST_BYTES || !terminated {
            json!({
                "ok": false,
                "error": "request_too_large",
                "protocol": CONTROL_PROTOCOL_VERSION
            })
        } else {
            self.request(&line, peer_uid)
        };
        let mut bytes = serde_json::to_vec(&response)
            .map_err(|error| GatewayError::Protocol(error.to_string()))?;
        if bytes.len() > CONTROL_MAX_RESPONSE_BYTES {
            bytes = br#"{"ok":false,"error":"response_too_large","protocol":1}"#.to_vec();
        }
        bytes.push(b'\n');
        timeout(CONTROL_IO_TIMEOUT, async {
            stream.write_all(&bytes).await?;
            stream.shutdown().await
        })
        .await
        .map_err(|_| GatewayError::Protocol("control response deadline exceeded".to_owned()))??;
        Ok(())
    }
}

/// Result of a producer-created control request. `delivered` is the number of attached
/// connections whose bounded queue accepted the request frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GatewayControlOpened {
    pub request_id: String,
    pub session_id: String,
    pub generation: u64,
    pub method: String,
    pub delivered: usize,
}

/// Fail-closed outcomes of the producer-created control seam. No variant carries prompt text,
/// an answer, or a secret value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GatewayControlError {
    /// No live session has that id.
    NotFound,
    /// The session exists but belongs to another authenticated subject.
    Denied,
    /// The control binding was closed or replaced.
    SessionClosed,
    /// No attached connection for this subject advertised `server_requests`.
    NoAttachedViewer,
    /// The control open/retention bound was reached.
    TooManyOpen,
    /// The prompt was malformed or out of bounds.
    InvalidPayload,
    /// Every attached viewer's bounded queue refused the frame.
    Unavailable,
}

impl Display for GatewayControlError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::NotFound => "control session not found",
            Self::Denied => "control session is owned by another subject",
            Self::SessionClosed => "control session binding is closed",
            Self::NoAttachedViewer => "no attached viewer answers server requests",
            Self::TooManyOpen => "control retention limit reached",
            Self::InvalidPayload => "control prompt is malformed",
            Self::Unavailable => "server request frame could not be delivered",
        })
    }
}

impl std::error::Error for GatewayControlError {}

impl From<ControlError> for GatewayControlError {
    fn from(error: ControlError) -> Self {
        match error {
            ControlError::SessionClosed => Self::SessionClosed,
            ControlError::TooManyOpen => Self::TooManyOpen,
            ControlError::InvalidPayload => Self::InvalidPayload,
            _ => Self::Unavailable,
        }
    }
}

impl From<TurnError> for GatewayControlError {
    fn from(error: TurnError) -> Self {
        match error {
            TurnError::Denied => Self::Denied,
            TurnError::SessionClosed => Self::SessionClosed,
            TurnError::TooManyOpen => Self::TooManyOpen,
            TurnError::InvalidPayload => Self::InvalidPayload,
            _ => Self::Unavailable,
        }
    }
}

/// A bounded, state-owned probe for creating a server-initiated approval, clarify, or secret
/// request on an attached authenticated session.
///
/// This is deliberately not a provider/tool hook: no production path calls it. It exists for the
/// gateway runtime seam (and loopback tests) to exercise the same in-memory `ControlPlane` rules
/// the client-initiated `control.request` RPC uses. The request is delivered only to attached
/// connections that advertised `client.capabilities {server_requests: true}`; unanswered requests
/// remain visible through `session.resume`, `session.events.since`, and `client.hello`.
#[derive(Clone)]
pub struct GatewayControlHandle {
    state: Arc<Mutex<GatewayState>>,
}

enum ServerControlRequest {
    Approval(ApprovalPrompt),
    Clarify(ClarifyPrompt),
    Secret(SecretPrompt),
}

impl GatewayControlHandle {
    /// Create one server-side approval request for `session_id`, owned by `subject`.
    pub fn open_approval(
        &self,
        subject: &str,
        session_id: &str,
        prompt: ApprovalPrompt,
        ttl_ms: Option<u64>,
    ) -> Result<GatewayControlOpened, GatewayControlError> {
        self.open(
            subject,
            session_id,
            ServerControlRequest::Approval(prompt),
            ttl_ms,
        )
    }

    /// Create one server-side clarify request for `session_id`, owned by `subject`.
    pub fn open_clarify(
        &self,
        subject: &str,
        session_id: &str,
        prompt: ClarifyPrompt,
        ttl_ms: Option<u64>,
    ) -> Result<GatewayControlOpened, GatewayControlError> {
        self.open(
            subject,
            session_id,
            ServerControlRequest::Clarify(prompt),
            ttl_ms,
        )
    }

    /// Create one server-side one-string secret request for `session_id`, owned by `subject`.
    pub fn open_secret(
        &self,
        subject: &str,
        session_id: &str,
        prompt: SecretPrompt,
        ttl_ms: Option<u64>,
    ) -> Result<GatewayControlOpened, GatewayControlError> {
        self.open(
            subject,
            session_id,
            ServerControlRequest::Secret(prompt),
            ttl_ms,
        )
    }

    fn open(
        &self,
        subject: &str,
        session_id: &str,
        request: ServerControlRequest,
        ttl_ms: Option<u64>,
    ) -> Result<GatewayControlOpened, GatewayControlError> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| GatewayControlError::Unavailable)?;
        state.open_server_control(subject, session_id, request, ttl_ms)
    }
}

/// Host-side, session-bound interactive tool-turn seam. It is produced by
/// [`GatewayRuntime::tool_turn_handle`] and handed to one agent/tool runtime; viewers cannot
/// call it and it adds no RPC method.
#[derive(Clone)]
pub struct GatewayToolTurnHandle {
    state: Arc<Mutex<GatewayState>>,
}

impl GatewayToolTurnHandle {
    /// Bind one interactive tool host to the session's current authenticated owner, control
    /// generation, and execution generation. The session must already exist and be owned by
    /// `subject`; a closed or rebound session invalidates older hosts.
    pub fn interactive_host(
        &self,
        subject: &str,
        session_id: &str,
    ) -> Result<InteractiveToolHost, GatewayControlError> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| GatewayControlError::Unavailable)?;
        state.interactive_host(subject, session_id, Arc::clone(&self.state))
    }
}

struct GatewayTurnOpener {
    state: Arc<Mutex<GatewayState>>,
    subject: String,
    session_id: String,
}

impl InteractiveControlOpener for GatewayTurnOpener {
    fn open_clarify(
        &self,
        binding: &TurnBinding,
        prompt: &ClarifyPrompt,
        timeout: std::time::Duration,
    ) -> Result<PendingTurn, TurnError> {
        if binding.subject() != self.subject || binding.session() != self.session_id {
            return Err(TurnError::Denied);
        }
        let mut state = self.state.lock().map_err(|_| TurnError::Unavailable)?;
        state.open_bound_clarify(binding, prompt, timeout)
    }

    fn withdraw_clarify(
        &self,
        binding: &TurnBinding,
        request_id: &str,
        reason: CancelReason,
    ) -> Result<(), TurnError> {
        if binding.subject() != self.subject || binding.session() != self.session_id {
            return Err(TurnError::Denied);
        }
        let mut state = self.state.lock().map_err(|_| TurnError::Unavailable)?;
        state.withdraw_bound_clarify(binding, request_id, reason)
    }

    fn open_secret(
        &self,
        binding: &TurnBinding,
        prompt: &SecretPrompt,
        timeout: std::time::Duration,
    ) -> Result<PendingTurn, TurnError> {
        if binding.subject() != self.subject || binding.session() != self.session_id {
            return Err(TurnError::Denied);
        }
        let mut state = self.state.lock().map_err(|_| TurnError::Unavailable)?;
        state.open_bound_secret(binding, prompt, timeout)
    }

    fn withdraw_secret(
        &self,
        binding: &TurnBinding,
        request_id: &str,
        reason: CancelReason,
    ) -> Result<(), TurnError> {
        if binding.subject() != self.subject || binding.session() != self.session_id {
            return Err(TurnError::Denied);
        }
        let mut state = self.state.lock().map_err(|_| TurnError::Unavailable)?;
        state.withdraw_bound_secret(binding, request_id, reason)
    }
}

pub struct GatewayRuntime {
    listener: TcpListener,
    state: Arc<Mutex<GatewayState>>,
    tickets: Arc<TicketStore>,
    config: GatewayConfig,
}

struct RuntimeCleanup {
    tickets: Arc<TicketStore>,
}

impl Drop for RuntimeCleanup {
    fn drop(&mut self) {
        self.tickets.revoke();
    }
}

#[derive(Clone, Debug)]
struct ConnectionContext {
    id: u64,
    grant: TicketGrant,
    attached_sessions: HashSet<String>,
    client_capabilities: Option<ClientCapabilitiesParams>,
    /// The self-declared client label, normalized to the kinds this owner knows.
    client_identity: Option<CanonicalClientIdentity>,
    /// The user device this connection declared, if any. This candidate never serves
    /// `device.*` requests, so the declaration is validated and kept for attribution only.
    device: Option<UserDeviceCapability>,
}

/// Removes the state-owned connection record on every exit path, including task cancellation.
struct ConnectionRegistration {
    state: Arc<Mutex<GatewayState>>,
    id: u64,
}

impl Drop for ConnectionRegistration {
    fn drop(&mut self) {
        if let Ok(mut state) = self.state.lock() {
            state.remove_connection(self.id);
        }
    }
}

#[derive(Debug)]
pub struct DispatchOutcome {
    pub response: Option<JsonRpcResponse>,
    pub events: Vec<GatewayEvent>,
}

impl GatewayServer {
    pub fn new(config: GatewayConfig) -> Self {
        Self { config }
    }

    pub async fn bind(self) -> Result<GatewayRuntime, GatewayError> {
        if !self.config.bind_addr.ip().is_loopback() {
            return Err(GatewayError::Protocol(
                "non-loopback TCP binds are rejected in this candidate".to_owned(),
            ));
        }
        if let Some(provider) = &self.config.provider {
            provider.validate()?;
        }
        let listener = TcpListener::bind(self.config.bind_addr).await?;
        let tickets = Arc::new(TicketStore::new(
            self.config.instance_id.clone(),
            self.config.profile_id.clone(),
        ));
        let state = Arc::new(Mutex::new(GatewayState {
            config: self.config.clone(),
            sessions: BTreeMap::new(),
            draining_sessions: BTreeMap::new(),
            create_requests: HashMap::new(),
            connections: BTreeMap::new(),
            next_connection: 1,
            next_session: 1,
            next_admission: 1,
            authority_epoch: random_nonzero_u64(),
            replay_epoch: random_epoch(),
            skills_revision: 1,
            skills_signature: None,
            total_text_bytes: 0,
            total_event_bytes: 0,
            controls: ControlPlane::new(),
            control_bindings: BTreeMap::new(),
            turns: Arc::new(TurnExecutor::new()),
            compat: compat::CompatState::default(),
        }));
        Ok(GatewayRuntime {
            listener,
            state,
            tickets,
            config: self.config,
        })
    }
}

impl GatewayRuntime {
    pub fn local_addr(&self) -> Result<SocketAddr, GatewayError> {
        self.listener.local_addr().map_err(GatewayError::Io)
    }

    pub fn issue_ticket(&self) -> Result<String, GatewayError> {
        self.tickets
            .mint(TicketPurpose::Interactive)
            .map_err(Into::into)
    }

    /// Shared ticket store for embedding hosts that need to mint fresh tickets after `run()`
    /// consumes the runtime (e.g. the Hermex desktop shell serving `getGatewayWsUrl`).
    pub fn ticket_store(&self) -> Arc<TicketStore> {
        Arc::clone(&self.tickets)
    }

    /// Cloneable producer seam for server-initiated controls. It shares the runtime's bounded
    /// in-memory state, performs no I/O or persistence itself, and stays valid after `run*`
    /// consumes the listener future.
    pub fn control_handle(&self) -> GatewayControlHandle {
        GatewayControlHandle {
            state: Arc::clone(&self.state),
        }
    }

    /// Cloneable host-side seam for bounded interactive tool turns. A turn host is bound to one
    /// authenticated session and execution generation; it is not exposed to viewers and adds no
    /// JSON-RPC method. An embedding host can attach it directly, and the explicit authenticated
    /// loopback provider runner installs one on each `prompt.submit` session that negotiated the
    /// `clarify` capability. This handle itself starts no provider turn.
    pub fn tool_turn_handle(&self) -> GatewayToolTurnHandle {
        GatewayToolTurnHandle {
            state: Arc::clone(&self.state),
        }
    }

    pub async fn run(self) -> Result<(), GatewayError> {
        self.run_until_result(
            async {
                #[cfg(unix)]
                {
                    use tokio::signal::unix::{signal, SignalKind};
                    let mut terminate =
                        signal(SignalKind::terminate()).map_err(GatewayError::Io)?;
                    tokio::select! {
                        result = tokio::signal::ctrl_c() => result.map_err(GatewayError::Io),
                        _ = terminate.recv() => Ok(()),
                    }
                }
                #[cfg(not(unix))]
                {
                    tokio::signal::ctrl_c().await.map_err(GatewayError::Io)
                }
            },
            ControlTransport::PrivateUnix,
        )
        .await
    }

    pub async fn run_until<F>(self, shutdown: F) -> Result<(), GatewayError>
    where
        F: Future<Output = ()> + Send + 'static,
    {
        self.run_until_result(
            async move {
                shutdown.await;
                Ok(())
            },
            ControlTransport::PrivateUnix,
        )
        .await
    }

    /// Run the real loopback WebSocket transport without publishing a platform-specific
    /// discovery channel. This is the transport harness used where AF_UNIX or named pipes are
    /// unavailable; it never claims readiness through a control record.
    pub async fn run_until_loopback<F>(self, shutdown: F) -> Result<(), GatewayError>
    where
        F: Future<Output = ()> + Send + 'static,
    {
        self.run_until_result(
            async move {
                shutdown.await;
                Ok(())
            },
            ControlTransport::Loopback,
        )
        .await
    }

    async fn run_until_result<F>(
        self,
        shutdown: F,
        transport: ControlTransport,
    ) -> Result<(), GatewayError>
    where
        F: Future<Output = Result<(), GatewayError>> + Send + 'static,
    {
        let _cleanup = RuntimeCleanup {
            tickets: Arc::clone(&self.tickets),
        };
        let GatewayRuntime {
            listener,
            state,
            tickets,
            config,
        } = self;
        let local_addr = listener.local_addr()?;
        let (authority_epoch, replay_epoch) = {
            let state = state
                .lock()
                .map_err(|_| GatewayError::Protocol("gateway state unavailable".to_owned()))?;
            (state.authority_epoch, state.replay_epoch.clone())
        };
        let mut control = match transport {
            ControlTransport::PrivateUnix => {
                start_control(
                    &config,
                    Arc::clone(&tickets),
                    local_addr,
                    authority_epoch,
                    replay_epoch,
                )
                .await?
            }
            ControlTransport::Loopback => ControlRuntime::disabled(),
        };
        let shutdown = Box::pin(shutdown);
        tokio::pin!(shutdown);
        let mut control_failure = control.failure();
        let mut children = JoinSet::new();
        let pending_connections = Arc::new(Semaphore::new(MAX_PENDING_CONNECTIONS));
        let result = loop {
            tokio::select! {
                accepted = listener.accept() => {
                    match accepted {
                        Ok((stream, _)) => {
                            let Ok(permit) = Arc::clone(&pending_connections).try_acquire_owned() else {
                                // Dropping the accepted stream is the bounded refusal path; no
                                // task or handshake is created when the admission ceiling is full.
                                continue;
                            };
                            let state = Arc::clone(&state);
                            let tickets = Arc::clone(&tickets);
                            let config = config.clone();
                            children.spawn(async move {
                                let _permit = permit;
                                if let Err(error) = serve_connection(stream, state, tickets, config).await {
                                    let _ = error;
                                }
                            });
                        }
                        Err(error) => break Err(GatewayError::Io(error)),
                    }
                }
                result = &mut shutdown => break result,
                changed = async {
                    match control_failure.as_mut() {
                        Some(receiver) => receiver.changed().await,
                        None => std::future::pending().await,
                    }
                } => {
                    if changed.is_ok() {
                        if let Some(error) = control_failure.as_ref().and_then(|receiver| receiver.borrow().clone()) {
                            break Err(GatewayError::Protocol(format!("control listener failed: {error}")));
                        }
                    } else {
                        break Err(GatewayError::Protocol("control listener status unavailable".to_owned()));
                    }
                }
                Some(_) = children.join_next() => {}
            }
        };
        let state_name = if result.is_ok() { "draining" } else { "failed" };
        let _ = control.publish_state(state_name);
        tickets.revoke();
        children.abort_all();
        while children.join_next().await.is_some() {}
        if let Ok(mut state) = state.lock() {
            state.cancel_all_active_turns();
            state.turns.shutdown();
        }
        let control_result = control.stop().await;
        match (result, control_result) {
            (Err(error), _) => Err(error),
            (Ok(()), Err(error)) => Err(error),
            (Ok(()), Ok(())) => Ok(()),
        }
    }
}

fn random_nonzero_u64() -> u64 {
    // JavaScript clients (the desktop renderer) treat `authority_epoch` as a safe integer; a
    // random u64 above 2^53 loses precision across JSON and is rejected as an unknown stamp,
    // which makes the renderer drop `message.start`/`message.complete` frames.
    const JS_SAFE_MAX: u64 = (1_u64 << 53) - 1;
    loop {
        let value = OsRng.next_u64() & JS_SAFE_MAX;
        if value != 0 {
            return value;
        }
    }
}

fn random_epoch() -> String {
    let mut bytes = [0_u8; 24];
    OsRng.fill_bytes(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

#[cfg(windows)]
const WINDOWS_CONTROL_PEER_ID: u32 = 0;

fn onboarding_marker_path(home: &Path) -> std::path::PathBuf {
    home.join(".onboarding.json")
}

fn read_onboarding_marker(home: &Path) -> Value {
    std::fs::read_to_string(onboarding_marker_path(home))
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_else(|| json!({}))
}

fn onboarding_state_snapshot(home: &Path, configured: bool) -> Value {
    if configured {
        return json!({
            "run": false,
            "eligible": false,
            "started": true,
            "session_id": null,
            "run_id": "hermex-onboarding",
            "step": "preferences",
        });
    }
    let marker = read_onboarding_marker(home);
    let done = marker.get("done").and_then(Value::as_bool).unwrap_or(false);
    let started = marker
        .get("started")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let step = marker
        .get("step")
        .and_then(Value::as_str)
        .unwrap_or("preferences")
        .to_owned();
    if done {
        json!({
            "run": false,
            "eligible": false,
            "started": true,
            "session_id": null,
            "run_id": "hermex-onboarding",
            "step": step,
        })
    } else {
        json!({
            "run": true,
            "eligible": true,
            "started": started,
            "session_id": null,
            "run_id": "hermex-onboarding",
            "step": step,
        })
    }
}

/// Loose provider-configured probe used by `setup.status` / `setup.runtime_check`.
/// Returns true when the profile's config.yaml declares a non-empty model.provider.
fn profile_has_provider_config(profile_home: &Path) -> bool {
    let Ok(text) = std::fs::read_to_string(profile_home.join("config.yaml")) else {
        return false;
    };
    let mut in_model = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed == "model:" {
            in_model = true;
            continue;
        }
        if in_model {
            if !line.starts_with(' ') && !line.starts_with('\t') && !trimmed.is_empty() {
                in_model = false;
                continue;
            }
            if let Some(value) = trimmed.strip_prefix("provider:") {
                if !value.trim().trim_matches('"').trim_matches('\'').is_empty() {
                    return true;
                }
            }
        }
    }
    false
}

/// Deterministic profile-scoped Windows named-pipe path derived from the configured control
/// socket path. Pure string logic so callers can compute the endpoint without touching the
/// filesystem; distinct control paths map to distinct pipe names.
pub fn windows_control_pipe_name(control_socket_path: &Path) -> String {
    let mut hasher = Sha256::new();
    hasher.update(control_socket_path.as_os_str().to_string_lossy().as_bytes());
    let digest = hasher.finalize();
    format!(r"\\.\pipe\hermes-{}", URL_SAFE_NO_PAD.encode(&digest[..16]))
}

#[cfg(unix)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileIdentity {
    device: u64,
    inode: u64,
}

#[cfg(windows)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileIdentity;

#[cfg(windows)]
struct WindowsControlRuntime {
    task: Option<tokio::task::JoinHandle<()>>,
    stop: Option<oneshot::Sender<()>>,
    failure: watch::Receiver<Option<String>>,
    readiness: Arc<Mutex<Value>>,
    pointer_path: PathBuf,
    readiness_path: PathBuf,
    pointer_identity: FileIdentity,
    readiness_identity: FileIdentity,
}

#[cfg(unix)]
struct UnixControlRuntime {
    task: Option<tokio::task::JoinHandle<()>>,
    stop: Option<oneshot::Sender<()>>,
    failure: watch::Receiver<Option<String>>,
    readiness: Arc<Mutex<Value>>,
    socket_path: PathBuf,
    pointer_path: PathBuf,
    readiness_path: PathBuf,
    socket_identity: FileIdentity,
    pointer_identity: FileIdentity,
    readiness_identity: FileIdentity,
}

enum ControlEndpoint {
    #[cfg(unix)]
    Unix(UnixControlRuntime),
    #[cfg(windows)]
    Windows(WindowsControlRuntime),
    Disabled,
}

struct ControlRuntime {
    endpoint: ControlEndpoint,
}

impl ControlRuntime {
    fn disabled() -> Self {
        Self {
            endpoint: ControlEndpoint::Disabled,
        }
    }

    async fn stop(mut self) -> Result<(), GatewayError> {
        let endpoint = std::mem::replace(&mut self.endpoint, ControlEndpoint::Disabled);
        match endpoint {
            #[cfg(unix)]
            ControlEndpoint::Unix(mut runtime) => {
                if let Some(stop) = runtime.stop.take() {
                    let _ = stop.send(());
                }
                let join = runtime
                    .task
                    .take()
                    .expect("control task missing during stop")
                    .await;
                remove_owned_socket(&runtime.socket_path, runtime.socket_identity);
                remove_owned_file(&runtime.pointer_path, runtime.pointer_identity);
                remove_owned_file(&runtime.readiness_path, runtime.readiness_identity);
                join.map_err(|error| {
                    GatewayError::Protocol(format!("control task join failed: {error}"))
                })
            }
            #[cfg(windows)]
            ControlEndpoint::Windows(mut runtime) => {
                if let Some(stop) = runtime.stop.take() {
                    let _ = stop.send(());
                }
                let join = runtime
                    .task
                    .take()
                    .expect("control task missing during stop")
                    .await;
                remove_owned_file(&runtime.pointer_path, runtime.pointer_identity);
                remove_owned_file(&runtime.readiness_path, runtime.readiness_identity);
                join.map_err(|error| {
                    GatewayError::Protocol(format!("control task join failed: {error}"))
                })
            }
            ControlEndpoint::Disabled => Ok(()),
        }
    }

    fn failure(&self) -> Option<watch::Receiver<Option<String>>> {
        match &self.endpoint {
            #[cfg(unix)]
            ControlEndpoint::Unix(runtime) => Some(runtime.failure.clone()),
            #[cfg(windows)]
            ControlEndpoint::Windows(runtime) => Some(runtime.failure.clone()),
            ControlEndpoint::Disabled => None,
        }
    }

    fn publish_state(&mut self, state: &str) -> Result<(), GatewayError> {
        match &mut self.endpoint {
            #[cfg(unix)]
            ControlEndpoint::Unix(runtime) => {
                let mut readiness = runtime
                    .readiness
                    .lock()
                    .map_err(|_| {
                        GatewayError::Protocol("control readiness unavailable".to_owned())
                    })?
                    .clone();
                readiness["state"] = Value::String(state.to_owned());
                let bytes = serde_json::to_vec(&readiness)
                    .map_err(|error| GatewayError::Protocol(error.to_string()))?;
                let identity = atomic_write_private(&runtime.readiness_path, &bytes)?;
                remove_owned_file(&runtime.readiness_path, runtime.readiness_identity);
                runtime.readiness_identity = identity;
                *runtime.readiness.lock().map_err(|_| {
                    GatewayError::Protocol("control readiness unavailable".to_owned())
                })? = readiness;
                Ok(())
            }
            #[cfg(windows)]
            ControlEndpoint::Windows(runtime) => {
                let mut readiness = runtime
                    .readiness
                    .lock()
                    .map_err(|_| {
                        GatewayError::Protocol("control readiness unavailable".to_owned())
                    })?
                    .clone();
                readiness["state"] = Value::String(state.to_owned());
                let bytes = serde_json::to_vec(&readiness)
                    .map_err(|error| GatewayError::Protocol(error.to_string()))?;
                let identity = atomic_write_private(&runtime.readiness_path, &bytes)?;
                remove_owned_file(&runtime.readiness_path, runtime.readiness_identity);
                runtime.readiness_identity = identity;
                *runtime.readiness.lock().map_err(|_| {
                    GatewayError::Protocol("control readiness unavailable".to_owned())
                })? = readiness;
                Ok(())
            }
            ControlEndpoint::Disabled => Ok(()),
        }
    }
}

impl Drop for ControlRuntime {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let ControlEndpoint::Unix(runtime) = &mut self.endpoint {
            if let Some(stop) = runtime.stop.take() {
                let _ = stop.send(());
            }
            if let Some(task) = runtime.task.take() {
                task.abort();
            }
            // Drop is synchronous by design: it must remain effective if the serving future is
            // aborted and there is no async shutdown path available to await.
            remove_owned_socket(&runtime.socket_path, runtime.socket_identity);
            remove_owned_file(&runtime.pointer_path, runtime.pointer_identity);
            remove_owned_file(&runtime.readiness_path, runtime.readiness_identity);
        }
        #[cfg(windows)]
        if let ControlEndpoint::Windows(runtime) = &mut self.endpoint {
            if let Some(stop) = runtime.stop.take() {
                let _ = stop.send(());
            }
            if let Some(task) = runtime.task.take() {
                task.abort();
            }
            remove_owned_file(&runtime.pointer_path, runtime.pointer_identity);
            remove_owned_file(&runtime.readiness_path, runtime.readiness_identity);
        }
    }
}

#[cfg(unix)]
async fn start_control(
    config: &GatewayConfig,
    tickets: Arc<TicketStore>,
    local_addr: SocketAddr,
    authority_epoch: u64,
    replay_epoch: String,
) -> Result<ControlRuntime, GatewayError> {
    use std::fs;
    use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
    use std::os::unix::net::UnixStream as StdUnixStream;
    use tokio::net::UnixListener;

    if config.control_socket_path == config.control_pointer_path
        || config.control_socket_path == config.readiness_path
        || config.control_pointer_path == config.readiness_path
    {
        return Err(GatewayError::Protocol(
            "control socket, pointer, and readiness paths must be distinct".to_owned(),
        ));
    }

    fn private_root(root: &Path, uid: u32) -> Result<(), GatewayError> {
        if !root.is_absolute() {
            return Err(GatewayError::Protocol(format!(
                "profile home must be absolute: {}",
                root.display()
            )));
        }
        if root == Path::new("/") {
            return Err(GatewayError::Protocol(
                "trusted control root cannot be the filesystem root".to_owned(),
            ));
        }
        let mut current = PathBuf::new();
        let components = root.components().collect::<Vec<_>>();
        for (index, component) in components.iter().enumerate() {
            current.push(component);
            if current == Path::new("/") {
                continue;
            }
            let metadata = fs::symlink_metadata(&current).map_err(|error| {
                GatewayError::Protocol(format!(
                    "trusted control root is unavailable: {} ({error})",
                    current.display()
                ))
            })?;
            if !metadata.file_type().is_dir()
                || (index + 1 == components.len()
                    && (metadata.uid() != uid || metadata.mode() & 0o077 != 0))
            {
                return Err(GatewayError::Protocol(format!(
                    "trusted control root is not a private owned directory: {}",
                    current.display()
                )));
            }
        }
        Ok(())
    }

    fn private_parent(path: &Path, trusted_root: &Path, uid: u32) -> Result<(), GatewayError> {
        if !path.is_absolute() {
            return Err(GatewayError::Protocol(format!(
                "control path must be absolute: {}",
                path.display()
            )));
        }
        let parent = path.parent().ok_or_else(|| {
            GatewayError::Protocol(format!("control path has no parent: {}", path.display()))
        })?;
        if !parent.starts_with(trusted_root) {
            return Err(GatewayError::Protocol(format!(
                "control path must stay under trusted profile home: {}",
                path.display()
            )));
        }
        let mut current = trusted_root.to_path_buf();
        for component in parent
            .strip_prefix(trusted_root)
            .map_err(|_| GatewayError::Protocol("control path escaped trusted root".to_owned()))?
            .components()
        {
            current.push(component);
            match fs::symlink_metadata(&current) {
                Ok(metadata) => {
                    if !metadata.file_type().is_dir()
                        || metadata.uid() != uid
                        || metadata.mode() & 0o077 != 0
                    {
                        return Err(GatewayError::Protocol(format!(
                            "control path parent is not a private owned directory: {}",
                            current.display()
                        )));
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    fs::create_dir(&current)?;
                    fs::set_permissions(&current, fs::Permissions::from_mode(0o700))?;
                    let metadata = fs::symlink_metadata(&current)?;
                    if !metadata.file_type().is_dir()
                        || metadata.uid() != uid
                        || metadata.mode() & 0o077 != 0
                    {
                        return Err(GatewayError::Protocol(format!(
                            "control path parent changed during creation: {}",
                            current.display()
                        )));
                    }
                }
                Err(error) => return Err(error.into()),
            }
        }
        Ok(())
    }

    // Keep the process-uid lookup safe. Linux exposes the effective owner through /proc; the
    // directory-owner fallback preserves the same private-parent check on other Unix targets.
    fn current_uid() -> Result<u32, GatewayError> {
        #[cfg(target_os = "linux")]
        {
            let status = std::fs::read_to_string("/proc/self/status")?;
            let uid = status
                .lines()
                .find(|line| line.starts_with("Uid:"))
                .and_then(|line| line.split_whitespace().nth(2))
                .and_then(|value| value.parse().ok())
                .ok_or_else(|| GatewayError::Protocol("effective UID unavailable".to_owned()))?;
            Ok(uid)
        }
        #[cfg(not(target_os = "linux"))]
        {
            Err(GatewayError::Unsupported(
                "effective UID lookup is unavailable on this Unix target".to_owned(),
            ))
        }
    }

    fn identity(path: &Path) -> Result<FileIdentity, GatewayError> {
        let metadata = fs::symlink_metadata(path)?;
        Ok(FileIdentity {
            device: metadata.dev(),
            inode: metadata.ino(),
        })
    }

    let trusted_root = &config.profile_home;
    let uid = current_uid()?;
    private_root(trusted_root, uid)?;
    private_parent(&config.control_socket_path, trusted_root, uid)?;
    private_parent(&config.control_pointer_path, trusted_root, uid)?;
    private_parent(&config.readiness_path, trusted_root, uid)?;
    match fs::symlink_metadata(&config.control_socket_path) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            return Err(GatewayError::Protocol(
                "control socket cannot be a symlink".to_owned(),
            ))
        }
        Ok(metadata) => {
            if metadata.uid() != current_uid()? || !metadata.file_type().is_socket() {
                return Err(GatewayError::Protocol(
                    "existing control path is not an owned socket".to_owned(),
                ));
            }
            match StdUnixStream::connect(&config.control_socket_path) {
                Ok(_) => {
                    return Err(GatewayError::Protocol(
                        "control socket is already owned by a live runtime".to_owned(),
                    ));
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound
                    ) => {}
                Err(_) => {
                    return Err(GatewayError::Protocol(
                        "existing control socket could not be safely probed".to_owned(),
                    ));
                }
            }
            fs::remove_file(&config.control_socket_path)?;
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let listener = UnixListener::bind(&config.control_socket_path)?;
    fs::set_permissions(
        &config.control_socket_path,
        fs::Permissions::from_mode(0o600),
    )?;
    let socket_identity = identity(&config.control_socket_path)?;

    let readiness = json!({
        "protocol": CONTROL_PROTOCOL_VERSION,
        "runtime_protocol": CONTROL_PROTOCOL_VERSION,
        "state": "ready",
        "instance_id": config.instance_id,
        "profile_id": config.profile_id,
        "authority_epoch": authority_epoch,
        "replay_epoch": replay_epoch,
        "bind": local_addr.to_string(),
        "api_origin": format!("http://{}", local_addr),
        "served_profiles": [{"profile_id": config.profile_id, "home": config.profile_home}],
        "capabilities": ["event-replay-v1", "session-authority-v1", "session-client-v1"],
        "control_socket": config.control_socket_path,
        "supervisor": "none"
    });
    let readiness_bytes = serde_json::to_vec(&readiness)
        .map_err(|error| GatewayError::Protocol(error.to_string()))?;
    let pointer_identity = match atomic_write_private(
        &config.control_pointer_path,
        format!("{}\n", config.control_socket_path.display()).as_bytes(),
    ) {
        Ok(identity) => identity,
        Err(error) => {
            remove_owned_socket(&config.control_socket_path, socket_identity);
            return Err(error);
        }
    };
    let readiness_identity = match atomic_write_private(&config.readiness_path, &readiness_bytes) {
        Ok(identity) => identity,
        Err(error) => {
            remove_owned_socket(&config.control_socket_path, socket_identity);
            remove_owned_file(&config.control_pointer_path, pointer_identity);
            return Err(error);
        }
    };

    let peer_uid = fs::symlink_metadata(
        config
            .control_socket_path
            .parent()
            .ok_or_else(|| GatewayError::Protocol("control path has no parent".to_owned()))?,
    )?
    .uid();
    let readiness = Arc::new(Mutex::new(readiness));
    let protocol = ControlProtocol::with_shared_readiness(
        config.clone(),
        tickets,
        Arc::clone(&readiness),
        peer_uid,
    );
    let (stop_tx, stop_rx) = oneshot::channel();
    let (failure_tx, failure_rx) = watch::channel(None);
    let task = tokio::spawn(control_loop(listener, protocol, stop_rx, failure_tx));
    Ok(ControlRuntime {
        endpoint: ControlEndpoint::Unix(UnixControlRuntime {
            task: Some(task),
            stop: Some(stop_tx),
            failure: failure_rx,
            readiness,
            socket_path: config.control_socket_path.clone(),
            pointer_path: config.control_pointer_path.clone(),
            readiness_path: config.readiness_path.clone(),
            socket_identity,
            pointer_identity,
            readiness_identity,
        }),
    })
}

#[cfg(windows)]
async fn start_control(
    config: &GatewayConfig,
    tickets: Arc<TicketStore>,
    local_addr: SocketAddr,
    authority_epoch: u64,
    replay_epoch: String,
) -> Result<ControlRuntime, GatewayError> {
    use std::fs;
    use tokio::net::windows::named_pipe::{ClientOptions, ServerOptions};

    if config.control_socket_path == config.control_pointer_path
        || config.control_socket_path == config.readiness_path
        || config.control_pointer_path == config.readiness_path
    {
        return Err(GatewayError::Protocol(
            "control socket, pointer, and readiness paths must be distinct".to_owned(),
        ));
    }

    fn private_root(root: &Path) -> Result<(), GatewayError> {
        if !root.is_absolute() {
            return Err(GatewayError::Protocol(format!(
                "profile home must be absolute: {}",
                root.display()
            )));
        }
        if root.parent().is_none() {
            return Err(GatewayError::Protocol(
                "trusted control root cannot be the filesystem root".to_owned(),
            ));
        }
        let metadata = fs::symlink_metadata(root).map_err(|error| {
            GatewayError::Protocol(format!(
                "trusted control root is unavailable: {} ({error})",
                root.display()
            ))
        })?;
        if !metadata.file_type().is_dir() {
            return Err(GatewayError::Protocol(format!(
                "trusted control root is not a directory: {}",
                root.display()
            )));
        }
        Ok(())
    }

    fn private_parent(path: &Path, trusted_root: &Path) -> Result<(), GatewayError> {
        if !path.is_absolute() {
            return Err(GatewayError::Protocol(format!(
                "control path must be absolute: {}",
                path.display()
            )));
        }
        let parent = path.parent().ok_or_else(|| {
            GatewayError::Protocol(format!("control path has no parent: {}", path.display()))
        })?;
        if !parent.starts_with(trusted_root) {
            return Err(GatewayError::Protocol(format!(
                "control path must stay under trusted profile home: {}",
                path.display()
            )));
        }
        let mut current = trusted_root.to_path_buf();
        for component in parent
            .strip_prefix(trusted_root)
            .map_err(|_| GatewayError::Protocol("control path escaped trusted root".to_owned()))?
            .components()
        {
            current.push(component);
            match fs::symlink_metadata(&current) {
                Ok(metadata) => {
                    if !metadata.file_type().is_dir() {
                        return Err(GatewayError::Protocol(format!(
                            "control path parent is not a directory: {}",
                            current.display()
                        )));
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    fs::create_dir(&current)?;
                    let metadata = fs::symlink_metadata(&current)?;
                    if !metadata.file_type().is_dir() {
                        return Err(GatewayError::Protocol(format!(
                            "control path parent changed during creation: {}",
                            current.display()
                        )));
                    }
                }
                Err(error) => return Err(error.into()),
            }
        }
        Ok(())
    }

    let trusted_root = &config.profile_home;
    private_root(trusted_root)?;
    private_parent(&config.control_socket_path, trusted_root)?;
    private_parent(&config.control_pointer_path, trusted_root)?;
    private_parent(&config.readiness_path, trusted_root)?;

    let pipe_name = windows_control_pipe_name(&config.control_socket_path);
    match ClientOptions::new().open(&pipe_name) {
        Ok(_) => {
            return Err(GatewayError::Protocol(
                "control named pipe is already owned by a live runtime".to_owned(),
            ))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => {
            return Err(GatewayError::Protocol(
                "existing control named pipe could not be safely probed".to_owned(),
            ))
        }
    }
    let listener = ServerOptions::new()
        .first_pipe_instance(true)
        .create(&pipe_name)?;

    let readiness = json!({
        "protocol": CONTROL_PROTOCOL_VERSION,
        "runtime_protocol": CONTROL_PROTOCOL_VERSION,
        "state": "ready",
        "instance_id": config.instance_id,
        "profile_id": config.profile_id,
        "authority_epoch": authority_epoch,
        "replay_epoch": replay_epoch,
        "bind": local_addr.to_string(),
        "api_origin": format!("http://{}", local_addr),
        "served_profiles": [{"profile_id": config.profile_id, "home": config.profile_home}],
        "capabilities": ["event-replay-v1", "session-authority-v1", "session-client-v1"],
        "control_socket": pipe_name.clone(),
        "supervisor": "none"
    });
    let readiness_bytes = serde_json::to_vec(&readiness)
        .map_err(|error| GatewayError::Protocol(error.to_string()))?;
    let pointer_identity = match atomic_write_private(
        &config.control_pointer_path,
        format!("{pipe_name}\n").as_bytes(),
    ) {
        Ok(identity) => identity,
        Err(error) => return Err(error),
    };
    let readiness_identity = match atomic_write_private(&config.readiness_path, &readiness_bytes) {
        Ok(identity) => identity,
        Err(error) => {
            remove_owned_file(&config.control_pointer_path, pointer_identity);
            return Err(error);
        }
    };

    let readiness = Arc::new(Mutex::new(readiness));
    let protocol = ControlProtocol::with_shared_readiness(
        config.clone(),
        tickets,
        Arc::clone(&readiness),
        WINDOWS_CONTROL_PEER_ID,
    );
    let (stop_tx, stop_rx) = oneshot::channel();
    let (failure_tx, failure_rx) = watch::channel(None);
    let task = tokio::spawn(control_loop_windows(
        listener, pipe_name, protocol, stop_rx, failure_tx,
    ));
    Ok(ControlRuntime {
        endpoint: ControlEndpoint::Windows(WindowsControlRuntime {
            task: Some(task),
            stop: Some(stop_tx),
            failure: failure_rx,
            readiness,
            pointer_path: config.control_pointer_path.clone(),
            readiness_path: config.readiness_path.clone(),
            pointer_identity,
            readiness_identity,
        }),
    })
}

#[cfg(not(any(unix, windows)))]
async fn start_control(
    _config: &GatewayConfig,
    _tickets: Arc<TicketStore>,
    _local_addr: SocketAddr,
    _authority_epoch: u64,
    _replay_epoch: String,
) -> Result<ControlRuntime, GatewayError> {
    Err(GatewayError::Unsupported(
        "private control transport is unavailable on this target".to_owned(),
    ))
}

#[cfg(unix)]
fn effective_uid_for_publication() -> Result<u32, GatewayError> {
    #[cfg(target_os = "linux")]
    {
        let status = std::fs::read_to_string("/proc/self/status")?;
        status
            .lines()
            .find(|line| line.starts_with("Uid:"))
            .and_then(|line| line.split_whitespace().nth(2))
            .and_then(|value| value.parse().ok())
            .ok_or_else(|| GatewayError::Protocol("effective UID unavailable".to_owned()))
    }
    #[cfg(not(target_os = "linux"))]
    {
        Err(GatewayError::Unsupported(
            "effective UID lookup is unavailable on this Unix target".to_owned(),
        ))
    }
}

#[cfg(unix)]
fn atomic_write_private(path: &Path, bytes: &[u8]) -> Result<FileIdentity, GatewayError> {
    use std::fs::{self, OpenOptions};
    use std::io::Write;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let parent = path
        .parent()
        .ok_or_else(|| GatewayError::Protocol(format!("path has no parent: {}", path.display())))?;
    let parent_metadata = fs::symlink_metadata(parent)?;
    let parent_identity = FileIdentity {
        device: parent_metadata.dev(),
        inode: parent_metadata.ino(),
    };
    if !parent_metadata.file_type().is_dir()
        || parent_metadata.uid() != effective_uid_for_publication()?
        || parent_metadata.mode() & 0o077 != 0
    {
        return Err(GatewayError::Protocol(format!(
            "publication parent is not private: {}",
            parent.display()
        )));
    }
    if fs::symlink_metadata(path)
        .map(|metadata| metadata.file_type().is_symlink())
        .unwrap_or(false)
    {
        return Err(GatewayError::Protocol(format!(
            "publication destination cannot be a symlink: {}",
            path.display()
        )));
    }
    let temp = parent.join(format!(
        ".{}.{}",
        path.file_name().unwrap_or_default().to_string_lossy(),
        random_epoch()
    ));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp)?;
    if let Err(error) = file.set_permissions(fs::Permissions::from_mode(0o600)) {
        let _ = fs::remove_file(&temp);
        return Err(error.into());
    }
    if let Err(error) = file.write_all(bytes).and_then(|_| file.sync_all()) {
        let _ = fs::remove_file(&temp);
        return Err(error.into());
    }
    let temp_metadata = fs::symlink_metadata(&temp)?;
    if !temp_metadata.file_type().is_file()
        || temp_metadata.uid() != parent_metadata.uid()
        || temp_metadata.mode() & 0o077 != 0
    {
        let _ = fs::remove_file(&temp);
        return Err(GatewayError::Protocol(
            "temporary publication file is not private".to_owned(),
        ));
    }
    let temp_identity = FileIdentity {
        device: temp_metadata.dev(),
        inode: temp_metadata.ino(),
    };
    let current_parent = fs::symlink_metadata(parent)?;
    if current_parent.dev() != parent_identity.device
        || current_parent.ino() != parent_identity.inode
    {
        let _ = fs::remove_file(&temp);
        return Err(GatewayError::Protocol(
            "publication parent changed during write".to_owned(),
        ));
    }
    if let Err(error) = fs::rename(&temp, path) {
        let _ = fs::remove_file(&temp);
        return Err(error.into());
    }
    let current_parent = fs::symlink_metadata(parent)?;
    if current_parent.dev() != parent_identity.device
        || current_parent.ino() != parent_identity.inode
    {
        remove_owned_file(path, temp_identity);
        return Err(GatewayError::Protocol(
            "publication parent changed during rename".to_owned(),
        ));
    }
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) => {
            remove_owned_file(path, temp_identity);
            return Err(error.into());
        }
    };
    if metadata.uid() != parent_metadata.uid() || metadata.mode() & 0o077 != 0 {
        remove_owned_file(
            path,
            FileIdentity {
                device: metadata.dev(),
                inode: metadata.ino(),
            },
        );
        return Err(GatewayError::Protocol(format!(
            "published control record is not private: {}",
            path.display()
        )));
    }
    Ok(FileIdentity {
        device: metadata.dev(),
        inode: metadata.ino(),
    })
}

#[cfg(unix)]
fn remove_owned_socket(path: &Path, expected: FileIdentity) {
    use std::fs;
    use std::os::unix::fs::MetadataExt;
    if let Ok(metadata) = fs::symlink_metadata(path) {
        if metadata.dev() == expected.device && metadata.ino() == expected.inode {
            let _ = fs::remove_file(path);
        }
    }
}

#[cfg(unix)]
fn remove_owned_file(path: &Path, expected: FileIdentity) {
    remove_owned_socket(path, expected);
}

#[cfg(windows)]
fn atomic_write_private(path: &Path, bytes: &[u8]) -> Result<FileIdentity, GatewayError> {
    use std::fs::{self, OpenOptions};
    use std::io::Write;

    let parent = path
        .parent()
        .ok_or_else(|| GatewayError::Protocol(format!("path has no parent: {}", path.display())))?;
    let parent_metadata = fs::symlink_metadata(parent)?;
    if !parent_metadata.file_type().is_dir() {
        return Err(GatewayError::Protocol(format!(
            "publication parent is not private: {}",
            parent.display()
        )));
    }
    if fs::symlink_metadata(path)
        .map(|metadata| metadata.file_type().is_symlink())
        .unwrap_or(false)
    {
        return Err(GatewayError::Protocol(format!(
            "publication destination cannot be a symlink: {}",
            path.display()
        )));
    }
    let temp = parent.join(format!(
        ".{}.{}",
        path.file_name().unwrap_or_default().to_string_lossy(),
        random_epoch()
    ));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp)?;
    if let Err(error) = file.write_all(bytes).and_then(|_| file.sync_all()) {
        let _ = fs::remove_file(&temp);
        return Err(error.into());
    }
    drop(file);
    if let Err(error) = fs::remove_file(path) {
        if error.kind() != std::io::ErrorKind::NotFound {
            let _ = fs::remove_file(&temp);
            return Err(error.into());
        }
    }
    if let Err(error) = fs::rename(&temp, path) {
        let _ = fs::remove_file(&temp);
        return Err(error.into());
    }
    Ok(FileIdentity)
}

#[cfg(windows)]
fn remove_owned_file(path: &Path, _expected: FileIdentity) {
    let _ = fs::remove_file(path);
}

#[cfg(windows)]
async fn control_loop_windows(
    mut listener: tokio::net::windows::named_pipe::NamedPipeServer,
    pipe_name: String,
    protocol: ControlProtocol,
    mut stop: oneshot::Receiver<()>,
    failure: watch::Sender<Option<String>>,
) {
    use tokio::net::windows::named_pipe::ServerOptions;

    let mut children = JoinSet::new();
    let pending_connections = Arc::new(Semaphore::new(MAX_PENDING_CONTROL_CONNECTIONS));
    loop {
        tokio::select! {
            _ = &mut stop => break,
            Some(_) = children.join_next() => {},
            connected = listener.connect() => {
                match connected {
                    Ok(()) => {
                        let next = match ServerOptions::new().create(&pipe_name) {
                            Ok(next) => next,
                            Err(error) => {
                                let _ = failure.send(Some(error.to_string()));
                                break;
                            }
                        };
                        let connected = std::mem::replace(&mut listener, next);
                        let Ok(permit) = Arc::clone(&pending_connections).try_acquire_owned() else {
                            let _ = connected.disconnect();
                            continue;
                        };
                        let protocol = protocol.clone();
                        children.spawn(async move {
                            let _permit = permit;
                            let _ = handle_windows_control_connection(connected, protocol).await;
                        });
                    }
                    Err(error) => {
                        let _ = failure.send(Some(error.to_string()));
                        break;
                    }
                }
            }
        }
    }
    children.abort_all();
    while children.join_next().await.is_some() {}
}

#[cfg(windows)]
async fn handle_windows_control_connection(
    stream: tokio::net::windows::named_pipe::NamedPipeServer,
    protocol: ControlProtocol,
) -> Result<(), GatewayError> {
    // Named pipes are created with the current user's default DACL, so pipe access is already
    // scoped to the creating user; tokio exposes no safe peer-SID lookup, so the protocol seam
    // uses the fixed Windows peer identity.
    protocol.serve(stream, Some(WINDOWS_CONTROL_PEER_ID)).await
}

#[cfg(unix)]
async fn control_loop(
    listener: tokio::net::UnixListener,
    protocol: ControlProtocol,
    mut stop: oneshot::Receiver<()>,
    failure: watch::Sender<Option<String>>,
) {
    let mut children = JoinSet::new();
    let pending_connections = Arc::new(Semaphore::new(MAX_PENDING_CONTROL_CONNECTIONS));
    loop {
        tokio::select! {
            _ = &mut stop => break,
            Some(_) = children.join_next() => {},
            accepted = listener.accept() => {
                match accepted {
                    Ok((stream, _)) => {
                        let Ok(permit) = Arc::clone(&pending_connections).try_acquire_owned() else {
                            // Keep the control accept loop responsive while refusing excess
                            // unauthenticated connections without spawning unbounded tasks.
                            continue;
                        };
                        let protocol = protocol.clone();
                        children.spawn(async move {
                            let _permit = permit;
                            let _ = handle_control_connection(stream, protocol).await;
                        });
                    }
                    Err(error) => {
                        let _ = failure.send(Some(error.to_string()));
                        break;
                    }
                }
            }
        }
    }
    children.abort_all();
    while children.join_next().await.is_some() {}
}

#[cfg(unix)]
async fn handle_control_connection(
    stream: tokio::net::UnixStream,
    protocol: ControlProtocol,
) -> Result<(), GatewayError> {
    let peer = stream
        .peer_cred()
        .map_err(|_| GatewayError::Protocol("control peer identity unavailable".to_owned()))?;
    protocol.serve(stream, Some(peer.uid())).await
}

async fn read_control_line<S>(stream: &mut S) -> Result<(Vec<u8>, bool), std::io::Error>
where
    S: tokio::io::AsyncRead + Unpin,
{
    let mut line = Vec::with_capacity(256);
    let mut terminated = false;
    for _ in 0..=CONTROL_MAX_REQUEST_BYTES {
        let mut byte = [0_u8; 1];
        let read = stream.read(&mut byte).await?;
        if read == 0 {
            break;
        }
        line.push(byte[0]);
        if byte[0] == b'\n' {
            terminated = true;
            break;
        }
    }
    Ok((line, terminated))
}

fn control_request(
    raw: &[u8],
    tickets: &TicketStore,
    config: &GatewayConfig,
    readiness: &Value,
    peer_uid: u32,
) -> Value {
    let mut response = match serde_json::from_slice::<Value>(raw) {
        Ok(Value::Object(request)) => {
            let id = request.get("id").cloned();
            let verb = request.get("verb").and_then(Value::as_str);
            let envelope_ok = request.get("protocol").and_then(Value::as_u64)
                == Some(CONTROL_PROTOCOL_VERSION)
                && request
                    .keys()
                    .all(|key| matches!(key.as_str(), "protocol" | "verb" | "id" | "params"));
            let result = if !envelope_ok {
                Err("PermissionError: invalid control envelope".to_owned())
            } else {
                match verb {
                    // v1.0.2 treats these as argumentless handlers: params are optional and
                    // ignored when present, including an empty object.
                    Some("identify") => Ok(control_identify_payload(config)),
                    Some("status") => Ok(control_status_payload(readiness)),
                    Some("session-ticket") => {
                        control_session_ticket(request.get("params"), tickets, config, peer_uid)
                    }
                    Some(other) => Err(format!("unknown verb: '{other}'")),
                    None => Err("ValueError: invalid control verb".to_owned()),
                }
            };
            let mut response = match result {
                Ok(result) => json!({
                    "ok": true,
                    "protocol": CONTROL_PROTOCOL_VERSION,
                    "result": result
                }),
                Err(error) => {
                    let error = if error.starts_with("unknown verb:")
                        || error.starts_with("PermissionError:")
                        || error.starts_with("ValueError:")
                    {
                        error
                    } else {
                        format!("PermissionError: {error}")
                    };
                    json!({
                        "ok": false,
                        "error": error,
                        "protocol": CONTROL_PROTOCOL_VERSION,
                        "supported_verbs": ["identify", "session-ticket", "status"]
                    })
                }
            };
            if let Some(id) = id {
                response["id"] = id;
            }
            response
        }
        Ok(_) => json!({
            "ok": false,
            "error": "ValueError: request must be a JSON object",
            "protocol": CONTROL_PROTOCOL_VERSION
        }),
        Err(_) => json!({
            "ok": false,
            "error": "JSONDecodeError: invalid JSON",
            "protocol": CONTROL_PROTOCOL_VERSION
        }),
    };
    if !response.is_object() {
        response = json!({"ok": false, "error": "invalid control response", "protocol": CONTROL_PROTOCOL_VERSION});
    }
    response
}

fn control_identify_payload(config: &GatewayConfig) -> Value {
    json!({
        "protocol": CONTROL_PROTOCOL_VERSION,
        "kind": "hermes-gateway",
        "pid": std::process::id(),
        "start_time": process_start_time(),
        "hermes_home": config.profile_home,
        "profile": config.profile_id,
        "supervisor": delta::supervision::process_supervisor(),
        "launch_supervisor": delta::supervision::process_supervisor()
    })
}

fn control_status_payload(readiness: &Value) -> Value {
    let mut status = readiness.clone();
    if let Some(object) = status.as_object_mut() {
        object.insert("protocol".to_owned(), json!(CONTROL_PROTOCOL_VERSION));
        object.insert("answered_at".to_owned(), json!(unix_timestamp()));
        object.insert("answering_pid".to_owned(), json!(std::process::id()));
    }
    status
}

fn control_session_ticket(
    params: Option<&Value>,
    tickets: &TicketStore,
    config: &GatewayConfig,
    peer_uid: u32,
) -> Result<Value, String> {
    let params = params
        .and_then(Value::as_object)
        .ok_or_else(|| "invalid bootstrap parameters".to_owned())?;
    if params.keys().any(|key| {
        !matches!(
            key.as_str(),
            "profile_id" | "instance_id" | "purpose" | "scope" | "subject" | "restart_wait" | "via"
        )
    }) {
        return Err("invalid bootstrap parameters".to_owned());
    }
    let profile_id = params
        .get("profile_id")
        .and_then(Value::as_str)
        .ok_or_else(|| "invalid bootstrap parameters".to_owned())?;
    let instance_id = params
        .get("instance_id")
        .and_then(Value::as_str)
        .ok_or_else(|| "invalid bootstrap parameters".to_owned())?;
    let purpose = params
        .get("purpose")
        .and_then(Value::as_str)
        .ok_or_else(|| "invalid bootstrap parameters".to_owned())?;
    let scope = match params.get("scope") {
        None => "profile",
        Some(Value::String(value)) => value.as_str(),
        Some(_) => return Err("invalid bootstrap parameters".to_owned()),
    };
    let subject = match params.get("subject") {
        None => format!("uid:{peer_uid}"),
        Some(Value::String(value)) => value.clone(),
        Some(_) => return Err("invalid bootstrap parameters".to_owned()),
    };
    let purpose = match purpose {
        "interactive" => TicketPurpose::Interactive,
        _ => return Err("bootstrap binding rejected".to_owned()),
    };
    let restart_wait = match params.get("restart_wait") {
        None => "refuse",
        Some(Value::String(value)) => value.as_str(),
        Some(_) => return Err("invalid bootstrap parameters".to_owned()),
    };
    let via = match params.get("via") {
        None => None,
        Some(Value::String(value)) => Some(value.as_str()),
        Some(_) => return Err("invalid bootstrap parameters".to_owned()),
    };
    if instance_id != config.instance_id
        || profile_id != config.profile_id
        || subject.is_empty()
        || subject.len() > 256
        || restart_wait != "refuse"
        || via.is_some_and(|value| value != "dashboard-login")
        || (params.get("subject").is_some()
            && subject != format!("uid:{peer_uid}")
            && !valid_authenticated_subject(&subject))
    {
        return Err("bootstrap binding rejected".to_owned());
    }
    let ticket = tickets
        .mint_for_options(
            profile_id,
            &subject,
            purpose,
            scope,
            params.contains_key("restart_wait"),
            via,
        )
        .map_err(|_| "bootstrap binding rejected".to_owned())?;
    Ok(json!({
        "ticket": ticket,
        "expires_in_seconds": 30,
        "instance_id": config.instance_id,
        "profile_id": profile_id,
        "runtime_protocol": CONTROL_PROTOCOL_VERSION
    }))
}

async fn serve_connection(
    stream: TcpStream,
    state: Arc<Mutex<GatewayState>>,
    tickets: Arc<TicketStore>,
    config: GatewayConfig,
) -> Result<(), GatewayError> {
    let protocol_config = tungstenite::protocol::WebSocketConfig {
        max_message_size: Some(MAX_RPC_BYTES),
        max_frame_size: Some(MAX_RPC_BYTES),
        ..Default::default()
    };
    let callback_tickets = Arc::clone(&tickets);
    let callback_config = config.clone();
    let redeemed_grant = Arc::new(Mutex::new(None::<TicketGrant>));
    let callback_grant = Arc::clone(&redeemed_grant);
    let mut socket = timeout(
        WS_HANDSHAKE_TIMEOUT,
        accept_hdr_async_with_config(
            stream,
            move |request: &Request, mut response: Response| {
                if request.uri().path() != GATEWAY_WS_PATH {
                    return Err(handshake_error(StatusCode::NOT_FOUND, "not found"));
                }
                if query_contains_ticket(request.uri().query()) {
                    return Err(handshake_error(
                        StatusCode::UNAUTHORIZED,
                        "query ticket rejected",
                    ));
                }
                let raw_protocols = request
                    .headers()
                    .get("Sec-WebSocket-Protocol")
                    .and_then(|value| value.to_str().ok())
                    .unwrap_or_default();
                let protocols = raw_protocols
                    .split(',')
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(str::to_owned)
                    .collect::<Vec<_>>();
                let ticket = validate_gateway_subprotocols(&protocols)
                    .map_err(|_| handshake_error(StatusCode::UNAUTHORIZED, "unauthorized"))?;
                let grant = callback_tickets
                    .redeem(
                        &ticket,
                        &callback_config.instance_id,
                        &callback_config.profile_id,
                        TicketPurpose::Interactive,
                    )
                    .map_err(|_| handshake_error(StatusCode::UNAUTHORIZED, "unauthorized"))?;
                if let Ok(mut slot) = callback_grant.lock() {
                    *slot = Some(grant);
                } else {
                    return Err(handshake_error(StatusCode::UNAUTHORIZED, "unauthorized"));
                }
                response.headers_mut().insert(
                    "Sec-WebSocket-Protocol",
                    HeaderValue::from_static(GATEWAY_WS_PROTOCOL),
                );
                Ok(response)
            },
            Some(protocol_config),
        ),
    )
    .await
    .map_err(|_| GatewayError::Protocol("websocket_handshake_timeout".to_owned()))?
    .map_err(|error| GatewayError::Protocol(error.to_string()))?;

    let grant = redeemed_grant
        .lock()
        .map_err(|_| GatewayError::Protocol("gateway authorization unavailable".to_owned()))?
        .take()
        .ok_or_else(|| GatewayError::Protocol("gateway authorization unavailable".to_owned()))?;
    let (outbound, mut outbound_frames) = mpsc::channel::<Value>(MAX_SERVER_REQUEST_QUEUE);
    let connection_id = {
        let mut state = state
            .lock()
            .map_err(|_| GatewayError::Protocol("gateway state unavailable".to_owned()))?;
        state.register_connection(&grant, outbound)
    };
    let _registration = ConnectionRegistration {
        state: Arc::clone(&state),
        id: connection_id,
    };
    let mut connection = ConnectionContext {
        id: connection_id,
        grant,
        attached_sessions: HashSet::new(),
        client_capabilities: None,
        client_identity: None,
        device: None,
    };
    // Oracle ``tui_gateway/ws.py`` ready: the resolved profile skin, the process replay epoch and
    // per-connection capability flags. ``runtime.describe`` answers the same skin payload, so both
    // are resolved from one descriptor here instead of drifting into different placeholder bodies.
    let (process_describe, process_replay_epoch) = {
        let state = state
            .lock()
            .map_err(|_| GatewayError::Protocol("gateway state unavailable".to_owned()))?;
        (state.runtime_describe(), state.replay_epoch.clone())
    };

    let ready = GatewayEvent {
        jsonrpc: "2.0".to_owned(),
        method: "event".to_owned(),
        params: GatewayEventParams {
            event_type: "gateway.ready".to_owned(),
            payload: serde_json::to_value(GatewayReadyPayload {
                skin: process_describe.skin.unwrap_or_default(),
                change_events: true,
                replay_epoch: process_replay_epoch,
                heartbeat: Some(true),
                session_authority: Some(true),
                skin_etag: "".to_owned(),
                skin_profile: None,
                profile_skins: None,
                resumed_handshake: Some(true),
            })
            .map_err(|error| GatewayError::Protocol(error.to_string()))?,
            extra: BTreeMap::new(),
        },
    };
    send_json(&mut socket, &ready).await?;

    loop {
        let next = tokio::select! {
            queued = outbound_frames.recv() => {
                match queued {
                    Some(frame) => {
                        send_json(&mut socket, &frame).await?;
                        continue;
                    }
                    None => return Ok(()),
                }
            }
            next = timeout(REQUEST_TIMEOUT, socket.next()) => next,
        };
        let message = match next {
            Ok(Some(Ok(message))) => message,
            Ok(Some(Err(error))) => return Err(GatewayError::Protocol(error.to_string())),
            Ok(None) => return Ok(()),
            Err(_) => return Ok(()),
        };
        match message {
            Message::Text(text) => {
                let outcome = match parse_rpc_frame(&text) {
                    Ok(IncomingRpc::Request(request)) => {
                        dispatch_request(&state, &mut connection, request)
                    }
                    Ok(IncomingRpc::Notification(request)) => {
                        dispatch_notification(&state, &mut connection, request)
                    }
                    // An answer frame resolves a control owned by one of this
                    // connection's attached sessions. Unknown, foreign, settled,
                    // expired, and malformed answers are dropped without a reply,
                    // matching the oracle's response-frame behaviour while keeping
                    // the control pending or terminal as already recorded.
                    Ok(IncomingRpc::Response(response)) => {
                        dispatch_control_response(&state, &connection, response)
                    }
                    Err(RpcParseError::Parse) => DispatchOutcome {
                        response: Some(error_response(
                            JsonRpcId::Null,
                            -32700,
                            "parse error",
                            None,
                        )),
                        events: Vec::new(),
                    },
                    Err(RpcParseError::InvalidRequest { id, message }) => DispatchOutcome {
                        response: Some(error_response(id, -32600, &message, None)),
                        events: Vec::new(),
                    },
                };
                if let Some(response) = outcome.response {
                    send_json(&mut socket, &response).await?;
                }
                for event in outcome.events {
                    send_json(&mut socket, &event).await?;
                }
            }
            Message::Ping(payload) => {
                timeout(OUTBOUND_IO_TIMEOUT, socket.send(Message::Pong(payload)))
                    .await
                    .map_err(|_| GatewayError::Protocol("outbound_send_timeout".to_owned()))?
                    .map_err(ws_error)?
            }
            Message::Close(_) => return Ok(()),
            Message::Binary(_) => {
                let response = error_response(JsonRpcId::Null, -32700, "parse error", None);
                send_json(&mut socket, &response).await?;
            }
            Message::Pong(_) => {}
            Message::Frame(_) => {}
        }
    }
}

fn dispatch_control_response(
    state: &Arc<Mutex<GatewayState>>,
    connection: &ConnectionContext,
    response: JsonRpcResponse,
) -> DispatchOutcome {
    let mut state = match state.lock() {
        Ok(state) => state,
        Err(_) => {
            return DispatchOutcome {
                response: None,
                events: Vec::new(),
            }
        }
    };
    let frame = match serde_json::to_value(&response) {
        Ok(frame) => frame,
        Err(_) => {
            return DispatchOutcome {
                response: None,
                events: Vec::new(),
            }
        }
    };
    let now_ms = unix_timestamp_ms();
    let request_id = frame.get("id").and_then(Value::as_str).map(str::to_owned);
    for session_id in connection.attached_sessions.iter() {
        let Some(handle) = state.control_bindings.get(session_id).cloned() else {
            continue;
        };
        if request_id
            .as_deref()
            .is_some_and(|request_id| state.control_admission_is_terminal(session_id, request_id))
        {
            // The admission already has a terminal receipt (cancellation is the only path
            // that can reach here with a still-tracked control). Reject the frame before
            // `resolve_frame` regardless of the control's own state.
            break;
        }
        match state.controls.resolve_frame(&handle, &frame, now_ms) {
            Ok(_) => {
                if let Some(request_id) = &request_id {
                    state.settle_interactive_turn(session_id, request_id, now_ms);
                }
                break;
            }
            Err(ControlError::Expired) => {
                // The control already expired; scrape the terminal outcome so a parked tool
                // turn ends now instead of waiting out the same deadline.
                if let Some(request_id) = &request_id {
                    state.settle_interactive_turn(session_id, request_id, now_ms);
                }
                break;
            }
            Err(ControlError::UnknownRequest | ControlError::Denied) => continue,
            Err(_) => break,
        }
    }
    DispatchOutcome {
        response: None,
        events: Vec::new(),
    }
}

fn dispatch_notification(
    state: &Arc<Mutex<GatewayState>>,
    connection: &mut ConnectionContext,
    request: JsonRpcNotification,
) -> DispatchOutcome {
    let mut outcome = dispatch_request(
        state,
        connection,
        JsonRpcRequest {
            jsonrpc: request.jsonrpc,
            id: JsonRpcId::Null,
            method: request.method,
            params: request.params,
            extra: request.extra,
        },
    );
    outcome.response = None;
    outcome
}

fn handshake_error(status: StatusCode, reason: &str) -> ErrorResponse {
    Response::builder()
        .status(status)
        .header("Content-Type", "text/plain; charset=utf-8")
        .body(Some(reason.to_owned()))
        .unwrap_or_else(|_| ErrorResponse::new(Some("unauthorized".to_owned())))
}

fn ws_error(error: tungstenite::Error) -> GatewayError {
    GatewayError::Protocol(error.to_string())
}

async fn send_json<S, T>(
    socket: &mut tokio_tungstenite::WebSocketStream<S>,
    value: &T,
) -> Result<(), GatewayError>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    T: Serialize,
{
    let text = bounded_json_text(value)?;
    timeout(OUTBOUND_IO_TIMEOUT, socket.send(Message::Text(text)))
        .await
        .map_err(|_| GatewayError::Protocol("outbound_send_timeout".to_owned()))?
        .map_err(ws_error)
}

fn bounded_json_text<T: Serialize>(value: &T) -> Result<String, GatewayError> {
    let text =
        serde_json::to_string(value).map_err(|error| GatewayError::Protocol(error.to_string()))?;
    if text.len() > MAX_OUTBOUND_BYTES {
        return Err(GatewayError::Protocol(
            "outbound_message_too_large".to_owned(),
        ));
    }
    Ok(text)
}

fn error_response(id: JsonRpcId, code: i32, message: &str, data: Option<Value>) -> JsonRpcResponse {
    JsonRpcResponse {
        jsonrpc: "2.0".to_owned(),
        id,
        result: None,
        error: Some(JsonRpcError {
            code,
            message: message.to_owned(),
            data,
        }),
    }
}

fn success_response(id: JsonRpcId, result: impl Serialize) -> JsonRpcResponse {
    match serde_json::to_value(result) {
        Ok(result) => JsonRpcResponse {
            jsonrpc: "2.0".to_owned(),
            id,
            result: Some(result),
            error: None,
        },
        Err(error) => error_response(
            id,
            INTERNAL_ERROR_CODE,
            "internal error",
            Some(json!({"reason": "internal_error", "details": error.to_string()})),
        ),
    }
}

fn invalid_params(id: JsonRpcId, detail: impl Into<String>) -> JsonRpcResponse {
    error_response(
        id,
        INVALID_PARAMS_CODE,
        "invalid_params",
        Some(json!({"reason": "invalid_params", "details": detail.into()})),
    )
}

fn control_view_payload(view: &ControlView, generation: u64, frame: Value) -> Value {
    json!({
        "request_id": &view.id,
        "method": &view.method,
        "session_id": &view.session_id,
        "generation": generation,
        "state": view.state.as_str(),
        "created_at_ms": view.created_at_ms,
        "deadline_ms": view.deadline_ms,
        "frame": frame,
    })
}

/// The replay entry is the request frame's params only. `ControlView` carries no answer, and the
/// prompt serializer excludes secret values, so no settlement payload can enter `open_requests`.
fn open_request_entry(view: &ControlView) -> Option<OpenRequestEntry> {
    let frame = view.frame().ok()?;
    let params = frame.get("params")?.as_object()?.clone();
    Some(OpenRequestEntry {
        id: view.id.clone(),
        method: view.method.clone(),
        params: params.into_iter().collect(),
    })
}

fn control_error_reason(error: ControlError) -> &'static str {
    match error {
        ControlError::UnknownRequest => "unknown_request",
        ControlError::Denied => "denied",
        ControlError::SessionClosed => "session_closed",
        ControlError::AlreadySettled => "already_settled",
        ControlError::Expired => "expired",
        ControlError::InvalidPayload => "invalid_payload",
        ControlError::UnsupportedChoice => "unsupported_choice",
        ControlError::TooManyOpen => "too_many_open",
        ControlError::TooManySessions => "too_many_sessions",
        ControlError::UnknownQuestion => "unknown_question",
        ControlError::Internal => "internal",
    }
}

fn control_error_response(id: JsonRpcId, error: ControlError) -> JsonRpcResponse {
    error_response(
        id,
        INVALID_PARAMS_CODE,
        "invalid_params",
        Some(json!({"reason": format!("control_{}", control_error_reason(error))})),
    )
}

fn stale_generation(id: JsonRpcId) -> JsonRpcResponse {
    error_response(
        id,
        INVALID_PARAMS_CODE,
        "stale_generation",
        Some(json!({"reason": "stale_generation"})),
    )
}

fn unix_timestamp_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

fn storage_unavailable(id: JsonRpcId) -> JsonRpcResponse {
    error_response(
        id,
        STORAGE_UNAVAILABLE_CODE,
        "storage_unavailable",
        Some(json!({"reason": "storage_unavailable"})),
    )
}

fn unsupported_response(id: JsonRpcId, detail: &str) -> JsonRpcResponse {
    error_response(
        id,
        -32601,
        "unsupported",
        Some(json!({"reason": "unsupported", "details": detail})),
    )
}

fn conflict_response(id: JsonRpcId, field: &str) -> JsonRpcResponse {
    error_response(
        id,
        INVALID_PARAMS_CODE,
        "admission_conflict",
        Some(json!({
            "reason": "admission_conflict",
            "field": field,
            "detail": "retry identity was already used with different parameters"
        })),
    )
}

fn quota_response(id: JsonRpcId, detail: &str) -> JsonRpcResponse {
    error_response(
        id,
        INVALID_PARAMS_CODE,
        "quota_exceeded",
        Some(json!({"reason": "quota_exceeded", "detail": detail})),
    )
}

/// A method this build recognizes but cannot serve because the owning subsystem is absent.
/// The JSON-RPC code stays `-32601` (method unavailable) and the data names the capability, so
/// clients get a precise refusal instead of a generic "unknown method".
fn method_not_available_response(id: JsonRpcId, method: &str, capability: &str) -> JsonRpcResponse {
    error_response(
        id,
        -32601,
        &format!("method_not_available: {capability}"),
        Some(json!({
            "reason": "method_not_available",
            "method": method,
            "capability": capability
        })),
    )
}

/// A desktop-host operation with no connected host. Mirrors the tool layer's `unsupported_host`
/// reason and never performs a partial local action.
fn unsupported_host_response(id: JsonRpcId, method: &str, host: &str) -> JsonRpcResponse {
    error_response(
        id,
        -32601,
        "unsupported_host",
        Some(json!({
            "reason": "unsupported_host",
            "method": method,
            "host": host
        })),
    )
}

fn invalid_params_field(id: JsonRpcId, field: &str, detail: &str) -> JsonRpcResponse {
    error_response(
        id,
        INVALID_PARAMS_CODE,
        "invalid_params",
        Some(json!({"reason": "invalid_params", "field": field, "details": detail})),
    )
}

fn unix_timestamp() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs_f64())
        .unwrap_or(0.0)
}

/// Mirror `SessionStore`'s title normalisation without writing a second persistence path:
/// strip controls, collapse whitespace runs, trim, and refuse empty or over-100-character
/// titles before the value reaches the store.
fn normalize_session_title(raw: &str) -> Result<String, String> {
    let mut cleaned = String::with_capacity(raw.len());
    let mut pending_space = false;
    for character in raw.chars() {
        if matches!(
            character as u32,
            0x00..=0x08
                | 0x0b
                | 0x0c
                | 0x0e..=0x1f
                | 0x7f
                | 0x200b..=0x200f
                | 0x2028..=0x202e
                | 0x2060..=0x2069
                | 0xfeff
                | 0xfffc
                | 0xfff9..=0xfffb
        ) {
            continue;
        }
        if character.is_whitespace() {
            pending_space = !cleaned.is_empty();
            continue;
        }
        if pending_space {
            cleaned.push(' ');
            pending_space = false;
        }
        cleaned.push(character);
    }
    if cleaned.is_empty() {
        return Err("title must not be empty".to_owned());
    }
    let length = cleaned.chars().count();
    if length > 100 {
        return Err(format!(
            "title must be at most 100 characters ({length} given)"
        ));
    }
    Ok(cleaned)
}

/// Keep one tool event payload bounded; the replay ring refuses a hit that would exhaust the
/// per-session budget, and a truncated marker is better than dropping the event entirely.
fn bounded_tool_event_text(value: &str) -> String {
    const LIMIT: usize = 4096;
    if value.len() <= LIMIT {
        return value.to_owned();
    }
    let mut end = LIMIT;
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    format!(
        "{}… [truncated {} bytes]",
        &value[..end],
        value.len().saturating_sub(end)
    )
}

/// Bounded stat signature of the profile's `skills/` tree. The change watcher's oracle uses a
/// scope signature; this candidate has no watcher loop, so the same idea is computed on query.
fn skills_tree_signature(profile_home: &Path) -> String {
    let mut hasher = Sha256::new();
    let mut entries = 0usize;
    skills_tree_walk(
        &profile_home.join("skills"),
        Path::new(""),
        &mut hasher,
        &mut entries,
        0,
    );
    URL_SAFE_NO_PAD.encode(hasher.finalize())
}

fn skills_tree_walk(
    directory: &Path,
    relative: &Path,
    hasher: &mut Sha256,
    entries: &mut usize,
    depth: usize,
) {
    if depth > 8 || *entries > 4096 {
        return;
    }
    let Ok(read) = fs::read_dir(directory) else {
        return;
    };
    let mut children = read.filter_map(Result::ok).collect::<Vec<_>>();
    children.sort_by_key(|entry| entry.file_name());
    for child in children {
        if *entries > 4096 {
            return;
        }
        *entries += 1;
        let path = child.path();
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            continue;
        };
        if metadata.file_type().is_symlink() {
            continue;
        }
        let child_relative = relative.join(child.file_name());
        hasher.update(child_relative.to_string_lossy().as_bytes());
        hasher.update([0]);
        if metadata.is_dir() {
            hasher.update(b"d");
            skills_tree_walk(&path, &child_relative, hasher, entries, depth + 1);
        } else {
            hasher.update(b"f");
            hasher.update(metadata.len().to_le_bytes());
            if let Ok(modified) = metadata.modified() {
                if let Ok(duration) = modified.duration_since(UNIX_EPOCH) {
                    hasher.update(duration.as_nanos().to_le_bytes());
                }
            }
        }
        hasher.update([0xff]);
    }
}

fn process_start_time() -> f64 {
    static START_TIME: OnceLock<f64> = OnceLock::new();
    *START_TIME.get_or_init(unix_timestamp)
}

/// New-surface parameter validation: a malformed or unknown field is the JSON-RPC
/// invalid-params error (-32602), with the offending field named when serde exposes it.
/// The pre-existing methods keep [`typed_params`] and their 4001 contract.
fn typed_params_strict<T: DeserializeOwned>(
    id: &JsonRpcId,
    params: Option<Value>,
) -> Result<T, JsonRpcResponse> {
    let value = match params {
        None | Some(Value::Null) => Value::Object(Map::new()),
        Some(value) => value,
    };
    if !value.is_object() {
        return Err(error_response(
            id.clone(),
            -32602,
            "invalid params: expected an object",
            None,
        ));
    }
    serde_json::from_value(value).map_err(|error| {
        let details = error.to_string();
        error_response(
            id.clone(),
            -32602,
            "invalid params",
            Some(json!({
                "reason": "invalid_params",
                "field": serde_field_hint(&details),
                "details": details
            })),
        )
    })
}

fn serde_field_hint(message: &str) -> String {
    for prefix in ["missing field `", "unknown field `"] {
        if let Some(start) = message.find(prefix) {
            let rest = &message[start + prefix.len()..];
            if let Some(end) = rest.find('`') {
                return rest[..end].to_owned();
            }
        }
    }
    "params".to_owned()
}

/// v1.0.6 `gateway/session_policy.py::_apply_launch_overrides`: an explicit
/// `reasoning` launch level must name the shared effort vocabulary, and
/// `persistent` must be supported by the route this gateway session runs on.
fn validate_session_reasoning(
    id: &JsonRpcId,
    params: &SessionCreateParams,
    provider: Option<&GatewayProviderConfig>,
) -> Result<(), JsonRpcResponse> {
    let model = provider
        .map(|route| route.model.as_str())
        .or(params.model.as_deref())
        .unwrap_or("");
    let (provider_name, base_url) = match provider {
        Some(route) => ("custom", Some(route.base_url.as_str())),
        None => ("", None),
    };
    for reasoning in [
        params.reasoning.as_deref(),
        params.reasoning_effort.as_deref(),
    ]
    .into_iter()
    .flatten()
    {
        if ReasoningConfig::parse(&Value::String(reasoning.to_owned())).is_none() {
            return Err(invalid_params_field(
                id.clone(),
                "reasoning",
                &format!("not a known effort level: {reasoning:?}"),
            ));
        }
        if let Some(refusal) = persistent_rejection(reasoning, provider_name, model, base_url, None)
        {
            return Err(invalid_params_field(id.clone(), "reasoning", &refusal));
        }
    }
    Ok(())
}

/// Normalize the session's requested reasoning effort into the renderer's
/// `reasoning_effort` / `reasoning_effort_wire` strings while keeping an
/// always-present value (`""` = route/profile default, `"none"` = thinking off).
fn session_reasoning_fields(params: &SessionCreateParams) -> (String, String) {
    let raw = params
        .reasoning_effort
        .as_deref()
        .or(params.reasoning.as_deref());
    let Some(raw) = raw else {
        return (String::new(), String::new());
    };
    match ReasoningConfig::parse(&Value::String(raw.to_owned())) {
        Some(ReasoningConfig::Disabled) => ("none".to_owned(), "none".to_owned()),
        Some(ReasoningConfig::Effort(level)) => {
            let wire = if level == "ultra" {
                "max".to_owned()
            } else {
                level.clone()
            };
            (level, wire)
        }
        None => (String::new(), String::new()),
    }
}

/// `session.create` is strict for non-desktop clients (unknown fields are a 4001 invalid-params
/// error), while the canonical desktop/webapp payload may carry additive fields. The latter is
/// parsed through the same struct after dropping fields this version does not know about.
fn parse_session_create_params(
    id: &JsonRpcId,
    params: Option<Value>,
) -> Result<SessionCreateParams, JsonRpcResponse> {
    let value = match params {
        None | Some(Value::Null) => Value::Object(Map::new()),
        Some(value) => value,
    };
    let Some(object) = value.as_object() else {
        return Err(error_response(
            id.clone(),
            -32602,
            "invalid params: expected an object",
            None,
        ));
    };
    let source = object
        .get("source")
        .and_then(Value::as_str)
        .unwrap_or("cli");
    if matches!(source, "desktop" | "webapp" | "gui") {
        let known: Option<Vec<String>> = serde_json::to_value(SessionCreateParams::default())
            .ok()
            .and_then(|default| default.as_object().cloned())
            .map(|fields| fields.keys().cloned().collect());
        let mut filtered = Map::new();
        for (key, value) in object {
            if known.as_ref().map_or(true, |known| known.contains(key)) {
                filtered.insert(key.clone(), value.clone());
            }
        }
        return serde_json::from_value(Value::Object(filtered))
            .map_err(|error| invalid_params(id.clone(), error.to_string()));
    }
    serde_json::from_value(value).map_err(|error| invalid_params(id.clone(), error.to_string()))
}

fn typed_params<T: DeserializeOwned>(
    id: &JsonRpcId,
    params: Option<Value>,
) -> Result<T, JsonRpcResponse> {
    let value = match params {
        None | Some(Value::Null) => Value::Object(Map::new()),
        Some(value) => value,
    };
    if !value.is_object() {
        // Oracle ``tui_gateway/server.py::_normalize_request``: a non-object params member is a
        // JSON-RPC invalid-params error (-32602), distinct from a valid envelope whose fields are
        // domain-invalid (4001).
        return Err(error_response(
            id.clone(),
            -32602,
            "invalid params: expected an object",
            None,
        ));
    }
    serde_json::from_value(value).map_err(|error| invalid_params(id.clone(), error.to_string()))
}

fn valid_session_end_reason(reason: &str) -> bool {
    !reason.is_empty()
        && reason.len() <= 64
        && reason
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
}

fn event_watermark(params: Option<&Value>) -> u64 {
    let Some(object) = params.and_then(Value::as_object) else {
        return 0;
    };
    if let Some(value) = object.get("last_sequence") {
        return value.as_u64().unwrap_or(0);
    }
    object.get("last_seen").and_then(Value::as_u64).unwrap_or(0)
}

fn gateway_root_path(config: &GatewayConfig) -> std::path::PathBuf {
    if config.profile_id != "default" {
        if let Some(parent) = config.profile_home.parent() {
            if parent.file_name().is_some_and(|name| name == "profiles") {
                if let Some(root) = parent.parent() {
                    return root.to_path_buf();
                }
            }
        }
    }
    config.profile_home.clone()
}

fn dispatch_request(
    state: &Arc<Mutex<GatewayState>>,
    connection: &mut ConnectionContext,
    request: JsonRpcRequest,
) -> DispatchOutcome {
    // Capability surfaces run registered tools and the durable session store without touching
    // live gateway state. Dispatch them before the state lock: a slow `cron.run` or a large
    // listing must not stall other connections' RPCs.
    if is_surface_method(&request.method) {
        return dispatch_surface_request(state, connection, request);
    }
    let id = request.id.clone();
    let event_watermark = event_watermark(request.params.as_ref());
    let state_arc = Arc::clone(state);
    let mut state = match state.lock() {
        Ok(state) => state,
        Err(_) => {
            return DispatchOutcome {
                response: Some(storage_unavailable(id)),
                events: Vec::new(),
            }
        }
    };
    // A single gateway process serves every profile under its home root. The desktop selects an
    // agent/profile by sending `profile` on each request (and may interleave connections for
    // different agents), so switch the active profile before dispatch and remember it on this
    // connection for requests that omit the field.
    let requested_profile = request
        .params
        .as_ref()
        .and_then(|params| params.get("profile"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_owned);
    let target_profile = requested_profile
        .clone()
        .unwrap_or_else(|| connection.grant.profile_id.clone());
    if target_profile != state.config.profile_id {
        let root = gateway_root_path(&state.config);
        if let Ok(home) = crate::profile_lifecycle::profile_home(&root, &target_profile) {
            if target_profile == "default" || home.home.is_dir() {
                state.config.profile_id = target_profile.clone();
                state.config.profile_home = home.home;
            }
        }
    }
    if target_profile == state.config.profile_id {
        connection.grant.profile_id = target_profile;
    }
    let log_request_id = crate::logging::new_request_id();
    let log_session_id = request
        .params
        .as_ref()
        .and_then(|params| {
            params
                .get("session_id")
                .or_else(|| params.get("sessionId"))
                .or_else(|| params.get("session"))
        })
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let log_method = request.method.clone();
    let log_started = std::time::Instant::now();
    let result = match request.method.as_str() {
        "ping" => match typed_params::<RuntimeDescribeParams>(&id, request.params) {
            Ok(_) => Ok((success_response(id, json!({"pong": true})), Vec::new())),
            Err(error) => Err(error),
        },
        "gateway.ping" => match typed_params::<RuntimeDescribeParams>(&id, request.params) {
            Ok(_) => Ok((success_response(id, json!({"ok": true})), Vec::new())),
            Err(error) => Err(error),
        },
        "gateway.capabilities" => {
            match typed_params::<RuntimeDescribeParams>(&id, request.params) {
                Ok(_) => Ok((
                    success_response(
                        id,
                        json!({
                            "per_session_exclusive_submit": true,
                            "resumed_handshake": true
                        }),
                    ),
                    Vec::new(),
                )),
                Err(error) => Err(error),
            }
        }
        "client.capabilities" => {
            match typed_params::<ClientCapabilitiesParams>(&id, request.params) {
                Ok(params) => match apply_client_capabilities(connection, params) {
                    Ok(result) => Ok((success_response(id, result), Vec::new())),
                    Err(problem) => Err(invalid_params(id, problem)),
                },
                Err(error) => Err(error),
            }
        }
        "runtime.describe" => match typed_params::<RuntimeDescribeParams>(&id, request.params) {
            Ok(_) => Ok((success_response(id, state.runtime_describe()), Vec::new())),
            Err(error) => Err(error),
        },
        "setup.status" => {
            let configured = profile_has_provider_config(&state.config.profile_home);
            Ok((
                success_response(
                    id,
                    json!({
                        "provider_configured": configured,
                        "ready": true,
                        "profile": state.config.profile_id,
                    }),
                ),
                Vec::new(),
            ))
        }
        "connectors.list" => Ok((
            success_response(id, json!({"available": true, "connectors": []})),
            Vec::new(),
        )),
        "connectors.catalog" => Ok((success_response(id, json!({"connectors": []})), Vec::new())),
        "connectors.accounts" => Ok((success_response(id, json!({"accounts": []})), Vec::new())),
        "connectors.tools" => {
            let slug = request
                .params
                .as_ref()
                .and_then(|value| value.get("slug"))
                .and_then(Value::as_str)
                .unwrap_or("");
            Ok((
                success_response(
                    id,
                    json!({
                        "connector": slug,
                        "toolkit_version": "",
                        "etag": "",
                        "fetched_at": 0,
                        "source": "cache",
                        "stale": false,
                        "tools": [],
                    }),
                ),
                Vec::new(),
            ))
        }
        "connectors.policy.get" => Ok((
            success_response(
                id,
                json!({"layers": [], "effective": {"mode": "unrestricted"}}),
            ),
            Vec::new(),
        )),
        "connectors.policy.set" => Ok((success_response(id, json!({"ok": true})), Vec::new())),
        "connectors.operation.status" => Ok((
            success_response(
                id,
                json!({"op_id": "", "seq": 0, "deadline_at": 0, "settled": true, "status": "settled", "targets": []}),
            ),
            Vec::new(),
        )),
        "connectors.operation.wake" => {
            Ok((success_response(id, json!({"woke": false})), Vec::new()))
        }
        "connectors.connect" => {
            let connectors = request
                .params
                .as_ref()
                .and_then(|value| value.get("connectors"))
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let targets: Vec<Value> = connectors
                .iter()
                .filter_map(Value::as_str)
                .map(|slug| json!({"connector": slug, "status": "failed", "error": "Connector OAuth is not configured for this profile."}))
                .collect();
            Ok((
                success_response(
                    id,
                    json!({
                        "op_id": "local-unavailable",
                        "seq": 0,
                        "deadline_at": 0,
                        "settled": true,
                        "settled_at": 0,
                        "settled_by": "error",
                        "targets": targets,
                        "status": "settled",
                        "note": "Connector operations are unavailable for the embedded local profile.",
                    }),
                ),
                Vec::new(),
            ))
        }
        "connectors.accounts.remove" => Ok((
            success_response(
                id,
                json!({"connection_id": "", "connector": "", "status": "removed"}),
            ),
            Vec::new(),
        )),
        "connectors.accounts.rename" => Ok((success_response(id, json!({"ok": true})), Vec::new())),
        "billing.state" => Ok((
            success_response(
                id,
                json!({
                    "ok": true,
                    "coming_soon": true,
                    "router_name": "Hermex Router",
                    "note": "Hermex Router is coming soon. Local Hermex account sign-in, plan, credits and billing are not available yet; connect to a remote Hermes instance for Nous Portal billing.",
                    "logged_in": false,
                    "free_tier_account": false,
                    "free_tier_model": null,
                    "org_name": null,
                    "org_slug": null,
                    "role": null,
                    "is_admin": false,
                    "can_change_plan": false,
                    "can_charge": false,
                    "balance_usd": null,
                    "balance_display": null,
                    "cli_billing_enabled": false,
                    "charge_presets": [],
                    "charge_presets_display": [],
                    "min_usd": null,
                    "max_usd": null,
                    "card": null,
                    "payment_method": null,
                    "monthly_cap": null,
                    "auto_reload": null,
                    "keep_going_on_credits": null,
                    "portal_url": null,
                    "error": null,
                    "usage": null,
                    "plan_usage": null,
                }),
            ),
            Vec::new(),
        )),
        "subscription.state" => Ok((
            success_response(
                id,
                json!({
                    "ok": true,
                    "coming_soon": true,
                    "router_name": "Hermex Router",
                    "note": "Hermex Router is coming soon. Local Hermex subscriptions are not available yet; connect to a remote Hermes instance for Nous Portal billing.",
                    "logged_in": false,
                    "paid_plan": false,
                    "is_admin": false,
                    "can_change_plan": false,
                    "org_name": null,
                    "org_id": null,
                    "role": null,
                    "context": null,
                    "current": null,
                    "tiers": [],
                    "portal_url": null,
                    "error": null,
                    "usage": null,
                    "plan_usage": null,
                }),
            ),
            Vec::new(),
        )),
        "subscription.preview"
        | "subscription.change"
        | "subscription.resume"
        | "subscription.upgrade" => Ok((
            success_response(
                id,
                json!({
                    "ok": false,
                    "code": "hermex_router_coming_soon",
                    "error": "Hermex Router is coming soon. Local Hermex subscriptions are not available yet; connect to a remote Hermes instance for Nous Portal billing.",
                }),
            ),
            Vec::new(),
        )),
        "billing.charge"
        | "billing.charge_status"
        | "billing.step_up"
        | "billing.auto_reload"
        | "billing.keep_going_on_credits" => Ok((
            success_response(
                id,
                json!({
                    "ok": false,
                    "code": "hermex_router_coming_soon",
                    "error": "Hermex Router is coming soon. Local Hermex billing and credits are not available yet; connect to a remote Hermes instance for Nous Portal billing.",
                }),
            ),
            Vec::new(),
        )),
        "i18n.languages" => Ok((
            success_response(
                id,
                json!({"languages": [{
                    "id": "en",
                    "endonym": "English",
                    "rtl": false,
                    "source": "bundled",
                    "surfaces": ["desktop", "core"],
                }]}),
            ),
            Vec::new(),
        )),
        "i18n.catalog" => {
            let lang = request
                .params
                .as_ref()
                .and_then(|value| value.get("lang"))
                .and_then(Value::as_str)
                .unwrap_or("en");
            let surface = request
                .params
                .as_ref()
                .and_then(|value| value.get("surface"))
                .and_then(Value::as_str)
                .unwrap_or("desktop");
            Ok((
                success_response(
                    id,
                    json!({"lang": lang, "surface": surface, "messages": {}}),
                ),
                Vec::new(),
            ))
        }
        "shared_metrics.status" => Ok((
            success_response(
                id,
                json!({"enabled": false, "send": false, "decided": true, "reask": false}),
            ),
            Vec::new(),
        )),
        "shared_metrics.set" => {
            let enabled = request
                .params
                .as_ref()
                .and_then(|value| value.get("enabled"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let send = request
                .params
                .as_ref()
                .and_then(|value| value.get("send"))
                .and_then(Value::as_bool)
                .unwrap_or(false)
                && enabled;
            Ok((
                success_response(
                    id,
                    json!({"enabled": enabled, "send": send, "decided": true, "reask": false}),
                ),
                Vec::new(),
            ))
        }
        "shared_metrics.update_run"
        | "shared_metrics.slash_command"
        | "shared_metrics.startup_latency" => {
            Ok((success_response(id, json!({"ok": true})), Vec::new()))
        }
        "free_tier.status" => Ok((
            success_response(
                id,
                json!({
                    "has_guest": false,
                    "enabled": false,
                    "available": false,
                    "notice_pending": false,
                    "model": "",
                    "label": "Free tier unavailable",
                    "error": null,
                    "error_code": null,
                    "retryable": false,
                    "retry_after": null,
                    "challenge": null,
                    "nudge_due_in": null,
                    "connector_nudge_due_in": null,
                }),
            ),
            Vec::new(),
        )),
        "free_tier.ack_notice" => Ok((success_response(id, json!({"acked": true})), Vec::new())),
        "free_tier.claim_nudge" => {
            Ok((success_response(id, json!({"claimed": false})), Vec::new()))
        }
        "free_tier.provision" => Ok((
            success_response(
                id,
                json!({
                    "has_guest": false,
                    "enabled": false,
                    "error": "Free tier is not available in this build.",
                    "error_code": "unavailable",
                    "retryable": false,
                    "retry_after": null,
                }),
            ),
            Vec::new(),
        )),
        "free_tier.challenge_result" => {
            Ok((success_response(id, json!({"accepted": false})), Vec::new()))
        }
        "onboarding.state" => {
            let configured = profile_has_provider_config(&state.config.profile_home);
            let snapshot = onboarding_state_snapshot(&state.config.profile_home, configured);
            Ok((success_response(id, snapshot), Vec::new()))
        }
        "onboarding.set_run" => {
            let params = request.params.as_ref();
            let run = params
                .and_then(|value| value.get("run"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let step = params
                .and_then(|value| value.get("step"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            let mark_offered = params
                .and_then(|value| value.get("mark_profile_offered"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let mut marker = read_onboarding_marker(&state.config.profile_home);
            if let Some(object) = marker.as_object_mut() {
                object.insert("started".to_owned(), json!(true));
                object.insert("run".to_owned(), json!(run));
                object.insert("done".to_owned(), json!(!run));
                if let Some(step) = step {
                    object.insert("step".to_owned(), json!(step));
                }
                if mark_offered {
                    object.insert("profile_build_offered".to_owned(), json!(true));
                }
            }
            let _ = std::fs::write(
                onboarding_marker_path(&state.config.profile_home),
                serde_json::to_vec_pretty(&marker).unwrap_or_default(),
            );
            let configured = profile_has_provider_config(&state.config.profile_home);
            let snapshot = onboarding_state_snapshot(&state.config.profile_home, configured);
            Ok((success_response(id, snapshot), Vec::new()))
        }
        "onboarding.start" => Ok((
            success_response(
                id,
                json!({
                    "session_id": "hermex-onboarding",
                    "stored_session_id": "hermex-onboarding",
                    "resumed": false,
                    "run_id": "hermex-onboarding",
                }),
            ),
            Vec::new(),
        )),
        "onboarding.skip" => Ok((success_response(id, json!({"skipped": true})), Vec::new())),
        "setup.runtime_check" => {
            let configured = profile_has_provider_config(&state.config.profile_home);
            let requested = request
                .params
                .as_ref()
                .and_then(|params| params.get("provider"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            let provider = requested
                .clone()
                .unwrap_or_else(|| state.config.profile_id.clone());
            let result = if configured {
                json!({
                    "ok": true,
                    "provider": provider,
                    "model": null,
                    "source": "local",
                    "free_tier_route": false,
                    "profile": state.config.profile_id,
                })
            } else {
                json!({
                    "ok": false,
                    "provider": provider,
                    "model": null,
                    "source": "local",
                    "error": "No inference provider is configured.",
                    "profile": state.config.profile_id,
                })
            };
            Ok((success_response(id, result), Vec::new()))
        }
        "client.hello" => match typed_params::<ClientHelloParams>(&id, request.params) {
            Ok(params) => state.client_hello(id, params, connection),
            Err(error) => Err(error),
        },
        "profiles.list" => match typed_params::<ProfileListParams>(&id, request.params) {
            Ok(params) => state.profiles_list(id, params, connection),
            Err(error) => Err(error),
        },
        "session.create" => match parse_session_create_params(&id, request.params) {
            Ok(params) => state.session_create(id, params, connection),
            Err(error) => Err(error),
        },
        "session.resume" => match typed_params::<SessionResumeParams>(&id, request.params) {
            Ok(params) => state.session_resume(id, params, connection),
            Err(error) => Err(error),
        },
        "session.close" => match typed_params::<SessionCloseParams>(&id, request.params) {
            Ok(params) => state.session_close(id, params, connection),
            Err(error) => Err(error),
        },
        "session.detach" => match typed_params::<SessionDetachParams>(&id, request.params) {
            Ok(params) => state.session_detach(id, params, connection),
            Err(error) => Err(error),
        },
        "session.list" => match typed_params::<SessionListParams>(&id, request.params) {
            Ok(params) => state.session_list(id, params, connection),
            Err(error) => Err(error),
        },
        "session.info" => match typed_params_strict::<SessionInfoParams>(&id, request.params) {
            Ok(params) => state.session_info(id, params, connection),
            Err(error) => Err(error),
        },
        "session.active_list" => {
            match typed_params_strict::<SessionActiveListParams>(&id, request.params) {
                Ok(params) => state.session_active_list(id, params, connection),
                Err(error) => Err(error),
            }
        }
        "session.usage" => match typed_params_strict::<SessionUsageParams>(&id, request.params) {
            Ok(params) => state.session_usage(id, params, connection),
            Err(error) => Err(error),
        },
        "session.title" => match typed_params_strict::<SessionTitleParams>(&id, request.params) {
            Ok(params) => state.session_title(id, params, connection),
            Err(error) => Err(error),
        },
        "session.interrupt" => {
            match typed_params_strict::<SessionInterruptParams>(&id, request.params) {
                Ok(params) => state.session_interrupt(id, params, connection),
                Err(error) => Err(error),
            }
        }
        "session.compress" => {
            match typed_params_strict::<SessionCompressParams>(&id, request.params) {
                Ok(params) => state.session_compress(id, params, connection),
                Err(error) => Err(error),
            }
        }
        "session.steer" => {
            match typed_params_strict::<SessionCorrectionParams>(&id, request.params) {
                Ok(params) => state.session_correction(id, params, connection, false),
                Err(error) => Err(error),
            }
        }
        "session.redirect" => {
            match typed_params_strict::<SessionCorrectionParams>(&id, request.params) {
                Ok(params) => state.session_correction(id, params, connection, true),
                Err(error) => Err(error),
            }
        }
        "session.status" => match typed_params_strict::<SessionStatusParams>(&id, request.params) {
            Ok(params) => state.session_status(id, params, connection),
            Err(error) => Err(error),
        },
        "session.stats" => match typed_params_strict::<SessionStatsParams>(&id, request.params) {
            Ok(params) => state.session_stats(id, params, connection),
            Err(error) => Err(error),
        },
        "session.delete" => match typed_params_strict::<SessionDeleteParams>(&id, request.params) {
            Ok(params) => state.session_delete(id, params, connection),
            Err(error) => Err(error),
        },
        "session.archive" => {
            match typed_params_strict::<SessionArchiveParams>(&id, request.params) {
                Ok(params) => state.session_archive(id, params, connection),
                Err(error) => Err(error),
            }
        }
        // Lifecycle verbs the oracle exposes whose owning subsystem this candidate does not
        // host. Refuse them explicitly so a client can fall back instead of reading -32601 as
        // an unknown method.
        "session.activate" => Err(unsupported_host_response(
            id,
            "session.activate",
            "session_frontend",
        )),
        "session.branch" | "session.branch_whole" => Err(unsupported_host_response(
            id,
            &request.method,
            "session_lineage_store",
        )),
        "session.undo" => Err(unsupported_host_response(
            id,
            "session.undo",
            "session_checkpoint_store",
        )),
        "session.save" => Err(unsupported_host_response(
            id,
            "session.save",
            "session_export",
        )),
        "session.set_hidden" => Err(unsupported_host_response(
            id,
            "session.set_hidden",
            "session_metadata_store",
        )),
        "session.workspace.move" => Err(unsupported_host_response(
            id,
            "session.workspace.move",
            "workspace_store",
        )),
        "session.cwd.set" => Err(unsupported_host_response(
            id,
            "session.cwd.set",
            "live_agent_workspace",
        )),
        "session.most_recent" => Err(method_not_available_response(
            id,
            "session.most_recent",
            "stored_session_index",
        )),
        "session.account_usage" => Err(method_not_available_response(
            id,
            "session.account_usage",
            "billing_account",
        )),
        "session.automation" => Err(method_not_available_response(
            id,
            "session.automation",
            "session_automation",
        )),
        "session.export" => Err(method_not_available_response(
            id,
            "session.export",
            "session_export_store",
        )),
        "session.worktrees" => Err(method_not_available_response(
            id,
            "session.worktrees",
            "worktree_store",
        )),
        "session.control" => Err(method_not_available_response(
            id,
            "session.control",
            "session_control_actions",
        )),
        "message.react" => Err(method_not_available_response(
            id,
            "message.react",
            "message_reactions",
        )),
        "prompt.resolve_unknown" => Err(method_not_available_response(
            id,
            "prompt.resolve_unknown",
            "unknown_turn_recovery",
        )),
        "prompt.steer_queued" => Err(method_not_available_response(
            id,
            "prompt.steer_queued",
            "queued_admission_steering",
        )),
        "prompt.resume_queue" | "prompt.replace_queued" => Err(method_not_available_response(
            id,
            &request.method,
            "prompt_queue",
        )),
        "command.observe" => Err(method_not_available_response(
            id,
            "command.observe",
            "command_hooks",
        )),
        "slash.exec" => match typed_params_strict::<SlashExecParams>(&id, request.params) {
            Ok(params) => state.slash_exec(id, params, connection),
            Err(error) => Err(error),
        },
        "worker.register" | "worker.adopt" | "worker.persist" => Err(unsupported_host_response(
            id,
            &request.method,
            "hosted_worker",
        )),
        "cron.submit" | "cron.recover" | "cron.status" | "cron.cancel" => Err(
            unsupported_host_response(id, &request.method, "hosted_cron_service"),
        ),
        "kanban.run" => Err(unsupported_host_response(id, "kanban.run", "hosted_worker")),
        "groups.list" => match typed_params_strict::<GroupsListParams>(&id, request.params) {
            Ok(params) => state.groups_list(id, params, connection),
            Err(error) => Err(error),
        },
        "groups.capabilities" => {
            match typed_params_strict::<GroupsCapabilitiesParams>(&id, request.params) {
                Ok(params) => state.groups_capabilities(id, params, connection),
                Err(error) => Err(error),
            }
        }
        "approvals.mode" => match typed_params_strict::<ApprovalModeParams>(&id, request.params) {
            Ok(params) => state.approvals_mode(id, params, connection),
            Err(error) => Err(error),
        },
        "skills.changed" => match typed_params_strict::<SkillsChangedParams>(&id, request.params) {
            Ok(params) => state.skills_changed(id, params, connection),
            Err(error) => Err(error),
        },
        "reload.mcp" => match typed_params_strict::<ReloadMcpParams>(&id, request.params) {
            Ok(params) => state.reload_mcp(id, params, connection),
            Err(error) => Err(error),
        },
        "preview.act" => match typed_params_strict::<PreviewActParams>(&id, request.params) {
            Ok(params) => state.preview_act(id, params, connection),
            Err(error) => Err(error),
        },
        "notification.show" => {
            match typed_params_strict::<NotificationShowParams>(&id, request.params) {
                Ok(params) => state.notification_show(id, params, connection),
                Err(error) => Err(error),
            }
        }
        "session.events.since" => {
            match typed_params::<SessionEventsSinceParams>(&id, request.params) {
                Ok(params) => state.session_events_since(id, params, event_watermark, connection),
                Err(error) => Err(error),
            }
        }
        "prompt.submit" => match typed_params::<PromptSubmitParams>(&id, request.params) {
            Ok(params) => state.prompt_submit(id, params, connection, &state_arc),
            Err(error) => Err(error),
        },
        "prompt.background" => match typed_params_strict::<SideAgentParams>(&id, request.params) {
            Ok(params) => state.prompt_side_agent(id, params, connection, &state_arc, false),
            Err(error) => Err(error),
        },
        "prompt.btw" => match typed_params_strict::<SideAgentParams>(&id, request.params) {
            Ok(params) => state.prompt_side_agent(id, params, connection, &state_arc, true),
            Err(error) => Err(error),
        },
        "prompt.receipt" => match typed_params::<PromptReceiptParams>(&id, request.params) {
            Ok(params) => state.prompt_receipt(id, params, connection),
            Err(error) => Err(error),
        },
        "prompt.cancel" => match typed_params::<PromptCancelParams>(&id, request.params) {
            Ok(params) => state.prompt_cancel(id, params, connection),
            Err(error) => Err(error),
        },
        "control.request" => match typed_params::<ControlOpenParams>(&id, request.params) {
            Ok(params) => state.control_open(id, params, connection),
            Err(error) => Err(error),
        },
        "control.list" => match typed_params::<ControlListParams>(&id, request.params) {
            Ok(params) => state.control_list(id, params, connection),
            Err(error) => Err(error),
        },
        "control.status" => match typed_params::<ControlStatusParams>(&id, request.params) {
            Ok(params) => state.control_status(id, params, connection),
            Err(error) => Err(error),
        },
        _ => Err(error_response(
            id,
            -32601,
            &format!(
                "unknown method: {} — not available on this Hermes backend",
                request.method
            ),
            None,
        )),
    };
    state.sync_connection(connection);
    let outcome = match result {
        Ok((response, events)) => DispatchOutcome {
            response: Some(response),
            events,
        },
        Err(response) => DispatchOutcome {
            response: Some(response),
            events: Vec::new(),
        },
    };
    let (level, status) = match outcome.response.as_ref() {
        Some(response) if response.error.is_some() => (crate::logging::LogLevel::Warn, "error"),
        Some(_) => (crate::logging::LogLevel::Debug, "ok"),
        None => (crate::logging::LogLevel::Info, "notification"),
    };
    let correlation = crate::logging::Correlation::new()
        .request(log_request_id)
        .session(log_session_id);
    crate::logging::log_with_correlation(
        &correlation,
        "gateway",
        level,
        &format!("rpc {log_method}"),
        &[
            ("status", serde_json::json!(status)),
            (
                "duration_ms",
                serde_json::json!(log_started.elapsed().as_millis() as u64),
            ),
            (
                "profile",
                serde_json::json!(state.config.profile_id.clone()),
            ),
        ],
    );
    outcome
}

fn client_capabilities_result() -> ClientCapabilitiesResult {
    ClientCapabilitiesResult {
        server_requests: SERVER_REQUEST_METHODS
            .iter()
            .map(|method| (*method).to_owned())
            .collect(),
        declines_not_shown: false,
        canonical_clarify_batch: false,
        client_activity: false,
        client_activity_connection: false,
        project_sessions_paging: false,
        device_bridge: false,
        device_bridge_profiles: false,
        device_bridge_connections: false,
    }
}

impl GatewayState {
    fn register_connection(&mut self, grant: &TicketGrant, outbound: mpsc::Sender<Value>) -> u64 {
        let id = self.next_connection;
        self.next_connection += 1;
        self.connections.insert(
            id,
            ConnectionRecord {
                profile_id: grant.profile_id.clone(),
                subject: grant.subject.clone(),
                attached_sessions: HashSet::new(),
                answers_server_requests: false,
                outbound,
            },
        );
        id
    }

    fn remove_connection(&mut self, id: u64) {
        self.connections.remove(&id);
    }

    fn sync_connection(&mut self, connection: &ConnectionContext) {
        if let Some(record) = self.connections.get_mut(&connection.id) {
            record.attached_sessions = connection.attached_sessions.clone();
            record.answers_server_requests = connection
                .client_capabilities
                .as_ref()
                .is_some_and(|capabilities| capabilities.server_requests);
        }
    }

    /// Pending controls for one session, applying deadline expiry under the control plane's lock.
    /// A closed or missing binding is not an error for replay metadata: it contributes nothing.
    fn open_request_views(&mut self, session_id: &str, now_ms: u64) -> Vec<ControlView> {
        let Some(handle) = self.control_bindings.get(session_id).cloned() else {
            return Vec::new();
        };
        self.controls.list_open(&handle, now_ms).unwrap_or_default()
    }

    fn open_request_entries_for(&mut self, session_id: &str, now_ms: u64) -> Vec<OpenRequestEntry> {
        self.open_request_views(session_id, now_ms)
            .iter()
            .filter_map(open_request_entry)
            .collect()
    }

    /// Deduped union for `client.hello`, oldest first by the control's creation deadline order.
    fn open_request_entries_union(
        &mut self,
        session_ids: &[String],
        now_ms: u64,
    ) -> Vec<OpenRequestEntry> {
        let mut views = Vec::new();
        for session_id in session_ids {
            views.extend(self.open_request_views(session_id, now_ms));
        }
        views.sort_by(|left, right| {
            left.created_at_ms
                .cmp(&right.created_at_ms)
                .then_with(|| left.id.cmp(&right.id))
        });
        let mut seen = HashSet::with_capacity(views.len());
        views
            .iter()
            .filter(|view| seen.insert(view.id.clone()))
            .filter_map(open_request_entry)
            .collect()
    }

    /// Create one control on behalf of the server and enqueue its JSON-RPC request frame on every
    /// attached connection for `subject` that advertised `server_requests`.
    ///
    /// The session must exist and be owned by `subject`; at least one attached answering viewer is
    /// required before anything is stored. If no bounded queue accepts the frame the new control
    /// is cancelled again and the call fails closed.
    fn open_server_control(
        &mut self,
        subject: &str,
        session_id: &str,
        request: ServerControlRequest,
        ttl_ms: Option<u64>,
    ) -> Result<GatewayControlOpened, GatewayControlError> {
        let Some(session) = self.sessions.get(session_id) else {
            return Err(GatewayControlError::NotFound);
        };
        if session.owner_subject != subject {
            return Err(GatewayControlError::Denied);
        }
        let targets = self
            .connections
            .iter()
            .filter(|(_, record)| {
                record.subject == subject
                    && record.profile_id == self.config.profile_id
                    && record.answers_server_requests
                    && record.attached_sessions.contains(session_id)
            })
            .map(|(id, _)| *id)
            .collect::<Vec<_>>();
        if targets.is_empty() {
            return Err(GatewayControlError::NoAttachedViewer);
        }
        let now_ms = unix_timestamp_ms();
        let handle = match self.control_bindings.get(session_id) {
            Some(handle) => handle.clone(),
            None => {
                let handle = self
                    .controls
                    .bind_session(&self.config.profile_id, session_id)?;
                self.control_bindings
                    .insert(session_id.to_owned(), handle.clone());
                handle
            }
        };
        let view = match request {
            ServerControlRequest::Approval(prompt) => self
                .controls
                .request_approval(&handle, prompt, now_ms, ttl_ms),
            ServerControlRequest::Clarify(prompt) => self
                .controls
                .request_clarify(&handle, prompt, now_ms, ttl_ms),
            ServerControlRequest::Secret(prompt) => {
                // The producer seam does not claim vault parity: a vault unlock prompt is only
                // reachable through the existing client-initiated control RPC, never pushed here.
                if prompt.kind == SecretKind::VaultUnlock {
                    return Err(GatewayControlError::InvalidPayload);
                }
                self.controls
                    .request_secret(&handle, prompt, now_ms, ttl_ms)
            }
        }?;
        let frame = view.frame()?;
        let mut delivered = 0;
        for id in targets {
            let Some(record) = self.connections.get(&id) else {
                continue;
            };
            if record.outbound.try_send(frame.clone()).is_ok() {
                delivered += 1;
            }
        }
        if delivered == 0 {
            let _ = self
                .controls
                .cancel(&handle, &view.id, CancelReason::ViewerError, now_ms);
            return Err(GatewayControlError::Unavailable);
        }
        Ok(GatewayControlOpened {
            request_id: view.id,
            session_id: session_id.to_owned(),
            generation: handle.generation(),
            method: view.method,
            delivered,
        })
    }

    /// Bind one interactive tool host to this session's current owner and generations.
    fn interactive_host(
        &mut self,
        subject: &str,
        session_id: &str,
        state: Arc<Mutex<GatewayState>>,
    ) -> Result<InteractiveToolHost, GatewayControlError> {
        self.interactive_host_at_generation_inner(subject, session_id, None, state)
    }

    /// Bind a host only when the session still carries the execution generation the caller
    /// admitted. A newer turn, close, or session removal makes an older worker fail closed.
    fn interactive_host_at_generation(
        &mut self,
        subject: &str,
        session_id: &str,
        execution_generation: u64,
        state: Arc<Mutex<GatewayState>>,
    ) -> Result<InteractiveToolHost, GatewayControlError> {
        self.interactive_host_at_generation_inner(
            subject,
            session_id,
            Some(execution_generation),
            state,
        )
    }

    fn interactive_host_at_generation_inner(
        &mut self,
        subject: &str,
        session_id: &str,
        expected_generation: Option<u64>,
        state: Arc<Mutex<GatewayState>>,
    ) -> Result<InteractiveToolHost, GatewayControlError> {
        // A worker for a session closed while its turn was live binds against the draining
        // tombstone: it must still durably append the input it was admitted for before its
        // cancellation is observed. No client-facing verb can see the tombstone.
        let session = self
            .sessions
            .get(session_id)
            .or_else(|| self.draining_sessions.get(session_id))
            .ok_or(GatewayControlError::NotFound)?;
        if session.owner_subject != subject {
            return Err(GatewayControlError::Denied);
        }
        let execution_generation = session.execution_generation;
        if expected_generation.is_some_and(|expected| expected != execution_generation) {
            return Err(GatewayControlError::SessionClosed);
        }
        let handle = match self.control_bindings.get(session_id) {
            Some(handle) => handle.clone(),
            None => {
                let handle = self
                    .controls
                    .bind_session(&self.config.profile_id, session_id)?;
                self.control_bindings
                    .insert(session_id.to_owned(), handle.clone());
                handle
            }
        };
        let binding = self.turns.bind(
            &self.config.profile_id,
            subject,
            session_id,
            handle.generation(),
            execution_generation,
        )?;
        let opener = Arc::new(GatewayTurnOpener {
            state,
            subject: subject.to_owned(),
            session_id: session_id.to_owned(),
        });
        Ok(InteractiveToolHost::new(
            binding,
            Arc::clone(&self.turns),
            opener,
            Arc::new(crate::tools::redact_display),
        ))
    }

    /// Atomically create one clarify control and register its pending turn before the frame is
    /// queued, so an answer cannot race registration. Called only through the host seam.
    fn open_bound_clarify(
        &mut self,
        binding: &TurnBinding,
        prompt: &ClarifyPrompt,
        timeout: std::time::Duration,
    ) -> Result<PendingTurn, TurnError> {
        if binding.profile() != self.config.profile_id {
            return Err(TurnError::Denied);
        }
        let session = self
            .sessions
            .get(binding.session())
            .ok_or(TurnError::SessionClosed)?;
        if session.owner_subject != binding.subject() {
            return Err(TurnError::Denied);
        }
        if session.execution_generation != binding.execution_generation() {
            return Err(TurnError::SessionClosed);
        }
        let handle = self
            .control_bindings
            .get(binding.session())
            .cloned()
            .ok_or(TurnError::SessionClosed)?;
        if handle.generation() != binding.generation() {
            return Err(TurnError::SessionClosed);
        }
        self.turns.validate(binding)?;
        // A gateway-owned turn is associated with its admission. Once that admission has a
        // terminal claim, no new control may open for it; a host-surface session with no
        // active gateway turn keeps the existing host-seam behavior.
        let pending_admission = match self.sessions.get(binding.session()) {
            Some(session) => match session.active_turn.as_ref() {
                Some(turn) => {
                    if turn.execution_generation != binding.execution_generation() {
                        return Err(TurnError::SessionClosed);
                    }
                    if session.submissions.values().any(|submission| {
                        submission.receipt.admission_id == turn.admission_id
                            && submission.receipt.status == "terminal"
                    }) {
                        return Err(TurnError::Cancelled);
                    }
                    Some(turn.admission_id.clone())
                }
                None => None,
            },
            None => return Err(TurnError::SessionClosed),
        };
        let targets = self
            .connections
            .iter()
            .filter(|(_, record)| {
                record.subject == binding.subject()
                    && record.profile_id == self.config.profile_id
                    && record.answers_server_requests
                    && record.attached_sessions.contains(binding.session())
            })
            .map(|(id, _)| *id)
            .collect::<Vec<_>>();
        if targets.is_empty() {
            return Err(TurnError::Unavailable);
        }
        let now_ms = unix_timestamp_ms();
        let ttl_ms = timeout.as_millis().max(1).min(u64::MAX as u128) as u64;
        let view = self
            .controls
            .request_clarify(&handle, prompt.clone(), now_ms, Some(ttl_ms))?;
        let pending = match self.turns.register(binding, &view.id, timeout) {
            Ok(pending) => pending,
            Err(error) => {
                let _ = self
                    .controls
                    .cancel(&handle, &view.id, CancelReason::ViewerError, now_ms);
                return Err(error);
            }
        };
        let frame = match view.frame() {
            Ok(frame) => frame,
            Err(_) => {
                let _ = self
                    .controls
                    .cancel(&handle, &view.id, CancelReason::ViewerError, now_ms);
                let _ = self
                    .turns
                    .cancel_turn(binding, &view.id, CancelReason::ViewerError);
                return Err(TurnError::Unavailable);
            }
        };
        let mut delivered = 0;
        for id in targets {
            let Some(record) = self.connections.get(&id) else {
                continue;
            };
            if record.outbound.try_send(frame.clone()).is_ok() {
                delivered += 1;
            }
        }
        if delivered == 0 {
            let _ = self
                .controls
                .cancel(&handle, &view.id, CancelReason::ViewerError, now_ms);
            let _ = self
                .turns
                .cancel_turn(binding, &view.id, CancelReason::ViewerError);
            return Err(TurnError::Unavailable);
        }
        if let Some(admission_id) = pending_admission {
            if let Some(session) = self.sessions.get_mut(binding.session()) {
                if let Some(turn) = session.active_turn.as_mut() {
                    if turn.admission_id == admission_id
                        && turn.execution_generation == binding.execution_generation()
                    {
                        turn.pending_controls.insert(view.id.clone());
                    }
                }
            }
        }
        Ok(pending)
    }

    /// Retire one clarify control whose bound turn ended without an answer. This is
    /// best-effort and idempotent: a closed session, a rebound generation, or an already
    /// terminal control leaves nothing to withdraw. It never settles a turn.
    fn withdraw_bound_clarify(
        &mut self,
        binding: &TurnBinding,
        request_id: &str,
        reason: CancelReason,
    ) -> Result<(), TurnError> {
        if binding.profile() != self.config.profile_id {
            return Err(TurnError::Denied);
        }
        let Some(handle) = self.control_bindings.get(binding.session()).cloned() else {
            return Ok(());
        };
        if handle.generation() != binding.generation() {
            return Ok(());
        }
        let result = match self
            .controls
            .cancel(&handle, request_id, reason, unix_timestamp_ms())
        {
            Ok(_) => Ok(()),
            Err(
                ControlError::UnknownRequest
                | ControlError::AlreadySettled
                | ControlError::Expired
                | ControlError::SessionClosed
                | ControlError::Denied,
            ) => Ok(()),
            Err(_) => Err(TurnError::Unavailable),
        };
        self.forget_pending_control(binding, request_id);
        result
    }

    /// Create a pending one-string `secret` control for a bound turn and register its pending
    /// turn before the request frame can be answered. Mirrors [`Self::open_bound_clarify`]:
    /// same profile/owner/generation/admission checks, same attached-viewer delivery.
    fn open_bound_secret(
        &mut self,
        binding: &TurnBinding,
        prompt: &SecretPrompt,
        timeout: std::time::Duration,
    ) -> Result<PendingTurn, TurnError> {
        if binding.profile() != self.config.profile_id {
            return Err(TurnError::Denied);
        }
        let session = self
            .sessions
            .get(binding.session())
            .ok_or(TurnError::SessionClosed)?;
        if session.owner_subject != binding.subject() {
            return Err(TurnError::Denied);
        }
        if session.execution_generation != binding.execution_generation() {
            return Err(TurnError::SessionClosed);
        }
        let handle = self
            .control_bindings
            .get(binding.session())
            .cloned()
            .ok_or(TurnError::SessionClosed)?;
        if handle.generation() != binding.generation() {
            return Err(TurnError::SessionClosed);
        }
        self.turns.validate(binding)?;
        // A gateway-owned turn is associated with its admission. Once that admission has a
        // terminal claim, no new control may open for it.
        let pending_admission = match self.sessions.get(binding.session()) {
            Some(session) => match session.active_turn.as_ref() {
                Some(turn) => {
                    if turn.execution_generation != binding.execution_generation() {
                        return Err(TurnError::SessionClosed);
                    }
                    if session.submissions.values().any(|submission| {
                        submission.receipt.admission_id == turn.admission_id
                            && submission.receipt.status == "terminal"
                    }) {
                        return Err(TurnError::Cancelled);
                    }
                    Some(turn.admission_id.clone())
                }
                None => None,
            },
            None => return Err(TurnError::SessionClosed),
        };
        let targets = self
            .connections
            .iter()
            .filter(|(_, record)| {
                record.subject == binding.subject()
                    && record.profile_id == self.config.profile_id
                    && record.answers_server_requests
                    && record.attached_sessions.contains(binding.session())
            })
            .map(|(id, _)| *id)
            .collect::<Vec<_>>();
        if targets.is_empty() {
            return Err(TurnError::Unavailable);
        }
        let now_ms = unix_timestamp_ms();
        let ttl_ms = timeout.as_millis().max(1).min(u64::MAX as u128) as u64;
        let view = self
            .controls
            .request_secret(&handle, prompt.clone(), now_ms, Some(ttl_ms))?;
        let pending = match self.turns.register(binding, &view.id, timeout) {
            Ok(pending) => pending,
            Err(error) => {
                let _ = self
                    .controls
                    .cancel(&handle, &view.id, CancelReason::ViewerError, now_ms);
                return Err(error);
            }
        };
        let frame = match view.frame() {
            Ok(frame) => frame,
            Err(_) => {
                let _ = self
                    .controls
                    .cancel(&handle, &view.id, CancelReason::ViewerError, now_ms);
                let _ = self
                    .turns
                    .cancel_turn(binding, &view.id, CancelReason::ViewerError);
                return Err(TurnError::Unavailable);
            }
        };
        let mut delivered = 0;
        for id in targets {
            let Some(record) = self.connections.get(&id) else {
                continue;
            };
            if record.outbound.try_send(frame.clone()).is_ok() {
                delivered += 1;
            }
        }
        if delivered == 0 {
            let _ = self
                .controls
                .cancel(&handle, &view.id, CancelReason::ViewerError, now_ms);
            let _ = self
                .turns
                .cancel_turn(binding, &view.id, CancelReason::ViewerError);
            return Err(TurnError::Unavailable);
        }
        if let Some(admission_id) = pending_admission {
            if let Some(session) = self.sessions.get_mut(binding.session()) {
                if let Some(turn) = session.active_turn.as_mut() {
                    if turn.admission_id == admission_id
                        && turn.execution_generation == binding.execution_generation()
                    {
                        turn.pending_controls.insert(view.id.clone());
                    }
                }
            }
        }
        Ok(pending)
    }

    /// Retire one secret control whose bound turn ended without an answer. Best-effort and
    /// idempotent, mirroring [`Self::withdraw_bound_clarify`]; it never settles a turn.
    fn withdraw_bound_secret(
        &mut self,
        binding: &TurnBinding,
        request_id: &str,
        reason: CancelReason,
    ) -> Result<(), TurnError> {
        if binding.profile() != self.config.profile_id {
            return Err(TurnError::Denied);
        }
        let Some(handle) = self.control_bindings.get(binding.session()).cloned() else {
            return Ok(());
        };
        if handle.generation() != binding.generation() {
            return Ok(());
        }
        let result = match self
            .controls
            .cancel(&handle, request_id, reason, unix_timestamp_ms())
        {
            Ok(_) => Ok(()),
            Err(
                ControlError::UnknownRequest
                | ControlError::AlreadySettled
                | ControlError::Expired
                | ControlError::SessionClosed
                | ControlError::Denied,
            ) => Ok(()),
            Err(_) => Err(TurnError::Unavailable),
        };
        self.forget_pending_control(binding, request_id);
        result
    }

    /// Remove a control from its admission's pending set after the control or its parked turn
    /// reached a terminal state. This never changes the control or turn itself.
    fn forget_pending_control(&mut self, binding: &TurnBinding, request_id: &str) {
        let Some(session) = self.sessions.get_mut(binding.session()) else {
            return;
        };
        let Some(turn) = session.active_turn.as_mut() else {
            return;
        };
        if turn.execution_generation == binding.execution_generation() {
            turn.pending_controls.remove(request_id);
        }
    }

    /// True when the frame names a control belonging to a gateway admission whose receipt is
    /// already terminal. Cancellation uses this as an explicit dispatch fence in addition to
    /// invalidating the control itself.
    fn control_admission_is_terminal(&self, session_id: &str, request_id: &str) -> bool {
        let Some(session) = self.sessions.get(session_id) else {
            return true;
        };
        let Some(turn) = session.active_turn.as_ref() else {
            return false;
        };
        if !turn.pending_controls.contains(request_id) {
            return false;
        }
        session.submissions.values().any(|submission| {
            submission.receipt.admission_id == turn.admission_id
                && submission.receipt.status == "terminal"
        })
    }

    /// After a control reaches a terminal state, wake the matching pending turn with the exact
    /// settled outcome. A missing/foreign/stale turn is a no-op; the control answer itself was
    /// already validated by [`ControlPlane::resolve_frame`].
    fn settle_interactive_turn(&mut self, session_id: &str, request_id: &str, now_ms: u64) {
        let Some(handle) = self.control_bindings.get(session_id).cloned() else {
            return;
        };
        let Some(session) = self.sessions.get(session_id) else {
            return;
        };
        let Some(binding) = self.turns.current_binding(
            &self.config.profile_id,
            &session.owner_subject,
            session_id,
            handle.generation(),
            session.execution_generation,
        ) else {
            return;
        };
        let outcome = match self.controls.outcome(&handle, request_id, now_ms) {
            Ok(Some(outcome)) => outcome.clone(),
            _ => return,
        };
        let _ = self.turns.settle(&binding, request_id, outcome);
        self.forget_pending_control(&binding, request_id);
    }

    fn runtime_describe(&self) -> RuntimeDescribeResult {
        RuntimeDescribeResult {
            instance_id: self.config.instance_id.clone(),
            profile_id: self.config.profile_id.clone(),
            authority_epoch: self.authority_epoch,
            capabilities: vec![
                "event-replay-v1".to_owned(),
                "session-client-v1".to_owned(),
                "session-controls-v1".to_owned(),
            ],
            session_create: SessionCreateDescriptor {
                sources: vec!["acp", "cli", "gui", "oneshot", "tool", "tui"]
                    .into_iter()
                    .map(str::to_owned)
                    .collect(),
                parameters: vec![
                    "cwd",
                    "hidden",
                    "model",
                    "project_id",
                    "request_id",
                    "source",
                    "title",
                    "toolsets",
                ]
                .into_iter()
                .map(str::to_owned)
                .collect(),
            },
            skin: Some(SkinPayload {
                name: "default".to_owned(),
                ..SkinPayload::default()
            }),
        }
    }

    fn authorize(
        &self,
        connection: &ConnectionContext,
        id: &JsonRpcId,
        capability: &str,
    ) -> Result<(), JsonRpcResponse> {
        authorize_grant(&self.config, connection, id, capability)
    }

    fn check_profile(
        &self,
        connection: &ConnectionContext,
        requested: Option<&str>,
        id: &JsonRpcId,
    ) -> Result<(), JsonRpcResponse> {
        check_grant_profile(&self.config, connection, requested, id)
    }

    fn check_session_access(
        &self,
        connection: &ConnectionContext,
        session: &SessionRecord,
        id: &JsonRpcId,
    ) -> Result<(), JsonRpcResponse> {
        if session.owner_subject != connection.grant.subject {
            return Err(error_response(
                id.clone(),
                INVALID_PARAMS_CODE,
                "permission_denied",
                Some(json!({"reason": "permission_denied"})),
            ));
        }
        Ok(())
    }

    fn subscription_required(id: JsonRpcId) -> JsonRpcResponse {
        error_response(
            id,
            INVALID_PARAMS_CODE,
            "permission_denied",
            Some(json!({
                "reason": "permission_denied",
                "field": "subscription",
                "detail": "resume required"
            })),
        )
    }

    fn check_requested_profile(
        &self,
        requested: Option<&str>,
        connection: &ConnectionContext,
        id: &JsonRpcId,
    ) -> Result<(), JsonRpcResponse> {
        self.check_profile(connection, requested, id)
    }

    fn latest_source_matches(family: &str, source: &str) -> bool {
        match family {
            "cli" => matches!(source, "cli" | "oneshot"),
            "tui" => source == "tui",
            _ => false,
        }
    }

    fn profiles_list(
        &self,
        id: JsonRpcId,
        params: ProfileListParams,
        connection: &ConnectionContext,
    ) -> Result<(JsonRpcResponse, Vec<GatewayEvent>), JsonRpcResponse> {
        self.authorize(connection, &id, "session:read")?;
        self.check_requested_profile(params.profile.as_deref(), connection, &id)?;
        let last_session = self
            .sessions
            .values()
            .filter(|session| session.owner_subject == connection.grant.subject)
            .max_by_key(|session| session.creation_sequence)
            .map(|session| ProfileSessionPreview {
                id: session.id.clone(),
                title: session.title.clone(),
                preview: session
                    .messages
                    .iter()
                    .find(|message| message.role == "user")
                    .and_then(|message| message.text.clone())
                    .unwrap_or_default(),
                message_count: session.messages.len() as u64,
                ..ProfileSessionPreview::default()
            });
        let result = CanonicalProfilesResult {
            profiles: delta::profile_rows(
                &self.config,
                if params.include_sessions {
                    last_session
                } else {
                    None
                },
            ),
            bot_mode_protocol: true,
            install_id: self.config.instance_id.clone(),
        };
        Ok((success_response(id, result), Vec::new()))
    }

    fn session_create(
        &mut self,
        id: JsonRpcId,
        params: SessionCreateParams,
        connection: &mut ConnectionContext,
    ) -> Result<(JsonRpcResponse, Vec<GatewayEvent>), JsonRpcResponse> {
        self.authorize(connection, &id, "session:create")?;
        self.check_requested_profile(params.profile.as_deref(), connection, &id)?;
        if ![
            "cli", "tui", "gui", "acp", "tool", "oneshot", "desktop", "webapp",
        ]
        .contains(&params.source.as_str())
        {
            return Err(invalid_params(id, "source is not supported"));
        }
        validate_session_reasoning(&id, &params, self.config.provider.as_ref())?;
        // Desktop / canonical session.create may carry provider/model override hints; the gateway
        // uses its configured provider route, so tolerate (ignore) those fields for desktop/webapp
        // sources while keeping the strict rejection for CLI/TUI/GUI callers.
        if params.client_env.is_some()
            || (!matches!(params.source.as_str(), "desktop" | "webapp" | "gui")
                && (params.provider.is_some()
                    || params.base_url.is_some()
                    || params.api_key.is_some()))
        {
            return Err(invalid_params(
                id,
                "provider, base_url, api_key, and client_env are unsupported by this candidate",
            ));
        }
        let client = match params.client.as_ref() {
            Some(client) => {
                if let Some(problem) = canonical_client_problem(client) {
                    return Err(invalid_params(id, format!("client {problem}")));
                }
                Some(normalized_client_identity(client))
            }
            None => None,
        };
        let toolsets = normalize_toolsets(params.toolsets.as_deref())
            .map_err(|detail| invalid_params(id.clone(), detail))?;
        if !toolsets.is_empty() {
            let Some(provider) = self.config.provider.as_ref() else {
                return Err(invalid_params(
                    id,
                    "the requested session capability requires a configured gateway provider route",
                ));
            };
            if params
                .model
                .as_deref()
                .is_some_and(|model| model != provider.model)
            {
                return Err(invalid_params(
                    id,
                    "the session model is owned by the configured gateway provider route",
                ));
            }
        }
        let frozen_params = json!({
            "profile": params.profile.as_deref(),
            "request_id": params.request_id.as_deref(),
            "source": &params.source,
            "cwd": params.cwd.as_deref(),
            "project_id": params.project_id.as_deref(),
            "model": params.model.as_deref(),
            "toolsets": &toolsets,
            "title": params.title.as_deref(),
            "hidden": params.hidden
        });
        if let Some(request_id) = params.request_id.as_deref() {
            if request_id.is_empty() || request_id.len() > 256 {
                return Err(invalid_params(id, "request_id must contain 1-256 bytes"));
            }
            let key = (
                connection.grant.subject.clone(),
                self.config.profile_id.clone(),
                request_id.to_owned(),
            );
            if let Some((original, session_id)) = self.create_requests.get(&key).cloned() {
                if original == frozen_params {
                    let snapshot = self
                        .snapshot(&session_id, false)
                        .map_err(|reason| invalid_params(id.clone(), reason))?;
                    connection.attached_sessions.insert(session_id);
                    return Ok((success_response(id, snapshot), Vec::new()));
                }
                return Err(conflict_response(id, "request_id"));
            }
            if self.sessions.len() >= MAX_SESSIONS {
                return Err(quota_response(id, "maximum session count reached"));
            }
            let session_id = self.create_session(
                &params,
                &connection.grant.subject,
                &toolsets,
                client.clone(),
            );
            self.create_requests
                .insert(key, (frozen_params, session_id.clone()));
            let snapshot = self
                .snapshot(&session_id, false)
                .map_err(|reason| invalid_params(id.clone(), reason))?;
            connection.attached_sessions.insert(session_id);
            return Ok((success_response(id, snapshot), Vec::new()));
        }
        if self.sessions.len() >= MAX_SESSIONS {
            return Err(quota_response(id, "maximum session count reached"));
        }
        let session_id = self.create_session(&params, &connection.grant.subject, &toolsets, client);
        let snapshot = self
            .snapshot(&session_id, false)
            .map_err(|reason| invalid_params(id.clone(), reason))?;
        connection.attached_sessions.insert(session_id);
        Ok((success_response(id, snapshot), Vec::new()))
    }

    fn create_session(
        &mut self,
        params: &SessionCreateParams,
        owner_subject: &str,
        toolsets: &[String],
        client: Option<CanonicalClientIdentity>,
    ) -> String {
        let creation_sequence = self.next_session;
        let session_id = format!("session-{}", creation_sequence);
        self.next_session += 1;
        let durable_session_id = format!("gateway-{}-{}", self.replay_epoch, session_id);
        let title = params.title.clone().unwrap_or_default();
        let model = params
            .model
            .clone()
            .or_else(|| self.default_model_for_profile());
        let provider = params
            .provider
            .clone()
            .or_else(|| self.provider_slug_for_profile());
        let (reasoning_effort, reasoning_effort_wire) = session_reasoning_fields(params);
        let started_at = unix_timestamp();
        let profile_id = self.config.profile_id.clone();
        let stored_title = (!title.trim().is_empty()).then(|| title.clone());
        let stored_model = model.clone().unwrap_or_default();
        let durable_for_store = durable_session_id.clone();
        self.sessions.insert(
            session_id.clone(),
            SessionRecord {
                id: session_id.clone(),
                creation_sequence,
                source: params.source.clone(),
                cwd: params.cwd.clone(),
                workspace: params.project_id.clone(),
                title,
                auto_title_derived: None,
                pending_title_upgrade: None,
                hidden: params.hidden,
                archived: false,
                owner_subject: owner_subject.to_owned(),
                profile_id: profile_id.clone(),
                started_at,
                last_active_at: started_at,
                api_calls: 0,
                model,
                provider: provider.map(|slug| crate::provider::runtime::canonical_provider(&slug)),
                reasoning_effort: reasoning_effort.clone(),
                reasoning_effort_wire: reasoning_effort_wire.clone(),
                service_tier: params.service_tier.clone().unwrap_or_default(),
                fast: params.fast.unwrap_or(false),
                replay_epoch: random_epoch(),
                messages: Vec::new(),
                attached_images: Vec::new(),
                attached_media: Vec::new(),
                events: VecDeque::new(),
                event_bytes: 0,
                submissions: HashMap::new(),
                revision: 1,
                next_sequence: 0,
                execution_generation: 0,
                toolsets: toolsets.to_vec(),
                durable_session_id,
                active_turn: None,
                pending_corrections: Vec::new(),
                cache_miss: None,
                client,
            },
        );
        // Upstream's session.create writes the durable row immediately, so profile rosters and
        // restarted desktops see an empty freshly-created session before its first turn.
        if let Ok(store) = self.open_store() {
            let _ = store.create_session_with_id(
                &durable_for_store,
                &profile_id,
                &stored_model,
                stored_title.as_deref(),
                started_at as i64,
            );
        }
        session_id
    }

    fn session_resume(
        &mut self,
        id: JsonRpcId,
        params: SessionResumeParams,
        connection: &mut ConnectionContext,
    ) -> Result<(JsonRpcResponse, Vec<GatewayEvent>), JsonRpcResponse> {
        self.authorize(connection, &id, "session:read")?;
        self.check_requested_profile(params.profile.as_deref(), connection, &id)?;
        if params.api_key.is_some() {
            return Err(invalid_params(
                id,
                "api_key is unsupported by this candidate",
            ));
        }
        if params
            .latest
            .as_deref()
            .is_some_and(|latest| !matches!(latest, "cli" | "tui"))
        {
            return Err(invalid_params(id, "latest must be cli or tui"));
        }
        let session_id = if !params.session_id.is_empty() {
            params.session_id
        } else {
            self.sessions
                .values()
                .filter(|session| session.owner_subject == connection.grant.subject)
                .filter(|session| {
                    params.latest.as_deref().map_or(true, |family| {
                        Self::latest_source_matches(family, &session.source)
                    }) && params
                        .title
                        .as_deref()
                        .map_or(true, |title| session.title == title)
                        && params.workspace.as_deref().map_or(true, |workspace| {
                            session.workspace.as_deref() == Some(workspace)
                        })
                        && params
                            .source
                            .as_deref()
                            .map_or(true, |source| session.source == source)
                })
                .max_by_key(|session| session.creation_sequence)
                .map(|session| session.id.clone())
                .ok_or_else(|| error_response(id.clone(), INVALID_PARAMS_CODE, "not_found", None))?
        };
        let live_pristine = self.sessions.get(&session_id).is_some_and(|session| {
            session.messages.is_empty() && session.title.is_empty() && session.active_turn.is_none()
        });
        if !self.sessions.contains_key(&session_id) || live_pristine {
            // Desktop sessions survive an app restart in the durable store even though the
            // embedded gateway's live map is process-local. Hydrate a resumable record from the
            // stored transcript so a sidebar click reopens the conversation after restart.
            let stored_session_id = session_id.clone();
            let subject = connection.grant.subject.clone();
            let mut hydrated = false;
            if let Ok(store) = self.open_store() {
                if let Ok(resume) = store.resume(&session_id) {
                    let profile_id = self.config.profile_id.clone();
                    self.insert_hydrated_session(
                        &session_id,
                        &subject,
                        &profile_id,
                        stored_session_id.clone(),
                        resume,
                    );
                    hydrated = true;
                }
            }
            if !hydrated {
                // The sidebar aggregates every profile under this home, and a request can arrive
                // without an explicit profile after another route switched the connection. Look in
                // the sibling profile stores before refusing the resume as not_found.
                let root = gateway_root_path(&self.config);
                let base = ProfileHome {
                    root: root.clone(),
                    home: root.clone(),
                    name: "default".to_owned(),
                };
                let names = crate::profile_lifecycle::list_profiles(&root).unwrap_or_default();
                for name in names {
                    if name == self.config.profile_id {
                        continue;
                    }
                    let Ok(profile) = base.for_name(&name) else {
                        continue;
                    };
                    if !profile.home.is_dir() {
                        continue;
                    }
                    let Ok(store) = SessionStore::open(&profile) else {
                        continue;
                    };
                    if let Ok(resume) = store.resume(&session_id) {
                        self.config.profile_id = profile.name.clone();
                        self.config.profile_home = profile.home.clone();
                        connection.grant.profile_id = profile.name.clone();
                        self.insert_hydrated_session(
                            &session_id,
                            &subject,
                            &profile.name,
                            stored_session_id.clone(),
                            resume,
                        );
                        break;
                    }
                }
            }
        }
        if !self.sessions.contains_key(&session_id) {
            return Err(error_response(id, INVALID_PARAMS_CODE, "not_found", None));
        }
        let session = self
            .sessions
            .get(&session_id)
            .ok_or_else(|| error_response(id.clone(), INVALID_PARAMS_CODE, "not_found", None))?;
        self.check_session_access(connection, session, &id)?;
        let snapshot = self
            .snapshot(&session_id, params.omit_messages)
            .map_err(|reason| invalid_params(id.clone(), reason))?;
        connection.attached_sessions.insert(session_id);
        Ok((success_response(id, snapshot), Vec::new()))
    }

    fn insert_hydrated_session(
        &mut self,
        session_id: &str,
        subject: &str,
        profile_id: &str,
        stored_session_id: String,
        resume: crate::persistence::SessionResume,
    ) {
        let creation_sequence = self.next_session;
        self.next_session += 1;
        let record = SessionRecord {
            id: session_id.to_owned(),
            creation_sequence,
            source: "gui".to_owned(),
            cwd: None,
            workspace: None,
            title: resume.session.title.clone().unwrap_or_default(),
            auto_title_derived: None,
            pending_title_upgrade: None,
            hidden: resume.session.hidden,
            archived: resume.session.archived,
            owner_subject: subject.to_owned(),
            profile_id: profile_id.to_owned(),
            started_at: resume.session.started_at as f64,
            last_active_at: resume.session.last_active_at as f64,
            api_calls: 0,
            model: (!resume.session.model.is_empty()).then(|| resume.session.model.clone()),
            provider: None,
            reasoning_effort: String::new(),
            reasoning_effort_wire: String::new(),
            service_tier: String::new(),
            fast: false,
            replay_epoch: random_epoch(),
            messages: resume
                .messages
                .iter()
                .map(stored_transcript_message)
                .collect(),
            attached_images: Vec::new(),
            attached_media: Vec::new(),
            events: VecDeque::new(),
            event_bytes: 0,
            submissions: HashMap::new(),
            revision: 1,
            next_sequence: 0,
            execution_generation: 0,
            toolsets: Vec::new(),
            durable_session_id: stored_session_id,
            active_turn: None,
            pending_corrections: Vec::new(),
            cache_miss: None,
            client: None,
        };
        self.sessions.insert(session_id.to_owned(), record);
    }

    fn session_close(
        &mut self,
        id: JsonRpcId,
        params: SessionCloseParams,
        connection: &mut ConnectionContext,
    ) -> Result<(JsonRpcResponse, Vec<GatewayEvent>), JsonRpcResponse> {
        self.authorize(connection, &id, "session:control")?;
        self.check_requested_profile(params.profile.as_deref(), connection, &id)?;
        if let Some(reset) = params.reset_to_session_id.as_deref() {
            if reset.trim().is_empty() {
                return Err(invalid_params_field(
                    id,
                    "reset_to_session_id",
                    "reset_to_session_id must name the replacement session",
                ));
            }
            if let Some(old) = self.sessions.get(&params.session_id) {
                let invalid_replacement = reset == params.session_id
                    || self.sessions.get(reset).is_none_or(|replacement| {
                        replacement.owner_subject != old.owner_subject
                            || replacement.owner_subject != connection.grant.subject
                    });
                if invalid_replacement {
                    return Err(invalid_params_field(
                        id,
                        "reset_to_session_id",
                        "reset replacement must be a distinct live session owned by the same client and profile",
                    ));
                }
            }
        }
        if let Some(session) = self.sessions.get(&params.session_id) {
            self.check_session_access(connection, session, &id)?;
        }
        let Some(mut session) = self.sessions.remove(&params.session_id) else {
            connection.attached_sessions.remove(&params.session_id);
            return Ok((
                success_response(
                    id,
                    SessionCloseResult {
                        closed: false,
                        messages: Vec::new(),
                    },
                ),
                Vec::new(),
            ));
        };
        // A pending turn is settled before it disappears from the live set: every admission
        // still queued/started becomes terminal `cancelled`, and the worker is told to stop.
        // The record then moves to the draining map so the worker can still durably append the
        // input it was admitted for (its host binding finds the tombstone); its terminal work is
        // discarded by `finish_gateway_turn`, which retires the tombstone.
        let had_turn = session.active_turn.is_some();
        let active_generation = session
            .active_turn
            .as_ref()
            .map(|turn| turn.execution_generation);
        if let Some(turn) = session.active_turn.as_ref() {
            turn.cancel.cancel();
        }
        for submission in session.submissions.values_mut() {
            if submission.receipt.status != "terminal" {
                submission.receipt.status = "terminal".to_owned();
                submission.receipt.outcome = Some("cancelled".to_owned());
                submission.receipt.execution_generation = active_generation;
            }
        }
        if let Some(handle) = self.control_bindings.remove(&params.session_id) {
            let _ = self.controls.close_session(&handle);
            let _ =
                self.turns
                    .close_session(handle.profile(), handle.session(), handle.generation());
        }
        let text_bytes = session
            .messages
            .iter()
            .filter_map(|message| message.text.as_deref())
            .map(str::len)
            .sum::<usize>();
        self.total_text_bytes = self.total_text_bytes.saturating_sub(text_bytes);
        self.total_event_bytes = self.total_event_bytes.saturating_sub(session.event_bytes);
        self.create_requests
            .retain(|_, (_, session_id)| session_id != &params.session_id);
        connection.attached_sessions.remove(&params.session_id);
        if had_turn {
            if self.draining_sessions.len() >= MAX_DRAINING_SESSIONS {
                if let Some(oldest) = self
                    .draining_sessions
                    .iter()
                    .min_by(|left, right| left.1.started_at.total_cmp(&right.1.started_at))
                    .map(|(id, _)| id.clone())
                {
                    self.draining_sessions.remove(&oldest);
                }
            }
            self.draining_sessions
                .insert(params.session_id.clone(), session);
        }
        Ok((
            success_response(
                id,
                SessionCloseResult {
                    closed: true,
                    messages: Vec::new(),
                },
            ),
            Vec::new(),
        ))
    }

    fn session_detach(
        &self,
        id: JsonRpcId,
        params: SessionDetachParams,
        connection: &mut ConnectionContext,
    ) -> Result<(JsonRpcResponse, Vec<GatewayEvent>), JsonRpcResponse> {
        self.authorize(connection, &id, "session:control")?;
        self.check_profile(connection, None, &id)?;
        if params.session_id.is_empty()
            || params.subscription_id.is_empty()
            || params
                .end_reason
                .as_deref()
                .is_some_and(|reason| !valid_session_end_reason(reason))
        {
            return Err(invalid_params(
                id,
                "session_id, subscription_id, or end_reason is invalid",
            ));
        }
        if let Some(reset) = params.reset_to_session_id.as_deref() {
            if params.end_reason.is_none()
                || reset.trim().is_empty()
                || reset == params.session_id
                || !connection.attached_sessions.contains(reset)
            {
                return Err(invalid_params_field(
                    id,
                    "reset_to_session_id",
                    "reset_to_session_id must name another live session held by this connection and be paired with end_reason",
                ));
            }
        }
        let session = self
            .sessions
            .get(&params.session_id)
            .ok_or_else(|| error_response(id.clone(), INVALID_PARAMS_CODE, "not_found", None))?;
        self.check_session_access(connection, session, &id)?;
        let expected = format!("subscription-{}", params.session_id);
        let detached = params.subscription_id == expected
            && connection.attached_sessions.remove(&params.session_id);
        Ok((
            success_response(
                id,
                SessionDetachResult {
                    session_id: params.session_id,
                    subscription_id: params.subscription_id,
                    detached,
                },
            ),
            Vec::new(),
        ))
    }

    fn prompt_receipt(
        &self,
        id: JsonRpcId,
        params: PromptReceiptParams,
        connection: &ConnectionContext,
    ) -> Result<(JsonRpcResponse, Vec<GatewayEvent>), JsonRpcResponse> {
        self.authorize(connection, &id, "session:read")?;
        self.check_requested_profile(params.profile.as_deref(), connection, &id)?;
        let session = self
            .sessions
            .get(&params.session_id)
            .ok_or_else(|| error_response(id.clone(), INVALID_PARAMS_CODE, "not_found", None))?;
        self.check_session_access(connection, session, &id)?;
        let submission = session
            .submissions
            .values()
            .find(|submission| submission.receipt.admission_id == params.admission_id)
            .ok_or_else(|| error_response(id.clone(), INVALID_PARAMS_CODE, "not_found", None))?;
        let mut receipt = serde_json::to_value(&submission.receipt)
            .map_err(|_| storage_unavailable(id.clone()))?;
        if params.include_result {
            if let Some(text) = submission.result_text.as_deref() {
                receipt["result"] = json!({"text": text});
            }
            if let Some(usage) = submission.usage {
                receipt["usage"] = json!({
                    "prompt_tokens": usage.prompt_tokens,
                    "completion_tokens": usage.completion_tokens,
                    "cached_tokens": usage.cached_tokens,
                    "cache_creation_tokens": usage.cache_creation_tokens,
                    "reasoning_tokens": usage.reasoning_tokens,
                    "cost_usd": usage.cost_usd,
                });
            }
        }
        Ok((success_response(id, receipt), Vec::new()))
    }

    fn prompt_cancel(
        &mut self,
        id: JsonRpcId,
        params: PromptCancelParams,
        connection: &ConnectionContext,
    ) -> Result<(JsonRpcResponse, Vec<GatewayEvent>), JsonRpcResponse> {
        self.authorize(connection, &id, "session:submit")?;
        self.check_requested_profile(params.profile.as_deref(), connection, &id)?;
        let session = self
            .sessions
            .get(&params.session_id)
            .ok_or_else(|| error_response(id.clone(), INVALID_PARAMS_CODE, "not_found", None))?;
        self.check_session_access(connection, session, &id)?;
        let existing = session
            .submissions
            .values()
            .find(|submission| submission.receipt.admission_id == params.admission_id)
            .map(|submission| submission.receipt.clone())
            .ok_or_else(|| error_response(id.clone(), INVALID_PARAMS_CODE, "not_found", None))?;
        if existing.status == "terminal" {
            return Ok((success_response(id, existing), Vec::new()));
        }
        let receipt = self
            .cancel_admission_locked(&params.session_id, &params.admission_id)
            .ok_or_else(|| error_response(id.clone(), INVALID_PARAMS_CODE, "not_found", None))?;
        Ok((success_response(id, receipt), Vec::new()))
    }

    /// First-terminal-claim cancellation shared by `prompt.cancel` and `session.interrupt`.
    /// The caller already authorized and checked ownership; both call sites run under the
    /// gateway lock, so exactly one of this, `finish_gateway_turn`, or the tool-round fence
    /// wins. Returns `None` when no admission receipt matches.
    fn cancel_admission_locked(
        &mut self,
        session_id: &str,
        admission_id: &str,
    ) -> Option<AdmissionStatus> {
        self.claim_admission_locked(session_id, admission_id, "cancelled")
    }

    /// The shared first-terminal-claim path. `outcome` is `cancelled` for a Stop/cancel and
    /// `redirected` when the caller replaced the turn's direction.
    fn claim_admission_locked(
        &mut self,
        session_id: &str,
        admission_id: &str,
        outcome: &'static str,
    ) -> Option<AdmissionStatus> {
        let session = self.sessions.get_mut(session_id)?;
        let owner_subject = session.owner_subject.clone();
        let mut pending_controls = Vec::new();
        let mut execution_generation = None;
        if let Some(turn) = session.active_turn.as_mut() {
            if turn.admission_id == admission_id {
                // Cooperative fast path for the worker; the authoritative fence is the
                // terminal receipt below, checked by the tool-round commit fence under this
                // same gateway-state lock.
                turn.cancel.cancel();
                pending_controls = turn.pending_controls.iter().cloned().collect();
                execution_generation = Some(turn.execution_generation);
            }
        }
        let mut cancelled_receipt = None;
        for submission in session.submissions.values_mut() {
            if submission.receipt.admission_id == admission_id {
                // This write is the first terminal claim. `finish_gateway_turn` and the
                // tool-round commit fence run under the same lock, observe it, and never
                // append a completed turn or a tool round after this point. Every alias of
                // the admission is updated so `prompt.receipt` has one outcome regardless of
                // lookup order.
                submission.receipt.status = "terminal".to_owned();
                submission.receipt.outcome = Some(outcome.to_owned());
                if cancelled_receipt.is_none() {
                    cancelled_receipt = Some(submission.receipt.clone());
                }
            }
        }
        let receipt = cancelled_receipt?;
        // Invalidate the admission's pending controls and parked turns before returning the
        // cancel receipt. A later response frame then fails the control's terminal state and
        // the explicit terminal-admission dispatch check; it cannot settle an answer.
        if !pending_controls.is_empty() {
            let handle = self.control_bindings.get(session_id).cloned();
            let binding = execution_generation.and_then(|generation| {
                let handle = handle.as_ref()?;
                self.turns.current_binding(
                    &self.config.profile_id,
                    &owner_subject,
                    session_id,
                    handle.generation(),
                    generation,
                )
            });
            if let Some(handle) = &handle {
                for request_id in &pending_controls {
                    let _ = self.controls.cancel(
                        handle,
                        request_id,
                        CancelReason::Interrupted,
                        unix_timestamp_ms(),
                    );
                }
            }
            if let Some(binding) = &binding {
                for request_id in &pending_controls {
                    let _ = self
                        .turns
                        .cancel_turn(binding, request_id, CancelReason::Interrupted);
                }
            }
        }
        Some(receipt)
    }

    /// Shared authorization for one session-owned control call. The caller must
    /// hold `session:control`, be attached to the session on this connection, and
    /// own the session subject. Binding is profile-scoped by the gateway config.
    fn control_scope(
        &self,
        connection: &ConnectionContext,
        id: &JsonRpcId,
        profile: Option<&str>,
        session_id: &str,
    ) -> Result<(), JsonRpcResponse> {
        self.authorize(connection, id, "session:control")?;
        self.check_requested_profile(profile, connection, id)?;
        if !connection.attached_sessions.contains(session_id) {
            return Err(error_response(
                id.clone(),
                INVALID_PARAMS_CODE,
                "permission_denied",
                Some(json!({"reason": "permission_denied", "field": "session_id"})),
            ));
        }
        let session = self
            .sessions
            .get(session_id)
            .ok_or_else(|| error_response(id.clone(), INVALID_PARAMS_CODE, "not_found", None))?;
        self.check_session_access(connection, session, id)?;
        Ok(())
    }

    /// Return the current binding generation for this session, minting the first
    /// binding on demand. The handler map is the only source of live handles, so a
    /// closed session's stale generation can never answer or list again.
    fn control_handle(
        &mut self,
        id: &JsonRpcId,
        session_id: &str,
        bind: bool,
    ) -> Result<Option<SessionHandle>, JsonRpcResponse> {
        if let Some(handle) = self.control_bindings.get(session_id) {
            return Ok(Some(handle.clone()));
        }
        if !bind {
            return Ok(None);
        }
        let profile_id = self.config.profile_id.clone();
        let handle = self
            .controls
            .bind_session(&profile_id, session_id)
            .map_err(|error| control_error_response(id.clone(), error))?;
        self.control_bindings
            .insert(session_id.to_owned(), handle.clone());
        Ok(Some(handle))
    }

    fn control_open(
        &mut self,
        id: JsonRpcId,
        params: ControlOpenParams,
        connection: &ConnectionContext,
    ) -> Result<(JsonRpcResponse, Vec<GatewayEvent>), JsonRpcResponse> {
        self.control_scope(
            connection,
            &id,
            params.profile.as_deref(),
            &params.session_id,
        )?;
        let handle = self
            .control_handle(&id, &params.session_id, true)?
            .expect("binding is minted when requested");
        let now_ms = unix_timestamp_ms();
        let view = match params.method.as_str() {
            "approval" => {
                let prompt: ApprovalPrompt = serde_json::from_value(params.prompt).map_err(|_| {
                    invalid_params(id.clone(), "approval prompt is malformed")
                })?;
                self.controls
                    .request_approval(&handle, prompt, now_ms, params.ttl_ms)
                    .map_err(|error| control_error_response(id.clone(), error))?
            }
            "clarify" => {
                let prompt: ClarifyPrompt = serde_json::from_value(params.prompt)
                    .map_err(|_| invalid_params(id.clone(), "clarify prompt is malformed"))?;
                self.controls
                    .request_clarify(&handle, prompt, now_ms, params.ttl_ms)
                    .map_err(|error| control_error_response(id.clone(), error))?
            }
            method @ ("sudo" | "secret" | "vault.unlock_prompt") => {
                let prompt: SecretPrompt = serde_json::from_value(params.prompt)
                    .map_err(|_| invalid_params(id.clone(), "secret prompt is malformed"))?;
                if prompt.kind.method() != method {
                    return Err(invalid_params(
                        id,
                        "secret prompt kind does not match the requested method",
                    ));
                }
                self.controls
                    .request_secret(&handle, prompt, now_ms, params.ttl_ms)
                    .map_err(|error| control_error_response(id.clone(), error))?
            }
            _ => {
                return Err(invalid_params(
                    id,
                    "unsupported control method; expected approval, clarify, sudo, secret, or vault.unlock_prompt",
                ))
            }
        };
        let frame = view
            .frame()
            .map_err(|error| control_error_response(id.clone(), error))?;
        Ok((
            success_response(id, control_view_payload(&view, handle.generation(), frame)),
            Vec::new(),
        ))
    }

    fn control_list(
        &mut self,
        id: JsonRpcId,
        params: ControlListParams,
        connection: &ConnectionContext,
    ) -> Result<(JsonRpcResponse, Vec<GatewayEvent>), JsonRpcResponse> {
        self.control_scope(
            connection,
            &id,
            params.profile.as_deref(),
            &params.session_id,
        )?;
        let handle = self
            .control_handle(&id, &params.session_id, true)?
            .expect("binding is minted when requested");
        if params
            .generation
            .is_some_and(|generation| generation != handle.generation())
        {
            return Err(stale_generation(id));
        }
        let views = self
            .controls
            .list_open(&handle, unix_timestamp_ms())
            .map_err(|error| control_error_response(id.clone(), error))?;
        let mut requests = Vec::with_capacity(views.len());
        for view in &views {
            let frame = view
                .frame()
                .map_err(|error| control_error_response(id.clone(), error))?;
            requests.push(control_view_payload(view, handle.generation(), frame));
        }
        Ok((
            success_response(
                id,
                json!({
                    "session_id": params.session_id,
                    "generation": handle.generation(),
                    "count": requests.len(),
                    "requests": requests,
                }),
            ),
            Vec::new(),
        ))
    }

    fn control_status(
        &mut self,
        id: JsonRpcId,
        params: ControlStatusParams,
        connection: &ConnectionContext,
    ) -> Result<(JsonRpcResponse, Vec<GatewayEvent>), JsonRpcResponse> {
        self.control_scope(
            connection,
            &id,
            params.profile.as_deref(),
            &params.session_id,
        )?;
        let Some(handle) = self.control_handle(&id, &params.session_id, false)? else {
            return Err(control_error_response(id, ControlError::UnknownRequest));
        };
        if params
            .generation
            .is_some_and(|generation| generation != handle.generation())
        {
            return Err(stale_generation(id));
        }
        let view = self
            .controls
            .status(&handle, &params.request_id, unix_timestamp_ms())
            .map_err(|error| control_error_response(id.clone(), error))?;
        let frame = view
            .frame()
            .map_err(|error| control_error_response(id.clone(), error))?;
        Ok((
            success_response(id, control_view_payload(&view, handle.generation(), frame)),
            Vec::new(),
        ))
    }

    fn session_list(
        &self,
        id: JsonRpcId,
        params: SessionListParams,
        connection: &ConnectionContext,
    ) -> Result<(JsonRpcResponse, Vec<GatewayEvent>), JsonRpcResponse> {
        self.authorize(connection, &id, "session:read")?;
        self.check_requested_profile(params.profile.as_deref(), connection, &id)?;
        if params.scope != "live" && params.scope != "stored" {
            return Err(invalid_params(id, "scope is invalid"));
        }
        if !(1..=200).contains(&params.limit) {
            return Err(invalid_params(id, "limit is invalid"));
        }
        let offset = match params.cursor.as_deref() {
            None => 0,
            Some(value) => value
                .parse::<usize>()
                .map_err(|_| invalid_params(id.clone(), "cursor is invalid"))?,
        };
        if params.scope == "stored" {
            let store = self.open_store().map_err(|error| {
                error_response(
                    id.clone(),
                    5006,
                    &format!("stored session listing failed: {error}"),
                    None,
                )
            })?;
            let mut summaries = store.list_filtered(1000, 0, true).map_err(|error| {
                error_response(
                    id.clone(),
                    5006,
                    &format!("stored session listing failed: {error}"),
                    None,
                )
            })?;
            summaries.retain(|summary| !summary.hidden || params.include_hidden);
            summaries.retain(|summary| !summary.archived || params.include_archived);
            if let Some(title) = params.title.as_deref() {
                summaries.retain(|summary| summary.title.as_deref() == Some(title));
            }
            let mut rows = Vec::new();
            for summary in summaries
                .into_iter()
                .skip(offset)
                .take(params.limit as usize + 1)
            {
                let title = summary.title.clone().unwrap_or_default();
                let preview = store
                    .resume(&summary.id)
                    .ok()
                    .and_then(|resume| {
                        resume
                            .messages
                            .into_iter()
                            .find(|message| message.role == "user")
                            .map(|message| message.content)
                    })
                    .map(|text| text.chars().take(500).collect::<String>())
                    .unwrap_or_default();
                if let Some(query) = params.query.as_deref() {
                    let query = query.to_ascii_lowercase();
                    if !title.to_ascii_lowercase().contains(&query)
                        && !preview.to_ascii_lowercase().contains(&query)
                    {
                        continue;
                    }
                }
                let running = self.sessions.values().any(|session| {
                    session.durable_session_id == summary.id && session.active_turn.is_some()
                });
                let mut extra = BTreeMap::new();
                extra.insert("profile".to_owned(), json!(summary.profile));
                extra.insert("preview".to_owned(), json!(preview));
                extra.insert("hidden".to_owned(), json!(summary.hidden));
                extra.insert("archived".to_owned(), json!(summary.archived));
                extra.insert("ended_at".to_owned(), json!(summary.ended_at));
                extra.insert(
                    "last_active".to_owned(),
                    json!(summary.last_active_at as f64),
                );
                rows.push(CanonicalSessionListRow {
                    session_id: summary.id.clone(),
                    id: summary.id.clone(),
                    title: title.clone(),
                    source: Some("tui".to_owned()),
                    message_count: summary.message_count.max(0) as u64,
                    running,
                    model: (!summary.model.is_empty()).then_some(summary.model),
                    resolved_id: Some(summary.id),
                    root_title: Some(title),
                    started_at: Some(summary.started_at as f64),
                    extra,
                });
            }
            let next_cursor = (rows.len() > params.limit as usize)
                .then(|| (offset + params.limit as usize).to_string());
            let sessions = rows.into_iter().take(params.limit as usize).collect();
            return Ok((
                success_response(
                    id,
                    CanonicalListResult {
                        sessions,
                        scope: params.scope,
                        next_cursor,
                    },
                ),
                Vec::new(),
            ));
        }
        let mut matching = self
            .sessions
            .values()
            .filter(|session| session.owner_subject == connection.grant.subject)
            .filter(|session| session.profile_id == self.config.profile_id)
            .filter(|session| !session.hidden || params.include_hidden)
            .filter(|session| !session.archived || params.include_archived)
            .filter(|session| {
                params
                    .title
                    .as_deref()
                    .map_or(true, |title| session.title == title)
            })
            .filter(|session| {
                params.workspace.as_deref().map_or(true, |workspace| {
                    session.workspace.as_deref() == Some(workspace)
                })
            })
            .filter(|session| {
                params.query.as_deref().map_or(true, |query| {
                    let query = query.to_ascii_lowercase();
                    session.title.to_ascii_lowercase().contains(&query)
                        || session.messages.iter().any(|message| {
                            message
                                .text
                                .as_deref()
                                .unwrap_or_default()
                                .to_ascii_lowercase()
                                .contains(&query)
                        })
                })
            })
            .collect::<Vec<_>>();
        matching.sort_by_key(|session| Reverse(session.creation_sequence));
        let sessions = matching
            .into_iter()
            .skip(offset)
            .take(params.limit as usize + 1)
            .map(|session| CanonicalSessionListRow {
                session_id: session.id.clone(),
                id: session.id.clone(),
                title: session.title.clone(),
                source: Some(session.source.clone()),
                message_count: session.messages.len() as u64,
                running: session.active_turn.is_some(),
                model: session.model.clone(),
                resolved_id: Some(session.id.clone()),
                root_title: Some(session.title.clone()),
                started_at: Some(session.started_at),
                extra: BTreeMap::new(),
            })
            .collect::<Vec<_>>();
        let next_cursor = (sessions.len() > params.limit as usize)
            .then(|| (offset + params.limit as usize).to_string());
        let sessions = sessions.into_iter().take(params.limit as usize).collect();
        Ok((
            success_response(
                id,
                CanonicalListResult {
                    sessions,
                    scope: params.scope,
                    next_cursor,
                },
            ),
            Vec::new(),
        ))
    }

    fn profile_home(&self) -> ProfileHome {
        profile_home_from_config(&self.config)
    }

    fn approval_mode_value(&self) -> String {
        // This surface treats an unset approvals.mode as manual (its
        // pre-default-tree contract). Read the explicit user/managed layers so
        // the oracle's default "smart" is only used when someone set it.
        config::load_explicit(&self.profile_home(), false)
            .ok()
            .and_then(|config| {
                config::get(&config, "approvals.mode")
                    .and_then(serde_yaml::Value::as_str)
                    .map(|mode| mode.trim().to_ascii_lowercase())
            })
            .filter(|mode| matches!(mode.as_str(), "manual" | "smart" | "off"))
            .unwrap_or_else(|| "manual".to_owned())
    }

    fn canonical_usage_for(&self, session: &SessionRecord) -> CanonicalUsage {
        let model = session
            .model
            .clone()
            .or_else(|| {
                self.config
                    .provider
                    .as_ref()
                    .map(|provider| provider.model.clone())
            })
            .unwrap_or_default();
        Self::canonical_usage_from_totals(
            model,
            session.api_calls,
            self.session_usage_totals(session),
        )
    }

    fn session_usage_totals(&self, session: &SessionRecord) -> SessionUsageTotals {
        self.open_store()
            .and_then(|store| store.usage(&session.durable_session_id))
            .unwrap_or_default()
    }

    fn canonical_usage_from_totals(
        model: String,
        calls: u64,
        totals: SessionUsageTotals,
    ) -> CanonicalUsage {
        let priced = calls > 0 && totals.unpriced_calls == 0 && totals.priced_calls > 0;
        let cache_hit_pct = (totals.prompt_tokens > 0 && totals.cached_tokens > 0).then(|| {
            totals
                .cached_tokens
                .saturating_mul(100)
                .saturating_add(totals.prompt_tokens / 2)
                .checked_div(totals.prompt_tokens)
                .unwrap_or(0)
                .min(100)
        });
        CanonicalUsage {
            model,
            input: totals.input_tokens,
            output: totals.output_tokens,
            reasoning: totals.reasoning_tokens,
            prompt: totals.prompt_tokens,
            completion: totals.output_tokens,
            total: totals.total_tokens,
            calls,
            cache_hit_pct,
            cache_read: (totals.cached_tokens > 0).then_some(totals.cached_tokens),
            cache_write: (totals.cache_creation_tokens > 0).then_some(totals.cache_creation_tokens),
            cost_usd: priced.then(|| totals.cost_usd.unwrap_or(0.0)),
            // Catalog pricing is an estimate; a metered call without a rate says so instead of
            // reporting a fabricated $0.
            cost_status: Some(if priced { "estimated" } else { "unknown" }.to_owned()),
            pricing_unavailable: (calls > 0 && !priced).then_some(true),
            ..CanonicalUsage::default()
        }
    }

    fn default_model_for_profile(&self) -> Option<String> {
        self.config
            .provider
            .as_ref()
            .map(|provider| provider.model.clone())
            .or_else(|| {
                crate::web_server::configured_provider_route(&self.profile_home())
                    .map(|route| route.model)
            })
    }

    fn provider_slug_for_profile(&self) -> Option<String> {
        self.config
            .provider
            .as_ref()
            .and_then(|provider| provider.provider.clone())
            .or_else(|| {
                crate::web_server::configured_provider_route(&self.profile_home())
                    .map(|route| route.provider)
            })
    }

    fn session_provider(&self, session: &SessionRecord) -> Option<String> {
        session
            .provider
            .clone()
            .or_else(|| self.provider_slug_for_profile())
    }

    fn session_model(&self, session: &SessionRecord) -> Option<String> {
        session
            .model
            .clone()
            .or_else(|| self.default_model_for_profile())
    }

    fn session_policy_extra(&self, session: &SessionRecord) -> BTreeMap<String, Value> {
        let mut extra = BTreeMap::new();
        if let Some(provider) = self.session_provider(session) {
            extra.insert("provider".to_owned(), json!(provider));
        }
        extra.insert(
            "reasoning_effort".to_owned(),
            json!(session.reasoning_effort),
        );
        extra.insert(
            "reasoning_effort_wire".to_owned(),
            json!(session.reasoning_effort_wire),
        );
        extra.insert("service_tier".to_owned(), json!(session.service_tier));
        extra.insert("fast".to_owned(), json!(session.fast));
        extra
    }

    fn session_info_result(&self, session: &SessionRecord) -> CanonicalSessionInfoResult {
        let running = session.active_turn.is_some();
        let extra = self.session_policy_extra(session);
        CanonicalSessionInfoResult {
            source: session.source.clone(),
            model: self.session_model(session),
            lazy: false,
            profile_id: self.config.profile_id.clone(),
            desktop_protocol: GATEWAY_WS_PROTOCOL.to_owned(),
            profile_name: self.config.profile_id.clone(),
            cwd: session.cwd.clone(),
            title: (!session.title.is_empty()).then(|| session.title.clone()),
            archived: Some(session.archived),
            client: session.client.clone(),
            started_at: Some(session.started_at),
            last_active_at: Some(session.last_active_at),
            yolo: Some(false),
            approval_mode: Some(self.approval_mode_value()),
            tool_count: None,
            message_count: session.messages.len() as u64,
            live_message_count: session.messages.len() as u64,
            running,
            turn_started_at: session.active_turn.as_ref().map(|turn| turn.started_at),
            stored_session_id: session.durable_session_id.clone(),
            session_key: session.id.clone(),
            execution_generation: session.execution_generation,
            revision: session.revision,
            replay_epoch: session.replay_epoch.clone(),
            usage: self.canonical_usage_for(session),
            extra,
        }
    }

    fn live_session_status(session: &SessionRecord) -> &'static str {
        match &session.active_turn {
            None => "idle",
            Some(turn) if turn.pending_controls.is_empty() => "working",
            Some(_) => "waiting",
        }
    }

    fn session_info(
        &self,
        id: JsonRpcId,
        params: SessionInfoParams,
        connection: &ConnectionContext,
    ) -> Result<(JsonRpcResponse, Vec<GatewayEvent>), JsonRpcResponse> {
        self.authorize(connection, &id, "session:read")?;
        self.check_requested_profile(params.profile.as_deref(), connection, &id)?;
        let session = self
            .sessions
            .get(&params.session_id)
            .ok_or_else(|| error_response(id.clone(), INVALID_PARAMS_CODE, "not_found", None))?;
        self.check_session_access(connection, session, &id)?;
        Ok((
            success_response(id, self.session_info_result(session)),
            Vec::new(),
        ))
    }

    fn session_active_list(
        &self,
        id: JsonRpcId,
        params: SessionActiveListParams,
        connection: &ConnectionContext,
    ) -> Result<(JsonRpcResponse, Vec<GatewayEvent>), JsonRpcResponse> {
        self.authorize(connection, &id, "session:read")?;
        self.check_requested_profile(params.profile.as_deref(), connection, &id)?;
        let current = params.current_session_id.as_deref().unwrap_or_default();
        let mut matching = self
            .sessions
            .values()
            .filter(|session| session.owner_subject == connection.grant.subject)
            .collect::<Vec<_>>();
        matching.sort_by_key(|session| session.creation_sequence);
        let sessions = matching
            .into_iter()
            .map(|session| SessionActiveItem {
                current: session.id == current,
                id: session.id.clone(),
                last_active: session.last_active_at,
                message_count: session.messages.len() as u64,
                model: session
                    .model
                    .clone()
                    .or_else(|| {
                        self.config
                            .provider
                            .as_ref()
                            .map(|provider| provider.model.clone())
                    })
                    .unwrap_or_default(),
                preview: String::new(),
                session_key: session.id.clone(),
                source: Some(session.source.clone()),
                started_at: session.started_at,
                status: Self::live_session_status(session).to_owned(),
                title: session.title.clone(),
            })
            .collect();
        Ok((
            success_response(id, SessionActiveListResult { sessions }),
            Vec::new(),
        ))
    }

    fn session_usage(
        &self,
        id: JsonRpcId,
        params: SessionUsageParams,
        connection: &ConnectionContext,
    ) -> Result<(JsonRpcResponse, Vec<GatewayEvent>), JsonRpcResponse> {
        self.authorize(connection, &id, "session:read")?;
        self.check_requested_profile(params.profile.as_deref(), connection, &id)?;
        if let Some(session_id) = params.session_id.as_deref() {
            let session = self.sessions.get(session_id).ok_or_else(|| {
                error_response(id.clone(), INVALID_PARAMS_CODE, "not_found", None)
            })?;
            self.check_session_access(connection, session, &id)?;
            let mut usage = self.canonical_usage_for(session);
            usage.calls = session.api_calls;
            return Ok((
                success_response(
                    id,
                    SessionUsageResult {
                        usage,
                        session_id: Some(session_id.to_owned()),
                        sessions: Some(1),
                        message_count: Some(session.messages.len() as u64),
                        user_messages: Some(
                            session
                                .messages
                                .iter()
                                .filter(|message| message.role == "user")
                                .count() as u64,
                        ),
                        assistant_messages: Some(
                            session
                                .messages
                                .iter()
                                .filter(|message| message.role == "assistant")
                                .count() as u64,
                        ),
                        credits_lines: None,
                        credits_usage_window: None,
                        nous_route: None,
                    },
                ),
                Vec::new(),
            ));
        }
        let owned = self
            .sessions
            .values()
            .filter(|session| session.owner_subject == connection.grant.subject)
            .collect::<Vec<_>>();
        let model = self
            .config
            .provider
            .as_ref()
            .map(|provider| provider.model.clone())
            .or_else(|| owned.first().and_then(|session| session.model.clone()))
            .unwrap_or_default();
        let calls = owned.iter().map(|session| session.api_calls).sum();
        let mut totals = SessionUsageTotals::default();
        let mut cost_sum = 0.0;
        for session in &owned {
            let session_totals = self.session_usage_totals(session);
            totals.input_tokens = totals
                .input_tokens
                .saturating_add(session_totals.input_tokens);
            totals.output_tokens = totals
                .output_tokens
                .saturating_add(session_totals.output_tokens);
            totals.prompt_tokens = totals
                .prompt_tokens
                .saturating_add(session_totals.prompt_tokens);
            totals.cached_tokens = totals
                .cached_tokens
                .saturating_add(session_totals.cached_tokens);
            totals.cache_creation_tokens = totals
                .cache_creation_tokens
                .saturating_add(session_totals.cache_creation_tokens);
            totals.reasoning_tokens = totals
                .reasoning_tokens
                .saturating_add(session_totals.reasoning_tokens);
            totals.total_tokens = totals
                .total_tokens
                .saturating_add(session_totals.total_tokens);
            totals.calls = totals.calls.saturating_add(session_totals.calls);
            totals.priced_calls = totals
                .priced_calls
                .saturating_add(session_totals.priced_calls);
            totals.unpriced_calls = totals
                .unpriced_calls
                .saturating_add(session_totals.unpriced_calls);
            cost_sum += session_totals.cost_usd.unwrap_or(0.0);
        }
        totals.cost_usd =
            (totals.unpriced_calls == 0 && totals.priced_calls > 0).then_some(cost_sum);
        let usage = Self::canonical_usage_from_totals(model, calls, totals);
        let message_count = owned
            .iter()
            .map(|session| session.messages.len() as u64)
            .sum();
        let user_messages = owned
            .iter()
            .flat_map(|session| session.messages.iter())
            .filter(|message| message.role == "user")
            .count() as u64;
        let assistant_messages = owned
            .iter()
            .flat_map(|session| session.messages.iter())
            .filter(|message| message.role == "assistant")
            .count() as u64;
        Ok((
            success_response(
                id,
                SessionUsageResult {
                    usage,
                    session_id: None,
                    sessions: Some(owned.len() as u64),
                    message_count: Some(message_count),
                    user_messages: Some(user_messages),
                    assistant_messages: Some(assistant_messages),
                    credits_lines: None,
                    credits_usage_window: None,
                    nous_route: None,
                },
            ),
            Vec::new(),
        ))
    }

    fn session_title(
        &mut self,
        id: JsonRpcId,
        params: SessionTitleParams,
        connection: &ConnectionContext,
    ) -> Result<(JsonRpcResponse, Vec<GatewayEvent>), JsonRpcResponse> {
        let setting = params.title.is_some();
        self.authorize(
            connection,
            &id,
            if setting {
                "session:control"
            } else {
                "session:read"
            },
        )?;
        self.check_requested_profile(params.profile.as_deref(), connection, &id)?;
        let session = self
            .sessions
            .get(&params.session_id)
            .ok_or_else(|| error_response(id.clone(), INVALID_PARAMS_CODE, "not_found", None))?;
        self.check_session_access(connection, session, &id)?;
        let Some(raw_title) = params.title.as_deref() else {
            return Ok((
                success_response(
                    id,
                    SessionTitleResult {
                        title: session.title.clone(),
                        session_key: Some(session.id.clone()),
                        pending: None,
                    },
                ),
                Vec::new(),
            ));
        };
        let title = normalize_session_title(raw_title)
            .map_err(|detail| invalid_params_field(id.clone(), "title", &detail))?;
        let durable_session_id = session.durable_session_id.clone();
        let profile = self.config.profile_id.clone();
        let model = session
            .model
            .clone()
            .or_else(|| {
                self.config
                    .provider
                    .as_ref()
                    .map(|provider| provider.model.clone())
            })
            .unwrap_or_default();
        let started_at = session.started_at as i64;
        let store = SessionStore::open(&self.profile_home())
            .map_err(|_| storage_unavailable(id.clone()))?;
        let existing = store
            .get(&durable_session_id)
            .map_err(|_| storage_unavailable(id.clone()))?;
        let pending = match existing {
            None => {
                store
                    .create_session_with_id(
                        &durable_session_id,
                        &profile,
                        &model,
                        Some(title.as_str()),
                        started_at,
                    )
                    .map_err(|error| match error {
                        AppError::InvalidInput(detail) => {
                            invalid_params_field(id.clone(), "title", &detail)
                        }
                        _ => storage_unavailable(id.clone()),
                    })?;
                false
            }
            Some(row) if row.title.as_deref() == Some(title.as_str()) => false,
            Some(_) => {
                store
                    .set_title(&durable_session_id, Some(title.as_str()))
                    .map_err(|error| match error {
                        AppError::InvalidInput(detail) => {
                            invalid_params_field(id.clone(), "title", &detail)
                        }
                        _ => storage_unavailable(id.clone()),
                    })?;
                false
            }
        };
        let session = self
            .sessions
            .get_mut(&params.session_id)
            .ok_or_else(|| error_response(id.clone(), INVALID_PARAMS_CODE, "not_found", None))?;
        session.title = title.clone();
        session.auto_title_derived = None;
        session.last_active_at = unix_timestamp();
        session.revision += 1;
        let info = self
            .sessions
            .get(&params.session_id)
            .map(|session| self.session_info_result(session))
            .and_then(|info| serde_json::to_value(info).ok());
        if let Some(info) = info {
            self.emit_session_event(&params.session_id, "session.info", info, None);
        }
        Ok((
            success_response(
                id,
                SessionTitleResult {
                    title,
                    session_key: Some(params.session_id),
                    pending: Some(pending),
                },
            ),
            Vec::new(),
        ))
    }

    fn session_interrupt(
        &mut self,
        id: JsonRpcId,
        params: SessionInterruptParams,
        connection: &ConnectionContext,
    ) -> Result<(JsonRpcResponse, Vec<GatewayEvent>), JsonRpcResponse> {
        self.authorize(connection, &id, "session:control")?;
        self.check_requested_profile(params.profile.as_deref(), connection, &id)?;
        let session = self
            .sessions
            .get(&params.session_id)
            .ok_or_else(|| error_response(id.clone(), INVALID_PARAMS_CODE, "not_found", None))?;
        self.check_session_access(connection, session, &id)?;
        if params.resume == Some(true) {
            return Err(method_not_available_response(
                id,
                "session.interrupt",
                "paused_turn_resume",
            ));
        }
        if params
            .expected_hosted_task_id
            .as_deref()
            .is_some_and(|task| !task.is_empty())
        {
            return Err(method_not_available_response(
                id,
                "session.interrupt",
                "hosted_task_interrupt",
            ));
        }
        let active = session
            .active_turn
            .as_ref()
            .map(|turn| (turn.admission_id.clone(), turn.execution_generation));
        let Some((admission_id, execution_generation)) = active else {
            return Ok((
                success_response(
                    id,
                    SessionInterruptResult {
                        status: "not_interrupted".to_owned(),
                        interrupted: Some(false),
                        turn_isolation: None,
                    },
                ),
                Vec::new(),
            ));
        };
        if params
            .execution_generation
            .is_some_and(|generation| generation != execution_generation)
        {
            return Err(stale_generation(id));
        }
        let already_terminal = self
            .sessions
            .get(&params.session_id)
            .is_some_and(|session| {
                session.submissions.values().any(|submission| {
                    submission.receipt.admission_id == admission_id
                        && submission.receipt.status == "terminal"
                })
            });
        if already_terminal {
            return Ok((
                success_response(
                    id,
                    SessionInterruptResult {
                        status: "not_interrupted".to_owned(),
                        interrupted: Some(false),
                        turn_isolation: None,
                    },
                ),
                Vec::new(),
            ));
        }
        let interrupted = self
            .cancel_admission_locked(&params.session_id, &admission_id)
            .is_some();
        if interrupted {
            if let Some(session) = self.sessions.get_mut(&params.session_id) {
                session.last_active_at = unix_timestamp();
            }
        }
        Ok((
            success_response(
                id,
                SessionInterruptResult {
                    status: if interrupted {
                        "interrupted".to_owned()
                    } else {
                        "not_interrupted".to_owned()
                    },
                    interrupted: Some(interrupted),
                    turn_isolation: None,
                },
            ),
            Vec::new(),
        ))
    }

    /// `session.steer` and `session.redirect`. The text is accepted against one exact
    /// execution generation; it runs as the immediate follow-up turn because the provider
    /// loop has no mid-turn injection seam. `missed_steer` cannot occur: text is never dropped.
    fn session_correction(
        &mut self,
        id: JsonRpcId,
        params: SessionCorrectionParams,
        connection: &ConnectionContext,
        redirect: bool,
    ) -> Result<(JsonRpcResponse, Vec<GatewayEvent>), JsonRpcResponse> {
        self.authorize(connection, &id, "session:control")?;
        self.check_requested_profile(params.profile.as_deref(), connection, &id)?;
        if redirect && params.attachments.is_some() {
            return Err(invalid_params_field(
                id,
                "attachments",
                "attachments are only accepted by session.steer",
            ));
        }
        let raw_text = params.text.trim();
        let has_attachments = params
            .attachments
            .as_ref()
            .is_some_and(|attachments| !attachments.is_empty());
        if raw_text.is_empty() && !has_attachments {
            return Err(invalid_params_field(id, "text", "text must not be empty"));
        }
        if raw_text.len() > MAX_SESSION_TEXT_BYTES {
            return Err(quota_response(
                id,
                "correction text exceeds the session text quota",
            ));
        }
        let session = self
            .sessions
            .get(&params.session_id)
            .ok_or_else(|| error_response(id.clone(), INVALID_PARAMS_CODE, "not_found", None))?;
        self.check_session_access(connection, session, &id)?;
        let active = session
            .active_turn
            .as_ref()
            .map(|turn| (turn.admission_id.clone(), turn.execution_generation));
        let Some((admission_id, execution_generation)) = active else {
            return Ok((
                success_response(
                    id,
                    SessionCorrectionResult {
                        status: "rejected".to_owned(),
                        text: params.text,
                        execution_generation: params.execution_generation,
                        authority_epoch: self.authority_epoch,
                        delivered: Some(false),
                    },
                ),
                Vec::new(),
            ));
        };
        if params.execution_generation != execution_generation {
            return Err(stale_generation(id));
        }
        let resolved = validate_attachments(&self.profile_home(), params.attachments.as_deref())
            .map_err(|detail| invalid_params_field(id.clone(), "attachments", &detail))?;
        let delivered_text = attachment_delivery_text(raw_text, &resolved);
        if delivered_text.len() > MAX_SESSION_TEXT_BYTES {
            return Err(quota_response(
                id,
                "correction text exceeds the session text quota",
            ));
        }
        if session.pending_corrections.len() >= MAX_PENDING_CORRECTIONS {
            return Err(quota_response(
                id,
                "maximum pending corrections reached for this turn",
            ));
        }
        if redirect {
            if self
                .claim_admission_locked(&params.session_id, &admission_id, "redirected")
                .is_none()
            {
                return Ok((
                    success_response(
                        id,
                        SessionCorrectionResult {
                            status: "rejected".to_owned(),
                            text: params.text,
                            execution_generation,
                            authority_epoch: self.authority_epoch,
                            delivered: Some(false),
                        },
                    ),
                    Vec::new(),
                ));
            }
        }
        {
            let session = self.sessions.get_mut(&params.session_id).ok_or_else(|| {
                error_response(id.clone(), INVALID_PARAMS_CODE, "not_found", None)
            })?;
            if session.pending_corrections.len() >= MAX_PENDING_CORRECTIONS {
                return Err(quota_response(
                    id,
                    "maximum pending corrections reached for this turn",
                ));
            }
            session.pending_corrections.push(TurnCorrection {
                text: delivered_text,
                redirect,
            });
            session.last_active_at = unix_timestamp();
        }
        Ok((
            success_response(
                id,
                SessionCorrectionResult {
                    status: if redirect { "redirected" } else { "queued" }.to_owned(),
                    // The ACK echoes the caller's original text (`steer_media_text` runs only on
                    // the delivered turn, matching the oracle's busy-controls contract).
                    text: raw_text.to_owned(),
                    execution_generation,
                    authority_epoch: self.authority_epoch,
                    delivered: None,
                },
            ),
            Vec::new(),
        ))
    }

    fn session_status(
        &self,
        id: JsonRpcId,
        params: SessionStatusParams,
        connection: &ConnectionContext,
    ) -> Result<(JsonRpcResponse, Vec<GatewayEvent>), JsonRpcResponse> {
        self.authorize(connection, &id, "session:read")?;
        self.check_requested_profile(params.profile.as_deref(), connection, &id)?;
        let session = self
            .sessions
            .get(&params.session_id)
            .ok_or_else(|| error_response(id.clone(), INVALID_PARAMS_CODE, "not_found", None))?;
        self.check_session_access(connection, session, &id)?;
        Ok((
            success_response(
                id,
                SessionStatusResult {
                    output: self.session_status_output(session),
                },
            ),
            Vec::new(),
        ))
    }

    fn session_status_output(&self, session: &SessionRecord) -> String {
        let totals = self.session_usage_totals(session);
        let started = chrono::DateTime::<chrono::Utc>::from_timestamp(session.started_at as i64, 0)
            .map(|value| value.format("%Y-%m-%d %H:%M:%S UTC").to_string())
            .unwrap_or_else(|| session.started_at.to_string());
        let last_active =
            chrono::DateTime::<chrono::Utc>::from_timestamp(session.last_active_at as i64, 0)
                .map(|value| value.format("%Y-%m-%d %H:%M:%S UTC").to_string())
                .unwrap_or_else(|| session.last_active_at.to_string());
        [
            "Hermes TUI Status".to_owned(),
            String::new(),
            format!("session_id: {}", session.id),
            format!("profile: {}", self.config.profile_id),
            format!("path: {}", self.config.profile_home.display()),
            format!(
                "title: {}",
                if session.title.is_empty() {
                    "(untitled)"
                } else {
                    session.title.as_str()
                }
            ),
            format!(
                "model: {}",
                session
                    .model
                    .as_deref()
                    .or_else(|| self
                        .config
                        .provider
                        .as_ref()
                        .map(|provider| provider.model.as_str()))
                    .unwrap_or("(none)")
            ),
            format!("created: {started}"),
            format!("last_activity: {last_active}"),
            format!("tokens: {}", totals.total_tokens),
            format!(
                "agent_running: {}",
                if session.active_turn.is_some() {
                    "yes"
                } else {
                    "no"
                }
            ),
        ]
        .join("\n")
    }

    /// TUI `/context` (`gateway/session_tui_reads.py::_context` and Main's
    /// `_format_live_context_output`): live transcript counts in the fixed role order, the
    /// resolved model, and the provider line. This gateway hosts no resident agent or context
    /// compressor, so breakdown and usage lines are omitted rather than fabricated.
    fn session_context_output(&self, session: &SessionRecord) -> String {
        const ROLES: [&str; 4] = ["user", "assistant", "tool", "system"];
        let counts = ROLES.map(|role| {
            session
                .messages
                .iter()
                .filter(|message| message.role == role)
                .count()
        });
        let mut lines = vec![
            if session.messages.is_empty() {
                "Conversation is empty (no messages yet).".to_owned()
            } else {
                format!("Conversation: {} messages", session.messages.len())
            },
            format!(
                "  {}",
                ROLES
                    .iter()
                    .zip(counts)
                    .map(|(role, count)| format!("{role}: {count}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        ];
        if let Some(model) = session
            .model
            .as_deref()
            .or_else(|| {
                self.config
                    .provider
                    .as_ref()
                    .map(|provider| provider.model.as_str())
            })
            .filter(|model| !model.is_empty())
        {
            lines.push(format!("Model: {model}"));
        }
        lines.push("Provider: auto".to_owned());
        if let Some(line) = crate::prompt_cache_miss::render_miss_line(session.cache_miss.as_ref())
        {
            lines.push(line);
        }
        lines.join("\n")
    }

    /// TUI `/model` with no argument (`tui_gateway/methods_slash.py::_format_live_model_output`):
    /// report the resolved route model and its provider label. `/model <name>` mutates the live
    /// route, which this gateway cannot do, so the argument form stays with the slash worker.
    fn session_model_output(&self, session: &SessionRecord) -> String {
        let model = session
            .model
            .as_deref()
            .or_else(|| {
                self.config
                    .provider
                    .as_ref()
                    .map(|provider| provider.model.as_str())
            })
            .filter(|model| !model.is_empty());
        let Some(model) = model else {
            return "Current model: (unknown)".to_owned();
        };
        match self.config.provider.as_ref() {
            Some(provider) => format!("Current model: {model} ({})", provider.route().provider),
            None => format!("Current model: {model}"),
        }
    }

    /// TUI `/usage` (`tui_gateway/methods_slash.py::_format_live_usage_tokens`): the session's
    /// durable token ledger, call count, message count and resolved model. This gateway hosts no
    /// resident agent or context compressor, so account blocks and context/cost lines are omitted
    /// rather than fabricated.
    fn session_usage_output(&self, session: &SessionRecord) -> String {
        let totals = self.session_usage_totals(session);
        if session.messages.is_empty()
            && session.api_calls == 0
            && totals == SessionUsageTotals::default()
        {
            return "(._.) No active agent -- send a message first.".to_owned();
        }
        let n = |value: u64| -> String {
            let digits = value.to_string();
            let mut formatted = String::with_capacity(digits.len() + digits.len() / 3);
            for (index, digit) in digits.chars().enumerate() {
                if index > 0 && (digits.len() - index) % 3 == 0 {
                    formatted.push(',');
                }
                formatted.push(digit);
            }
            formatted
        };
        let mut rows: Vec<(&str, String)> = vec![
            ("Input tokens:", n(totals.input_tokens)),
            ("Output tokens:", n(totals.output_tokens)),
        ];
        if totals.reasoning_tokens > 0 {
            rows.push(("Reasoning tokens:", n(totals.reasoning_tokens)));
        }
        rows.extend([
            ("Prompt tokens:", n(totals.prompt_tokens)),
            ("Completion tokens:", n(totals.output_tokens)),
            ("Total tokens:", n(totals.total_tokens)),
            ("API calls:", n(session.api_calls)),
            ("Messages:", n(session.messages.len() as u64)),
            ("Compressions:", n(0)),
        ]);
        let model = session
            .model
            .as_deref()
            .or_else(|| {
                self.config
                    .provider
                    .as_ref()
                    .map(|provider| provider.model.as_str())
            })
            .filter(|model| !model.is_empty())
            .unwrap_or("(unknown)");
        let mut lines = vec![
            "Session Token Usage".to_owned(),
            "────────────────────────────────────────".to_owned(),
            format!("Model: {model}"),
        ];
        lines.extend(
            rows.into_iter()
                .map(|(label, value)| format!("{label:<30}{value}")),
        );
        if let Some(line) = crate::prompt_cache_miss::render_miss_line(session.cache_miss.as_ref())
        {
            lines.push(line);
        }
        lines.join("\n")
    }

    /// `slash.exec`: live-owned slash commands answer from gateway state. Mirrors the oracle's
    /// session admission (`gateway/session_commands.py::execute_command`): every command requires
    /// `session:read`, the requested profile, an existing session and session ownership. Commands
    /// that need the CLI slash worker stay explicitly unavailable; nothing is faked.
    fn slash_exec(
        &self,
        id: JsonRpcId,
        params: SlashExecParams,
        connection: &ConnectionContext,
    ) -> Result<(JsonRpcResponse, Vec<GatewayEvent>), JsonRpcResponse> {
        self.authorize(connection, &id, "session:read")?;
        self.check_requested_profile(params.profile.as_deref(), connection, &id)?;
        let session = self
            .sessions
            .get(&params.session_id)
            .ok_or_else(|| error_response(id.clone(), INVALID_PARAMS_CODE, "not_found", None))?;
        self.check_session_access(connection, session, &id)?;
        let command = params.command.trim();
        let body = command.strip_prefix('/').unwrap_or(command).trim_start();
        let mut parts = body.splitn(2, char::is_whitespace);
        let name = parts.next().unwrap_or_default().to_ascii_lowercase();
        let arg = parts.next().unwrap_or_default().trim();
        if name.is_empty() {
            return Err(invalid_params_field(
                id,
                "command",
                "command must not be empty",
            ));
        }
        if params.attachments.is_some() {
            return Err(invalid_params_field(
                id,
                "attachments",
                &format!("/{name} does not take attachments"),
            ));
        }
        match name.as_str() {
            "status" => Ok((
                success_response(id, json!({"output": self.session_status_output(session)})),
                Vec::new(),
            )),
            "context" => Ok((
                success_response(id, json!({"output": self.session_context_output(session)})),
                Vec::new(),
            )),
            "usage" => Ok((
                success_response(id, json!({"output": self.session_usage_output(session)})),
                Vec::new(),
            )),
            "model" if arg.is_empty() => Ok((
                success_response(id, json!({"output": self.session_model_output(session)})),
                Vec::new(),
            )),
            _ => Err(method_not_available_response(
                id,
                "slash.exec",
                "slash_command_worker",
            )),
        }
    }

    fn session_stats(
        &self,
        id: JsonRpcId,
        params: SessionStatsParams,
        connection: &ConnectionContext,
    ) -> Result<(JsonRpcResponse, Vec<GatewayEvent>), JsonRpcResponse> {
        self.authorize(connection, &id, "session:read")?;
        self.check_requested_profile(params.profile.as_deref(), connection, &id)?;
        let session = self
            .sessions
            .get(&params.session_id)
            .ok_or_else(|| error_response(id.clone(), INVALID_PARAMS_CODE, "not_found", None))?;
        self.check_session_access(connection, session, &id)?;
        let totals = self.session_usage_totals(session);
        let model = session
            .model
            .clone()
            .or_else(|| {
                self.config
                    .provider
                    .as_ref()
                    .map(|provider| provider.model.clone())
            })
            .unwrap_or_default();
        Ok((
            success_response(
                id,
                SessionStatsResult {
                    input_tokens: totals.input_tokens,
                    output_tokens: totals.output_tokens,
                    cache_read_tokens: totals.cached_tokens,
                    cache_write_tokens: totals.cache_creation_tokens,
                    prompt_tokens: totals.prompt_tokens,
                    completion_tokens: totals.output_tokens,
                    total_tokens: totals.total_tokens,
                    reasoning_tokens: totals.reasoning_tokens,
                    api_calls: session.api_calls.max(totals.calls),
                    last_prompt_tokens: 0,
                    context_tokens: 0,
                    context_length: None,
                    config_context_length: None,
                    context_source: None,
                    compression_count: 0,
                    avg_latency_s: None,
                    tokens_per_s: None,
                    last_turn_tokens: 0,
                    rate_limit: None,
                    active_subagents: 0,
                    model,
                    provider: self
                        .config
                        .provider
                        .as_ref()
                        .map(|_| "openai".to_owned())
                        .unwrap_or_default(),
                    fallback_model: None,
                    plan_gauge: None,
                    prompt_cache_warm_until: None,
                    prompt_cache_miss: session.cache_miss.clone(),
                },
            ),
            Vec::new(),
        ))
    }

    fn session_delete(
        &self,
        id: JsonRpcId,
        params: SessionDeleteParams,
        connection: &ConnectionContext,
    ) -> Result<(JsonRpcResponse, Vec<GatewayEvent>), JsonRpcResponse> {
        self.authorize(connection, &id, "session:control")?;
        self.check_requested_profile(params.profile.as_deref(), connection, &id)?;
        if self.sessions.contains_key(&params.session_id) {
            return Err(error_response(
                id,
                INVALID_PARAMS_CODE,
                "cannot delete an active session",
                Some(json!({"reason": "session_delete_active"})),
            ));
        }
        let home = self.profile_home();
        if !state_db_exists(&home) {
            return Err(error_response(id, INVALID_PARAMS_CODE, "not_found", None));
        }
        let store = SessionStore::open(&home).map_err(|_| storage_unavailable(id.clone()))?;
        match store.delete_session(&params.session_id) {
            Ok(true) => Ok((
                success_response(
                    id,
                    SessionDeleteResult {
                        deleted: params.session_id,
                    },
                ),
                Vec::new(),
            )),
            Ok(false) => Err(error_response(id, INVALID_PARAMS_CODE, "not_found", None)),
            Err(_) => Err(storage_unavailable(id)),
        }
    }

    fn session_archive(
        &mut self,
        id: JsonRpcId,
        params: SessionArchiveParams,
        connection: &ConnectionContext,
    ) -> Result<(JsonRpcResponse, Vec<GatewayEvent>), JsonRpcResponse> {
        self.authorize(connection, &id, "session:control")?;
        self.check_requested_profile(params.profile.as_deref(), connection, &id)?;
        let archived = params.archived.unwrap_or(true);
        let target = params
            .session_id
            .as_deref()
            .or(params.session_key.as_deref())
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                invalid_params_field(id.clone(), "session_id", "session_id is required")
            })?
            .to_owned();
        let live = self.sessions.contains_key(&target);
        if live {
            {
                let session = self.sessions.get(&target).ok_or_else(|| {
                    error_response(id.clone(), INVALID_PARAMS_CODE, "not_found", None)
                })?;
                self.check_session_access(connection, session, &id)?;
            }
            let session = self.sessions.get_mut(&target).ok_or_else(|| {
                error_response(id.clone(), INVALID_PARAMS_CODE, "not_found", None)
            })?;
            session.archived = archived;
            session.revision += 1;
            session.last_active_at = unix_timestamp();
            let info = self
                .sessions
                .get(&target)
                .map(|session| self.session_info_result(session))
                .and_then(|info| serde_json::to_value(info).ok());
            if let Some(info) = info {
                self.emit_session_event(&target, "session.info", info, None);
            }
            return Ok((
                success_response(
                    id,
                    SessionArchiveResult {
                        archived,
                        session_key: target,
                    },
                ),
                Vec::new(),
            ));
        }
        let home = self.profile_home();
        if !state_db_exists(&home) {
            return Err(error_response(id, INVALID_PARAMS_CODE, "not_found", None));
        }
        let store = SessionStore::open(&home).map_err(|_| storage_unavailable(id.clone()))?;
        match store.set_archived(&target, archived) {
            Ok(true) => Ok((
                success_response(
                    id,
                    SessionArchiveResult {
                        archived,
                        session_key: target,
                    },
                ),
                Vec::new(),
            )),
            Ok(false) => Err(error_response(id, INVALID_PARAMS_CODE, "not_found", None)),
            Err(_) => Err(storage_unavailable(id)),
        }
    }

    fn session_compress(
        &self,
        id: JsonRpcId,
        params: SessionCompressParams,
        connection: &ConnectionContext,
    ) -> Result<(JsonRpcResponse, Vec<GatewayEvent>), JsonRpcResponse> {
        self.authorize(connection, &id, "session:control")?;
        self.check_requested_profile(params.profile.as_deref(), connection, &id)?;
        let session = self
            .sessions
            .get(&params.session_id)
            .ok_or_else(|| error_response(id.clone(), INVALID_PARAMS_CODE, "not_found", None))?;
        self.check_session_access(connection, session, &id)?;
        if params
            .focus_topic
            .as_deref()
            .is_some_and(|topic| topic.chars().count() > 512)
        {
            return Err(invalid_params_field(
                id,
                "focus_topic",
                "focus_topic must be at most 512 characters",
            ));
        }
        Err(method_not_available_response(
            id,
            "session.compress",
            "transcript_compressor",
        ))
    }

    fn groups_list(
        &self,
        id: JsonRpcId,
        params: GroupsListParams,
        connection: &ConnectionContext,
    ) -> Result<(JsonRpcResponse, Vec<GatewayEvent>), JsonRpcResponse> {
        self.authorize(connection, &id, "session:read")?;
        self.check_requested_profile(params.profile.as_deref(), connection, &id)?;
        let limit = params.limit.unwrap_or(100);
        if !(1..=200).contains(&limit) {
            return Err(invalid_params_field(
                id,
                "limit",
                "limit must be between 1 and 200",
            ));
        }
        Ok((
            success_response(
                id,
                GroupsListResult {
                    rooms: Vec::new(),
                    next_offset: None,
                },
            ),
            Vec::new(),
        ))
    }

    fn groups_capabilities(
        &self,
        id: JsonRpcId,
        params: GroupsCapabilitiesParams,
        connection: &ConnectionContext,
    ) -> Result<(JsonRpcResponse, Vec<GatewayEvent>), JsonRpcResponse> {
        self.authorize(connection, &id, "session:read")?;
        self.check_requested_profile(params.profile.as_deref(), connection, &id)?;
        Ok((
            success_response(
                id,
                GroupsCapabilitiesResult {
                    protocol_version: 1,
                    driver: false,
                    persistent_process: false,
                    authority_gateway_id: self.config.instance_id.clone(),
                    room_link: RoomLinkStatus {
                        enabled: false,
                        reason: Some("unsupported_host".to_owned()),
                        extra: BTreeMap::new(),
                    },
                    features: Vec::new(),
                    methods: vec!["groups.capabilities".to_owned(), "groups.list".to_owned()],
                    max_log_limit: 200,
                    seatable_profiles: None,
                },
            ),
            Vec::new(),
        ))
    }

    fn approvals_mode(
        &mut self,
        id: JsonRpcId,
        params: ApprovalModeParams,
        connection: &ConnectionContext,
    ) -> Result<(JsonRpcResponse, Vec<GatewayEvent>), JsonRpcResponse> {
        let setting = params.mode.is_some();
        self.authorize(
            connection,
            &id,
            if setting {
                "session:control"
            } else {
                "session:read"
            },
        )?;
        self.check_requested_profile(params.profile.as_deref(), connection, &id)?;
        let Some(raw_mode) = params.mode.as_deref() else {
            return Ok((
                success_response(
                    id,
                    ApprovalModeResult {
                        key: "approvals.mode".to_owned(),
                        value: self.approval_mode_value(),
                    },
                ),
                Vec::new(),
            ));
        };
        let mode = raw_mode.trim().to_ascii_lowercase();
        if !matches!(mode.as_str(), "manual" | "smart" | "off") {
            return Err(invalid_params_field(
                id,
                "mode",
                "unknown approval mode; pick one of manual|smart|off",
            ));
        }
        config::set(
            &self.profile_home(),
            "approvals.mode",
            &format!("\"{mode}\""),
        )
        .map_err(|error| match error {
            AppError::InvalidInput(detail) => invalid_params_field(id.clone(), "mode", &detail),
            _ => storage_unavailable(id.clone()),
        })?;
        let session_ids = self
            .sessions
            .values()
            .filter(|session| session.owner_subject == connection.grant.subject)
            .map(|session| session.id.clone())
            .collect::<Vec<_>>();
        for session_id in session_ids {
            let info = self
                .sessions
                .get(&session_id)
                .map(|session| self.session_info_result(session))
                .and_then(|info| serde_json::to_value(info).ok());
            if let Some(info) = info {
                self.emit_session_event(&session_id, "session.info", info, None);
            }
        }
        Ok((
            success_response(
                id,
                ApprovalModeResult {
                    key: "approvals.mode".to_owned(),
                    value: mode,
                },
            ),
            Vec::new(),
        ))
    }

    fn skills_changed(
        &mut self,
        id: JsonRpcId,
        params: SkillsChangedParams,
        connection: &ConnectionContext,
    ) -> Result<(JsonRpcResponse, Vec<GatewayEvent>), JsonRpcResponse> {
        self.authorize(connection, &id, "session:read")?;
        self.check_requested_profile(params.profile.as_deref(), connection, &id)?;
        let signature = skills_tree_signature(&self.config.profile_home);
        match self.skills_signature.as_deref() {
            None => self.skills_signature = Some(signature.clone()),
            Some(previous) if previous != signature => {
                self.skills_revision = self.skills_revision.saturating_add(1);
                self.skills_signature = Some(signature.clone());
            }
            Some(_) => {}
        }
        let revision = self.skills_revision;
        let changed = params
            .known_revision
            .is_some_and(|known_revision| known_revision != revision);
        Ok((
            success_response(
                id,
                SkillsChangedResult {
                    revision,
                    changed,
                    signature,
                },
            ),
            Vec::new(),
        ))
    }

    fn reload_mcp(
        &self,
        id: JsonRpcId,
        params: ReloadMcpParams,
        connection: &ConnectionContext,
    ) -> Result<(JsonRpcResponse, Vec<GatewayEvent>), JsonRpcResponse> {
        self.authorize(connection, &id, "session:control")?;
        self.check_requested_profile(params.profile.as_deref(), connection, &id)?;
        if let Some(session_id) = params.session_id.as_deref() {
            let session = self.sessions.get(session_id).ok_or_else(|| {
                error_response(id.clone(), INVALID_PARAMS_CODE, "not_found", None)
            })?;
            self.check_session_access(connection, session, &id)?;
        }
        let home = ProfileHome {
            root: self.config.profile_home.clone(),
            home: self.config.profile_home.clone(),
            name: self.config.profile_id.clone(),
        };
        let loaded = crate::config::load_explicit(&home, false).ok();
        let choice = crate::approval::mcp_reload_choice_fields(
            params.always,
            params.confirm,
            params.answer.as_deref(),
        );
        let config_json = loaded
            .as_ref()
            .and_then(|value| serde_json::to_value(value).ok());
        if let Some(refusal) =
            crate::approval::mcp_reload_refusal(choice.as_deref(), config_json.as_ref())
        {
            return Ok((success_response(id, refusal), Vec::new()));
        }
        let configured = loaded
            .as_ref()
            .and_then(|value| {
                crate::config::get(value, "mcp_servers")
                    .and_then(serde_yaml::Value::as_mapping)
                    .map(|servers| servers.len())
            })
            .unwrap_or(0);
        let mut message = format!("MCP servers reconciled ({configured} configured)");
        let mut opted_out = false;
        if choice.as_deref() == Some("always") {
            match crate::config::set(&home, "approvals.mcp_reload_confirm", "false") {
                Ok(_) => {
                    opted_out = true;
                    message.push('\n');
                    message.push_str(crate::approval::MCP_RELOAD_ALWAYS_FOLLOWUP);
                }
                Err(_) => {
                    message.push('\n');
                    message.push_str(crate::approval::MCP_RELOAD_ALWAYS_SAVE_FAILED);
                }
            }
        }
        let mut result = json!({
            "status": "reloaded",
            "message": message,
            "configured": configured,
        });
        if opted_out {
            result["opted_out"] = json!(true);
        }
        Ok((success_response(id, result), Vec::new()))
    }

    fn preview_act(
        &self,
        id: JsonRpcId,
        params: PreviewActParams,
        connection: &ConnectionContext,
    ) -> Result<(JsonRpcResponse, Vec<GatewayEvent>), JsonRpcResponse> {
        self.authorize(connection, &id, "session:control")?;
        if params.session_id.trim().is_empty() {
            return Err(invalid_params_field(
                id,
                "session_id",
                "session_id is required",
            ));
        }
        if params.action.trim().is_empty() {
            return Err(invalid_params_field(id, "action", "action is required"));
        }
        if let Some(vault) = &params.vault {
            if !matches!(vault.operation.as_str(), "open" | "evaluate" | "close") {
                return Err(invalid_params_field(
                    id,
                    "vault.operation",
                    "operation must be open, evaluate, or close",
                ));
            }
        }
        Err(unsupported_host_response(
            id,
            "preview.act",
            "desktop_preview",
        ))
    }

    fn notification_show(
        &self,
        id: JsonRpcId,
        params: NotificationShowParams,
        connection: &ConnectionContext,
    ) -> Result<(JsonRpcResponse, Vec<GatewayEvent>), JsonRpcResponse> {
        self.authorize(connection, &id, "session:control")?;
        self.check_requested_profile(params.profile.as_deref(), connection, &id)?;
        if params.text.is_empty() || params.text.chars().count() > 4096 {
            return Err(invalid_params_field(
                id,
                "text",
                "text must contain 1-4096 characters",
            ));
        }
        if params
            .level
            .as_deref()
            .is_some_and(|level| !matches!(level, "info" | "warn" | "error" | "success"))
        {
            return Err(invalid_params_field(
                id,
                "level",
                "level must be info, warn, error, or success",
            ));
        }
        if params
            .kind
            .as_deref()
            .is_some_and(|kind| !matches!(kind, "sticky" | "ttl" | "agent"))
        {
            return Err(invalid_params_field(
                id,
                "kind",
                "kind must be sticky, ttl, or agent",
            ));
        }
        if let Some(session_id) = params.session_id.as_deref() {
            let session = self.sessions.get(session_id).ok_or_else(|| {
                error_response(id.clone(), INVALID_PARAMS_CODE, "not_found", None)
            })?;
            self.check_session_access(connection, session, &id)?;
        }
        Err(unsupported_host_response(
            id,
            "notification.show",
            "desktop_notification",
        ))
    }

    fn session_events_since(
        &mut self,
        id: JsonRpcId,
        params: SessionEventsSinceParams,
        watermark: u64,
        connection: &ConnectionContext,
    ) -> Result<(JsonRpcResponse, Vec<GatewayEvent>), JsonRpcResponse> {
        self.authorize(connection, &id, "session:read")?;
        self.check_requested_profile(params.profile.as_deref(), connection, &id)?;
        {
            let session = self.sessions.get(&params.session_id).ok_or_else(|| {
                error_response(id.clone(), INVALID_PARAMS_CODE, "not_found", None)
            })?;
            self.check_session_access(connection, session, &id)?;
        }
        let result = self
            .events_since(
                &params.session_id,
                watermark,
                params.replay_epoch.as_deref(),
            )
            .map_err(|reason| invalid_params(id.clone(), reason))?;
        Ok((success_response(id, result), Vec::new()))
    }

    fn client_hello(
        &mut self,
        id: JsonRpcId,
        params: ClientHelloParams,
        connection: &mut ConnectionContext,
    ) -> Result<(JsonRpcResponse, Vec<GatewayEvent>), JsonRpcResponse> {
        self.authorize(connection, &id, "session:read")?;
        if params.watermarks.len() > 256
            || params.session_epochs.len() > 256
            || params.session_profiles.len() > 256
        {
            return Err(invalid_params(id, "client.hello maps exceed 256 entries"));
        }
        let mut replay = Vec::new();
        let mut replayed_sessions = Vec::new();
        for (session_id, watermark) in params.watermarks {
            let error_id = id.clone();
            if watermark < 0 {
                replay.push(SessionReplaySnapshot {
                    session_id,
                    events: Vec::new(),
                    latest_seq: 0,
                    last_sequence: 0,
                    epoch: String::new(),
                    replay_epoch: String::new(),
                    truncated: false,
                    snapshot_required: false,
                    count: 0,
                    open_requests: None,
                    error: Some("invalid_params".to_owned()),
                });
                let _ = error_id;
                continue;
            }
            match self.sessions.get(&session_id) {
                None => {
                    replay.push(SessionReplaySnapshot {
                        session_id,
                        events: Vec::new(),
                        latest_seq: 0,
                        last_sequence: 0,
                        epoch: String::new(),
                        replay_epoch: String::new(),
                        truncated: false,
                        snapshot_required: false,
                        count: 0,
                        open_requests: None,
                        error: Some("not_found".to_owned()),
                    });
                    continue;
                }
                Some(session) if session.owner_subject != connection.grant.subject => {
                    replay.push(SessionReplaySnapshot {
                        session_id,
                        events: Vec::new(),
                        latest_seq: 0,
                        last_sequence: 0,
                        epoch: String::new(),
                        replay_epoch: String::new(),
                        truncated: false,
                        snapshot_required: false,
                        count: 0,
                        open_requests: None,
                        error: Some("permission_denied".to_owned()),
                    });
                    continue;
                }
                Some(_) => {}
            }
            if let Some(profile) = params.session_profiles.get(&session_id) {
                if profile != &self.config.profile_id {
                    replay.push(SessionReplaySnapshot {
                        session_id,
                        events: Vec::new(),
                        latest_seq: 0,
                        last_sequence: 0,
                        epoch: String::new(),
                        replay_epoch: String::new(),
                        truncated: false,
                        snapshot_required: false,
                        count: 0,
                        open_requests: None,
                        error: Some("profile_mismatch".to_owned()),
                    });
                    continue;
                }
            }
            let epoch = params.session_epochs.get(&session_id).map(String::as_str);
            let result = match self.events_since(&session_id, watermark as u64, epoch) {
                Ok(result) => result,
                Err(_) => continue,
            };
            replayed_sessions.push(session_id.clone());
            replay.push(SessionReplaySnapshot {
                session_id,
                events: result.events,
                latest_seq: result.latest_seq,
                last_sequence: result.last_sequence,
                epoch: result.epoch,
                replay_epoch: result.replay_epoch,
                truncated: result.truncated,
                snapshot_required: result.snapshot_required,
                count: result.count,
                open_requests: None,
                error: None,
            });
        }
        if let Some(capabilities) = params.capabilities.clone() {
            apply_client_capabilities(connection, capabilities)
                .map_err(|problem| invalid_params(id.clone(), problem))?;
        }
        // A producer-created control is replayed once at the top level (oldest first), never per
        // session window, matching the oracle's folded-handshake contract.
        let open_requests =
            self.open_request_entries_union(&replayed_sessions, unix_timestamp_ms());
        Ok((
            success_response(
                id,
                SessionResumedResult {
                    capabilities_result: client_capabilities_result(),
                    skin_etag: String::new(),
                    per_session_replay: replay,
                    open_requests,
                },
            ),
            Vec::new(),
        ))
    }

    fn prompt_submit(
        &mut self,
        id: JsonRpcId,
        params: SessionSubmitParams,
        connection: &ConnectionContext,
        state_arc: &Arc<Mutex<GatewayState>>,
    ) -> Result<(JsonRpcResponse, Vec<GatewayEvent>), JsonRpcResponse> {
        self.authorize(connection, &id, "session:submit")?;
        if let Some(reason) = crate::estop::engagement_reason_path(&self.config.profile_home) {
            let detail = reason
                .map(|reason| format!("Hermex is paused — reason: {reason}. Run `hermex resume` to lift the pause."))
                .unwrap_or_else(|| "Hermex is paused. Run `hermex resume` to lift the pause.".to_owned());
            return Err(error_response(
                id,
                INVALID_PARAMS_CODE,
                "paused",
                Some(json!({"reason": detail, "paused": true})),
            ));
        }
        self.check_requested_profile(params.profile.as_deref(), connection, &id)?;
        if !connection.attached_sessions.contains(&params.session_id) {
            return Err(Self::subscription_required(id));
        }
        if params.text.is_empty() {
            return Err(invalid_params(id, "text must not be empty"));
        }
        let resolved_attachments =
            validate_attachments(&self.profile_home(), params.attachments.as_deref())
                .map_err(|detail| invalid_params_field(id.clone(), "attachments", &detail))?;
        let delivered_text = if resolved_attachments.is_empty() {
            params.text.clone()
        } else {
            attachment_delivery_text(&params.text, &resolved_attachments)
        };
        if params
            .display_kind
            .as_deref()
            .is_some_and(|kind| kind != "hidden")
        {
            return Err(invalid_params(id, "display_kind must be hidden"));
        }
        let request_id = params
            .submission_id
            .as_deref()
            .or(params.input_id.as_deref())
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| invalid_params(id.clone(), "submission_id or input_id is required"))?;
        for identifier in [params.submission_id.as_deref(), params.input_id.as_deref()]
            .into_iter()
            .flatten()
        {
            if identifier.is_empty() || identifier.len() > 256 {
                return Err(invalid_params(
                    id.clone(),
                    "submission and input identifiers are bounded",
                ));
            }
        }
        let frozen_params = normalized_submission_params(&params)
            .map_err(|error| invalid_params(id.clone(), error))?;
        let text_bytes = params.text.len();
        {
            let session = self.sessions.get(&params.session_id).ok_or_else(|| {
                error_response(id.clone(), INVALID_PARAMS_CODE, "not_found", None)
            })?;
            self.check_session_access(connection, session, &id)?;
            match submission_alias_match(
                session,
                params.submission_id.as_deref(),
                params.input_id.as_deref(),
                &frozen_params,
            ) {
                Ok(Some(existing)) => {
                    let session = self.sessions.get_mut(&params.session_id).ok_or_else(|| {
                        error_response(id.clone(), INVALID_PARAMS_CODE, "not_found", None)
                    })?;
                    bind_missing_submission_aliases(
                        session,
                        params.submission_id.as_deref(),
                        params.input_id.as_deref(),
                        &frozen_params,
                        &existing,
                    );
                    return Ok((
                        success_response(id, CanonicalSubmitResult::Admission(existing)),
                        Vec::new(),
                    ));
                }
                Ok(None) => {}
                Err(field) => return Err(conflict_response(id, field)),
            }
        }
        if let Some(target) = params
            .interrupt_admission_id
            .as_deref()
            .filter(|value| !value.is_empty())
        {
            let active_matches = self
                .sessions
                .get(&params.session_id)
                .is_some_and(|session| {
                    session
                        .active_turn
                        .as_ref()
                        .is_some_and(|turn| turn.admission_id == target)
                });
            if active_matches
                && self
                    .claim_admission_locked(&params.session_id, target, "cancelled")
                    .is_none()
            {
                return Err(error_response(
                    id,
                    INVALID_PARAMS_CODE,
                    "admission_conflict",
                    Some(json!({
                        "reason": "admission_conflict",
                        "field": "interrupt_admission_id",
                        "detail": "the admission could not be claimed for interruption"
                    })),
                ));
            }
            if active_matches {
                if let Some(session) = self.sessions.get_mut(&params.session_id) {
                    if let Some(turn) = session.active_turn.take() {
                        turn.cancel.cancel();
                    }
                    session.pending_corrections.clear();
                    session.last_active_at = unix_timestamp();
                }
                self.emit_session_event(
                    &params.session_id,
                    "message.complete",
                    json!({
                        "text": "",
                        "status": "cancelled",
                        "failure_reason": "interrupted"
                    }),
                    Some(target.to_owned()),
                );
            }
        }
        let session = self
            .sessions
            .get(&params.session_id)
            .ok_or_else(|| error_response(id.clone(), INVALID_PARAMS_CODE, "not_found", None))?;
        if session.messages.len() >= MAX_MESSAGES_PER_SESSION {
            return Err(quota_response(id, "maximum messages per session reached"));
        }
        if session
            .messages
            .iter()
            .filter_map(|message| message.text.as_deref())
            .map(str::len)
            .sum::<usize>()
            .saturating_add(text_bytes)
            > MAX_SESSION_TEXT_BYTES
            || self.total_text_bytes.saturating_add(text_bytes) > MAX_TOTAL_TEXT_BYTES
        {
            return Err(quota_response(id, "text quota exceeded"));
        }
        let gateway_capability = !session.toolsets.is_empty()
            || matches!(session.source.as_str(), "desktop" | "webapp" | "gui");
        if let Some(mut provider) = self.config.provider.clone().filter(|_| gateway_capability) {
            let session_provider = session.provider.clone();
            let session_model = self.session_model(session);
            if let Some(slug) = session_provider.as_deref() {
                let current_slug = provider.provider.as_deref();
                if current_slug != Some(slug)
                    && !current_slug.is_some_and(|current| {
                        crate::provider::runtime::canonical_provider(current)
                            == crate::provider::runtime::canonical_provider(slug)
                    })
                {
                    if let Some(resolved) = gateway_provider_config_for_route(
                        &self.profile_home(),
                        slug,
                        session_model.as_deref().unwrap_or(provider.model.as_str()),
                    ) {
                        provider = resolved;
                    }
                }
            }
            if let Some(model) = session_model {
                if !model.trim().is_empty() {
                    provider.model = model;
                }
            }
            let session_provider = session_provider.or(provider.provider.clone());
            if session_provider.is_some() {
                provider.provider = session_provider;
            }
            return self.prompt_submit_gateway_turn(
                id,
                params,
                delivered_text,
                connection,
                GatewayTurnAdmission {
                    request_id,
                    frozen_params,
                    provider,
                    state: Arc::clone(state_arc),
                },
            );
        }
        let admission_id = format!("admission-{}", self.next_admission);
        self.next_admission += 1;
        let receipt = {
            let session = self.sessions.get_mut(&params.session_id).ok_or_else(|| {
                error_response(id.clone(), INVALID_PARAMS_CODE, "not_found", None)
            })?;
            let sequence = session.next_sequence + 1;
            session.messages.push(TranscriptMessage {
                role: "user".to_owned(),
                text: Some(params.text.clone()),
                ..TranscriptMessage::default()
            });
            session.revision += 1;
            session.last_active_at = unix_timestamp();
            AdmissionStatus {
                admission_id: admission_id.clone(),
                reference: CanonicalSessionRef {
                    profile_id: self.config.profile_id.clone(),
                    session_id: params.session_id.clone(),
                },
                sequence,
                status: "terminal".to_owned(),
                outcome: Some("provider_unavailable".to_owned()),
                authority_epoch: self.authority_epoch,
                execution_generation: None,
            }
        };
        self.total_text_bytes += text_bytes;
        let AutoTitleTurnUpdate {
            event_title,
            upgrade,
        } = self.maybe_auto_title_for_turn(&params.session_id, &params.text);
        let mut events = vec![self.add_event(
            &params.session_id,
            "message.start",
            json!({"turn_id": admission_id}),
            Some(admission_id.clone()),
        )];
        if let Some(event_title) = &event_title {
            events.push(self.add_event(
                &params.session_id,
                "session.title",
                json!({"session_id": &params.session_id, "title": event_title}),
                None,
            ));
            let info = self
                .sessions
                .get(&params.session_id)
                .and_then(|session| serde_json::to_value(self.session_info_result(session)).ok());
            if let Some(info) = info {
                events.push(self.add_event(&params.session_id, "session.info", info, None));
            }
        }
        events.push(self.add_event(
            &params.session_id,
            "error",
            json!({"message": "No inference provider is configured or signed in. Run `hermex auth add openai-codex --type oauth` (or `hermex model`) and retry.", "code": "provider_unavailable"}),
            Some(admission_id.clone()),
        ));
        events.push(self.add_event(
            &params.session_id,
            "message.complete",
            json!({
                "text": "",
                "status": "error",
                "error": "No inference provider is configured or signed in. Run `hermex auth add openai-codex --type oauth` (or `hermex model`) and retry.",
                "failure_reason": "provider_unavailable"
            }),
            Some(admission_id),
        ));
        if let Some(upgrade) = upgrade {
            spawn_auto_title_upgrade(state_arc, upgrade);
        }
        self.store_submission_receipts(
            &params.session_id,
            params.submission_id.as_deref(),
            params.input_id.as_deref(),
            &request_id,
            frozen_params,
            receipt.clone(),
        );
        Ok((
            success_response(id, CanonicalSubmitResult::Admission(receipt)),
            events.into_iter().map(event_frame).collect(),
        ))
    }

    fn prompt_submit_gateway_turn(
        &mut self,
        id: JsonRpcId,
        params: SessionSubmitParams,
        delivered_text: String,
        connection: &ConnectionContext,
        admission: GatewayTurnAdmission,
    ) -> Result<(JsonRpcResponse, Vec<GatewayEvent>), JsonRpcResponse> {
        let GatewayTurnAdmission {
            request_id,
            frozen_params,
            provider,
            state,
        } = admission;
        if params.model_override.is_some() {
            return Err(invalid_params(
                id,
                "model_override is not accepted on a gateway-owned provider turn",
            ));
        }
        let (sequence, execution_generation, durable_session_id, stream_deltas, toolsets) = {
            let session = self.sessions.get(&params.session_id).ok_or_else(|| {
                error_response(id.clone(), INVALID_PARAMS_CODE, "not_found", None)
            })?;
            self.check_session_access(connection, session, &id)?;
            if session.active_turn.is_some() {
                return Err(error_response(
                    id,
                    INVALID_PARAMS_CODE,
                    "session_busy",
                    Some(json!({"reason": "session_busy"})),
                ));
            }
            (
                session.next_sequence + 1,
                session.execution_generation.saturating_add(1),
                session.durable_session_id.clone(),
                matches!(session.source.as_str(), "desktop" | "gui"),
                session.toolsets.clone(),
            )
        };
        let AutoTitleTurnUpdate {
            event_title,
            upgrade,
        } = self.maybe_auto_title_for_turn(&params.session_id, &params.text);
        let title = self
            .sessions
            .get(&params.session_id)
            .map(|session| session.title.clone())
            .unwrap_or_default();
        let admission_id = format!("admission-{}", self.next_admission);
        self.next_admission += 1;
        let text_bytes = params.text.len();
        let cancel = CancelToken::new();
        let job = GatewayTurnJob {
            state: Arc::clone(&state),
            provider: provider.clone(),
            profile_id: self.config.profile_id.clone(),
            subject: connection.grant.subject.clone(),
            session_id: params.session_id.clone(),
            execution_generation,
            admission_id: admission_id.clone(),
            durable_session_id,
            text: delivered_text,
            title,
            cancel: cancel.clone(),
            profile_home: self.config.profile_home.clone(),
            toolsets,
            stream_deltas,
        };
        let (start_tx, start_rx) = std::sync::mpsc::channel::<()>();
        let spawned = std::thread::Builder::new()
            .name("hermes-gw-turn".to_owned())
            .spawn(move || {
                if start_rx.recv().is_ok() {
                    run_gateway_turn(job);
                }
            });
        if spawned.is_err() {
            return Err(error_response(
                id,
                INTERNAL_ERROR_CODE,
                "provider turn worker unavailable",
                Some(json!({"reason": "provider_turn_worker_unavailable"})),
            ));
        }
        let receipt = {
            let session = self.sessions.get_mut(&params.session_id).ok_or_else(|| {
                error_response(id.clone(), INVALID_PARAMS_CODE, "not_found", None)
            })?;
            if let Some(upgrade) = upgrade {
                session.pending_title_upgrade = Some(upgrade);
            }
            session.messages.push(TranscriptMessage {
                role: "user".to_owned(),
                text: Some(params.text.clone()),
                ..TranscriptMessage::default()
            });
            session.revision += 1;
            session.last_active_at = unix_timestamp();
            // One provider response is read for this turn; each committed tool round adds one
            // more in the fence below. Token counts arrive with those same commits and are read
            // from the durable usage ledger by session.info / session.usage.
            session.api_calls = session.api_calls.saturating_add(1);
            session.execution_generation = execution_generation;
            session.active_turn = Some(ActiveTurn {
                admission_id: admission_id.clone(),
                execution_generation,
                started_at: unix_timestamp(),
                cancel,
                pending_controls: BTreeSet::new(),
            });
            AdmissionStatus {
                admission_id: admission_id.clone(),
                reference: CanonicalSessionRef {
                    profile_id: self.config.profile_id.clone(),
                    session_id: params.session_id.clone(),
                },
                sequence,
                status: "started".to_owned(),
                outcome: None,
                authority_epoch: self.authority_epoch,
                execution_generation: Some(execution_generation),
            }
        };
        self.total_text_bytes += text_bytes;
        self.store_submission_receipts(
            &params.session_id,
            params.submission_id.as_deref(),
            params.input_id.as_deref(),
            &request_id,
            frozen_params,
            receipt.clone(),
        );
        self.emit_session_event(
            &params.session_id,
            "message.start",
            json!({"turn_id": admission_id}),
            Some(admission_id.clone()),
        );
        let started = start_tx.send(());
        if let Some(event_title) = event_title {
            self.emit_session_title_update(&params.session_id, &event_title);
        }
        if started.is_err() {
            let _ = self.finish_gateway_turn(
                &state,
                &params.session_id,
                execution_generation,
                &admission_id,
                GatewayTurnFinish::Failed {
                    reason: "provider_turn_worker_unavailable".to_owned(),
                    message: "provider turn worker ended before start".to_owned(),
                },
            );
        }
        Ok((
            success_response(id, CanonicalSubmitResult::Admission(receipt)),
            Vec::new(),
        ))
    }

    /// `prompt.background` (`/background`) and `prompt.btw` (`/btw`): detached side agents on the
    /// session's frozen provider route. The reply is `{task_id}` immediately; exactly one
    /// `background.complete` / `btw.complete` event (`{task_id, text}` plus `question` for `btw`,
    /// or `error` on provider failure) lands later on the parent session's stream. Neither writes
    /// the session transcript or touches its active turn.
    fn prompt_side_agent(
        &mut self,
        id: JsonRpcId,
        params: SideAgentParams,
        connection: &ConnectionContext,
        state_arc: &Arc<Mutex<GatewayState>>,
        btw: bool,
    ) -> Result<(JsonRpcResponse, Vec<GatewayEvent>), JsonRpcResponse> {
        self.authorize(connection, &id, "session:submit")?;
        self.check_requested_profile(params.profile.as_deref(), connection, &id)?;
        if !connection.attached_sessions.contains(&params.session_id) {
            return Err(Self::subscription_required(id));
        }
        let text = params.text.trim();
        if text.is_empty() {
            return Err(invalid_params_field(id, "text", "text must not be empty"));
        }
        if text.len() > MAX_SESSION_TEXT_BYTES {
            return Err(quota_response(
                id,
                "side agent text exceeds the session text quota",
            ));
        }
        let attachments = validate_attachments(&self.profile_home(), params.attachments.as_deref())
            .map_err(|detail| invalid_params_field(id.clone(), "attachments", &detail))?;
        let session = self
            .sessions
            .get(&params.session_id)
            .ok_or_else(|| error_response(id.clone(), INVALID_PARAMS_CODE, "not_found", None))?;
        self.check_session_access(connection, session, &id)?;
        let Some(provider) = self.config.provider.clone() else {
            return Err(error_response(
                id,
                INVALID_PARAMS_CODE,
                "provider_unavailable",
                Some(json!({"reason": "provider_unavailable"})),
            ));
        };
        let delivered_text = attachment_delivery_text(text, &attachments);
        let mut messages = if btw {
            provider_history_from_transcript(
                &session.messages,
                MAX_TOOL_CONVERSATION_MESSAGES.saturating_sub(1),
            )
            .0
        } else {
            Vec::new()
        };
        messages.push(ProviderMessage::user(delivered_text));
        let task_id = format!(
            "{}_{:06x}",
            if btw { "btw" } else { "bg" },
            next_side_task_suffix()
        );
        let question = text.to_owned();
        let session_id = params.session_id.clone();
        let state = Arc::clone(state_arc);
        let worker_task_id = task_id.clone();
        let system_prompt = crate::agent::profile_system_prompt(&self.profile_home(), None).text;
        let spawned = std::thread::Builder::new()
            .name("hermes-gw-side".to_owned())
            .spawn(move || {
                let request = ProviderConversationRequest {
                    model: &provider.model,
                    messages: &messages,
                    mode: CompletionMode::NonStreaming,
                    system: (!system_prompt.is_empty()).then_some(system_prompt.as_str()),
                };
                let (answer, error) = match provider.build_provider(provider.turn_timeout) {
                    Ok(provider_impl) => match provider_impl.execute_conversation(&request) {
                        Ok(response) => (response.content.trim().to_owned(), None),
                        Err(error) => (String::new(), Some(error.to_string())),
                    },
                    Err(error) => (String::new(), Some(error.to_string())),
                };
                let Ok(mut state) = state.lock() else {
                    return;
                };
                let payload = match (btw, error) {
                    (true, None) => json!({
                        "task_id": worker_task_id,
                        "question": question,
                        "text": answer,
                    }),
                    (true, Some(error)) => json!({
                        "task_id": worker_task_id,
                        "question": question,
                        "error": error,
                    }),
                    (false, None) => json!({"task_id": worker_task_id, "text": answer}),
                    (false, Some(error)) => json!({"task_id": worker_task_id, "error": error}),
                };
                state.emit_session_event(
                    &session_id,
                    if btw {
                        "btw.complete"
                    } else {
                        "background.complete"
                    },
                    payload,
                    None,
                );
            });
        if spawned.is_err() {
            return Err(error_response(
                id,
                INTERNAL_ERROR_CODE,
                "side agent worker unavailable",
                Some(json!({"reason": "side_agent_worker_unavailable"})),
            ));
        }
        Ok((
            success_response(id, json!({"task_id": task_id})),
            Vec::new(),
        ))
    }

    fn snapshot(
        &mut self,
        session_id: &str,
        omit_messages: bool,
    ) -> Result<CanonicalSnapshot, &'static str> {
        let open_requests = self.open_request_entries_for(session_id, unix_timestamp_ms());
        let session = self.sessions.get(session_id).ok_or("not_found")?;
        let pending = Self::pending_admissions(session);
        Ok(CanonicalSnapshot {
            session_id: session.id.clone(),
            stored_session_id: session.durable_session_id.clone(),
            messages: if omit_messages {
                Vec::new()
            } else {
                session.messages.clone()
            },
            messages_omitted: omit_messages.then_some(true),
            display_messages: None,
            message_count: session.messages.len() as u64,
            running: session.active_turn.is_some(),
            authority_epoch: self.authority_epoch,
            replay_epoch: session.replay_epoch.clone(),
            last_sequence: session.next_sequence,
            subscription_id: format!("subscription-{}", session.id),
            revision: session.revision,
            execution_generation: session.execution_generation,
            pending,
            queue_held: Some(false),
            prompts: Vec::new(),
            info: CanonicalSnapshotInfo {
                desktop_protocol: GATEWAY_WS_PROTOCOL.to_owned(),
                source: Some(session.source.clone()),
                model: self.session_model(session),
                lazy: Some(false),
                profile_id: Some(self.config.profile_id.clone()),
                profile_name: Some(self.config.profile_id.clone()),
                cwd: session.cwd.clone(),
                title: (!session.title.is_empty()).then_some(session.title.clone()),
                archived: Some(session.archived),
                extra: self.session_policy_extra(session),
            },
            pending_connection: None,
            todo_state: None,
            open_requests: Some(open_requests),
        })
    }

    /// Every admission of this session that has not reached a terminal status, deduped across
    /// its receipt aliases and ordered by the turn sequence. A started admission carries the
    /// pending controls its turn currently holds and the text the caller submitted.
    fn pending_admissions(session: &SessionRecord) -> Vec<CanonicalPendingAdmission> {
        let active = session.active_turn.as_ref();
        let mut rows: BTreeMap<(u64, String), CanonicalPendingAdmission> = BTreeMap::new();
        for submission in session.submissions.values() {
            if submission.receipt.status == "terminal" {
                continue;
            }
            let receipt = &submission.receipt;
            let frozen = submission.frozen_params.as_object();
            rows.entry((receipt.sequence, receipt.admission_id.clone()))
                .or_insert_with(|| CanonicalPendingAdmission {
                    admission_id: receipt.admission_id.clone(),
                    reference: receipt.reference.clone(),
                    sequence: receipt.sequence,
                    status: receipt.status.clone(),
                    outcome: receipt.outcome.clone(),
                    authority_epoch: receipt.authority_epoch,
                    execution_generation: receipt.execution_generation,
                    input_id: submission.input_id.clone(),
                    text: frozen
                        .and_then(|object| object.get("text"))
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                    controls: active
                        .filter(|turn| turn.admission_id == receipt.admission_id)
                        .map(|turn| turn.pending_controls.iter().cloned().collect()),
                    steering: None,
                    display_kind: frozen
                        .and_then(|object| object.get("display_kind"))
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                    client: frozen
                        .and_then(|object| object.get("client"))
                        .and_then(|value| serde_json::from_value(value.clone()).ok()),
                    automation: None,
                });
        }
        rows.into_values().collect()
    }

    fn events_since(
        &mut self,
        session_id: &str,
        watermark: u64,
        epoch: Option<&str>,
    ) -> Result<CanonicalEventsResult, &'static str> {
        let open_requests = self.open_request_entries_for(session_id, unix_timestamp_ms());
        let session = self.sessions.get(session_id).ok_or("not_found")?;
        let replay_epoch = session.replay_epoch.clone();
        let epoch_mismatch = epoch.is_some_and(|value| value != replay_epoch);
        let oldest_gap = session.events.front().map_or_else(
            || session.next_sequence > watermark,
            |event| watermark.saturating_add(1) < event.event.seq,
        );
        let future_cursor = watermark > session.next_sequence;
        let truncated = epoch_mismatch || oldest_gap || future_cursor;
        let snapshot_required = truncated;
        let events = if snapshot_required {
            Vec::new()
        } else {
            session
                .events
                .iter()
                .filter(|event| event.event.seq > watermark)
                .map(|event| event.event.clone())
                .collect::<Vec<_>>()
        };
        Ok(CanonicalEventsResult {
            count: events.len(),
            events,
            latest_seq: session.next_sequence,
            last_sequence: session.next_sequence,
            epoch: replay_epoch.clone(),
            replay_epoch,
            truncated,
            snapshot_required,
            open_requests: Some(open_requests),
        })
    }

    fn add_event(
        &mut self,
        session_id: &str,
        event_type: &str,
        payload: Value,
        admission_id: Option<String>,
    ) -> CanonicalReplayEvent {
        let session = self
            .sessions
            .get_mut(session_id)
            .expect("session checked before event append");
        let epoch = session.replay_epoch.clone();
        let authority_epoch = self.authority_epoch;
        session.next_sequence += 1;
        let payload = payload
            .as_object()
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .collect();
        let event = CanonicalReplayEvent {
            event_type: event_type.to_owned(),
            session_id: session_id.to_owned(),
            payload,
            replay_epoch: epoch,
            seq: session.next_sequence,
            authority_epoch: Some(authority_epoch),
            execution_generation: Some(session.execution_generation),
            admission_id,
        };
        let size = serde_json::to_vec(&event)
            .map(|bytes| bytes.len())
            .unwrap_or(usize::MAX);
        if session.event_bytes.saturating_add(size) <= MAX_EVENT_BYTES_PER_SESSION
            && self.total_event_bytes.saturating_add(size) <= MAX_TOTAL_EVENT_BYTES
        {
            session.events.push_back(StoredEvent {
                event: event.clone(),
                size,
            });
            session.event_bytes += size;
            self.total_event_bytes += size;
        }
        while session.events.len() > MAX_EVENT_RING_ENTRIES {
            if let Some(removed) = session.events.pop_front() {
                session.event_bytes = session.event_bytes.saturating_sub(removed.size);
                self.total_event_bytes = self.total_event_bytes.saturating_sub(removed.size);
            }
        }
        while self.total_event_bytes > MAX_TOTAL_EVENT_BYTES {
            let mut evicted = false;
            for other in self.sessions.values_mut() {
                if let Some(removed) = other.events.pop_front() {
                    other.event_bytes = other.event_bytes.saturating_sub(removed.size);
                    self.total_event_bytes = self.total_event_bytes.saturating_sub(removed.size);
                    evicted = true;
                    break;
                }
            }
            if !evicted {
                break;
            }
        }
        event
    }

    fn store_submission_receipts(
        &mut self,
        session_id: &str,
        submission_id: Option<&str>,
        input_id: Option<&str>,
        request_id: &str,
        frozen_params: Value,
        receipt: AdmissionStatus,
    ) {
        let Some(session) = self.sessions.get_mut(session_id) else {
            return;
        };
        let admission_input = input_id
            .or(submission_id)
            .filter(|value| !value.is_empty())
            .unwrap_or(request_id)
            .to_owned();
        for identifier in [submission_id, input_id].into_iter().flatten() {
            match session.submissions.entry(identifier.to_owned()) {
                std::collections::hash_map::Entry::Occupied(existing) => {
                    // Admission validated every supplied alias first. An occupied slot here
                    // would be an internal contradiction: never overwrite the first receipt.
                    debug_assert_eq!(
                        existing.get().receipt.admission_id,
                        receipt.admission_id,
                        "submission alias was not validated before admission"
                    );
                }
                std::collections::hash_map::Entry::Vacant(slot) => {
                    slot.insert(StoredSubmission {
                        frozen_params: frozen_params.clone(),
                        receipt: receipt.clone(),
                        input_id: admission_input.clone(),
                        result_text: None,
                        usage: None,
                    });
                }
            }
        }
        if submission_id.is_none() && input_id.is_none() {
            session
                .submissions
                .entry(request_id.to_owned())
                .or_insert(StoredSubmission {
                    frozen_params,
                    receipt,
                    input_id: admission_input,
                    result_text: None,
                    usage: None,
                });
        }
    }

    /// Emit the tool-turn lifecycle from the committed round: one `tool.start`, one
    /// `tool.output`, and one `tool.complete` per result row. The batch is the durable record
    /// of what the tool loop actually dispatched, so no event is invented per RPC call.
    fn emit_tool_round_events(&mut self, session_id: &str, batch: &[MessageInput]) {
        let mut calls: BTreeMap<String, (String, Option<String>, Value)> = BTreeMap::new();
        for message in batch {
            if message.role != "assistant" {
                continue;
            }
            let Some(Value::Array(rows)) = message.tool_calls.as_ref() else {
                continue;
            };
            for row in rows {
                let Some(call_id) = row.get("id").and_then(Value::as_str) else {
                    continue;
                };
                let function = row.get("function");
                let name = function
                    .and_then(|function| function.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let args_text = function
                    .and_then(|function| function.get("arguments"))
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let args = args_text
                    .as_deref()
                    .and_then(|text| serde_json::from_str::<Value>(text).ok())
                    .filter(Value::is_object)
                    .unwrap_or_else(|| json!({}));
                calls.insert(call_id.to_owned(), (name, args_text, args));
            }
        }
        if calls.is_empty() {
            return;
        }
        let admission_id = self
            .sessions
            .get(session_id)
            .and_then(|session| session.active_turn.as_ref())
            .map(|turn| turn.admission_id.clone());
        let mut events = Vec::new();
        for message in batch {
            if message.role != "tool" {
                continue;
            }
            let Some(call_id) = message.tool_call_id.as_deref() else {
                continue;
            };
            let Some((name, args_text, args)) = calls.get(call_id) else {
                continue;
            };
            let output = bounded_tool_event_text(&message.content);
            let summary = output.lines().next().unwrap_or_default().to_owned();
            events.push((
                "tool.start",
                json!({
                    "tool_id": call_id,
                    "name": name,
                    "args": args,
                    "args_text": args_text.as_deref().map(bounded_tool_event_text),
                }),
            ));
            events.push((
                "tool.output",
                json!({
                    "tool_id": call_id,
                    "name": name,
                    "output": output,
                }),
            ));
            events.push((
                "tool.complete",
                json!({
                    "tool_id": call_id,
                    "name": name,
                    "result": bounded_tool_event_text(&message.content),
                    "summary": summary,
                }),
            ));
        }
        for (event_type, payload) in events {
            self.emit_session_event(session_id, event_type, payload, admission_id.clone());
        }
    }

    /// Append a gateway lifecycle event and best-effort deliver it to every attached
    /// authenticated viewer for the session. The replay ring is authoritative; a full
    /// connection queue never fails the turn and a reconnect can replay the same event.
    fn emit_session_event(
        &mut self,
        session_id: &str,
        event_type: &str,
        payload: Value,
        admission_id: Option<String>,
    ) {
        let Some(owner) = self
            .sessions
            .get(session_id)
            .map(|session| session.owner_subject.clone())
        else {
            return;
        };
        let Ok(frame) = serde_json::to_value(event_frame(self.add_event(
            session_id,
            event_type,
            payload,
            admission_id,
        ))) else {
            return;
        };
        for record in self.connections.values() {
            if record.profile_id == self.config.profile_id
                && record.subject == owner
                && record.attached_sessions.contains(session_id)
            {
                let _ = record.outbound.try_send(frame.clone());
            }
        }
    }

    /// Best-effort next-message prediction after a settled turn. The reply is published as
    /// `prompt.suggestion {text, turn_id}` only while the session is still idle on the same
    /// execution generation and has no queued correction; a newer claim voids it.
    #[allow(clippy::too_many_arguments)]
    fn spawn_prompt_suggestion(
        &self,
        state: &Arc<Mutex<GatewayState>>,
        session_id: &str,
        execution_generation: u64,
        admission_id: &str,
        provider: GatewayProviderConfig,
        messages: Vec<ProviderMessage>,
        history: Vec<(String, String)>,
    ) {
        let state = Arc::clone(state);
        let session_id = session_id.to_owned();
        let admission_id = admission_id.to_owned();
        let _ = std::thread::Builder::new()
            .name("hermes-gw-suggest".to_owned())
            .spawn(move || {
                let request = ProviderConversationRequest {
                    model: &provider.model,
                    messages: &messages,
                    mode: CompletionMode::NonStreaming,
                    system: None,
                };
                let Ok(provider_impl) = provider.build_provider(provider.provider_timeout) else {
                    return;
                };
                let Ok(response) = provider_impl.execute_conversation(&request) else {
                    return;
                };
                let Some(text) = clean_prompt_suggestion(&response.content, &history) else {
                    return;
                };
                let Ok(mut state) = state.lock() else {
                    return;
                };
                let still_idle = state.sessions.get(&session_id).is_some_and(|session| {
                    session.active_turn.is_none()
                        && session.execution_generation == execution_generation
                        && session.pending_corrections.is_empty()
                });
                if !still_idle {
                    return;
                }
                state.emit_session_event(
                    &session_id,
                    "prompt.suggestion",
                    json!({"text": text, "turn_id": admission_id}),
                    None,
                );
            });
    }

    /// One atomic terminal transition for a gateway-owned provider turn. The first
    /// terminal claim wins: `prompt_cancel` and this method both run under the gateway
    /// lock, so cancellation either prevents the completion (and its durable assistant
    /// row) or observes the already-terminal completion. A closed, rebound, or
    /// superseded session makes this a no-op: no event and no fabricated assistant row.
    ///
    /// A completed final text is quota-checked and durably committed here, before the
    /// in-memory success row or receipt is written, so a quota/persistence failure can
    /// never leave a contradictory durable assistant row. An empty successful response
    /// is terminal with empty text but is not persisted to either transcript.
    fn finish_gateway_turn(
        &mut self,
        state: &Arc<Mutex<GatewayState>>,
        session_id: &str,
        execution_generation: u64,
        admission_id: &str,
        finish: GatewayTurnFinish,
    ) -> Option<GatewayTurnJob> {
        // A close may have moved the record to the draining map so this worker could still
        // durably append the input it was admitted for. Its terminal work is discarded, and the
        // record (plus any control binding minted while draining) is retired here.
        if !self.sessions.contains_key(session_id) {
            self.draining_sessions.remove(session_id);
            if let Some(handle) = self.control_bindings.remove(session_id) {
                let _ = self.controls.close_session(&handle);
                let _ = self.turns.close_session(
                    handle.profile(),
                    handle.session(),
                    handle.generation(),
                );
            }
            return None;
        }
        let mut finish = finish;
        let mut assistant_bytes = 0usize;
        let mut completed_text: Option<String> = None;
        let mut claimed_terminal = false;
        let claimed_outcome: Option<String>;
        let durable_session_id = {
            let Some(session) = self.sessions.get_mut(session_id) else {
                return None;
            };
            let matches = session.active_turn.as_ref().is_some_and(|turn| {
                turn.admission_id == admission_id
                    && turn.execution_generation == execution_generation
            });
            if !matches {
                return None;
            }
            session.active_turn = None;
            claimed_outcome = session
                .submissions
                .values()
                .find(|submission| {
                    submission.receipt.admission_id == admission_id
                        && submission.receipt.status == "terminal"
                })
                .and_then(|submission| submission.receipt.outcome.clone());
            if let Some(outcome) = claimed_outcome.as_deref() {
                claimed_terminal = true;
                // Cancellation and a redirect are the only terminal claims that can precede
                // this method. Anything else is an impossible second settlement: never emit a
                // contradictory event or rewrite the receipt.
                match outcome {
                    "cancelled" => {
                        finish = GatewayTurnFinish::Cancelled {
                            reason: "cancelled".to_owned(),
                        };
                    }
                    "redirected" => {
                        finish = GatewayTurnFinish::Cancelled {
                            reason: "redirected".to_owned(),
                        };
                    }
                    _ => return None,
                }
            }
            session.durable_session_id.clone()
        };

        if !claimed_terminal {
            if let GatewayTurnFinish::Completed {
                text,
                usage,
                cache_miss: _,
            } = finish.clone()
            {
                if !text.is_empty() {
                    let quota_ok = self.sessions.get(session_id).is_some_and(|session| {
                        let current_bytes = session
                            .messages
                            .iter()
                            .filter_map(|message| message.text.as_deref())
                            .map(str::len)
                            .sum::<usize>();
                        session.messages.len() < MAX_MESSAGES_PER_SESSION
                            && current_bytes.saturating_add(text.len()) <= MAX_SESSION_TEXT_BYTES
                            && self.total_text_bytes.saturating_add(text.len())
                                <= MAX_TOTAL_TEXT_BYTES
                    });
                    if quota_ok {
                        match self.commit_gateway_assistant(
                            &durable_session_id,
                            &text,
                            usage.as_ref(),
                        ) {
                            Ok(()) => completed_text = Some(text),
                            Err(error) => {
                                finish = GatewayTurnFinish::Failed {
                                    reason: "persistence_error".to_owned(),
                                    message: error.to_string(),
                                };
                            }
                        }
                    } else {
                        finish = GatewayTurnFinish::Failed {
                            reason: "quota_exceeded".to_owned(),
                            message: "assistant response exceeds the session text quota".to_owned(),
                        };
                    }
                } else if let Some(usage) = usage {
                    if let Err(error) = self.commit_gateway_usage(&durable_session_id, &usage) {
                        finish = GatewayTurnFinish::Failed {
                            reason: "persistence_error".to_owned(),
                            message: error.to_string(),
                        };
                    }
                }
            }
        }

        let receipt_result = completed_text.clone();
        let suggestion_text = completed_text.clone();
        let receipt_usage = match &finish {
            GatewayTurnFinish::Completed { usage, .. } => *usage,
            _ => None,
        };
        {
            let Some(session) = self.sessions.get_mut(session_id) else {
                return None;
            };
            if let Some(text) = completed_text {
                assistant_bytes = text.len();
                session.messages.push(TranscriptMessage {
                    role: "assistant".to_owned(),
                    text: Some(text),
                    ..TranscriptMessage::default()
                });
                session.revision += 1;
            }
            session.last_active_at = unix_timestamp();
            if let GatewayTurnFinish::Completed { cache_miss, .. } = &finish {
                session.cache_miss = cache_miss.clone();
            }
            if !claimed_terminal {
                let outcome = match &finish {
                    GatewayTurnFinish::Completed { .. } => "complete",
                    GatewayTurnFinish::Failed { reason, .. } => reason.as_str(),
                    GatewayTurnFinish::Cancelled { .. } => "cancelled",
                };
                for submission in session.submissions.values_mut() {
                    if submission.receipt.admission_id == admission_id {
                        submission.receipt.status = "terminal".to_owned();
                        submission.receipt.outcome = Some(outcome.to_owned());
                        submission.receipt.execution_generation = Some(execution_generation);
                        submission.result_text = receipt_result.clone();
                        submission.usage = receipt_usage;
                    }
                }
            }
            // A person's Stop or a close retires everything still queued for this turn. A
            // redirect is the one terminal claim whose whole point is the text it queued.
            if claimed_terminal && claimed_outcome.as_deref() != Some("redirected") {
                session.pending_corrections.clear();
            }
        }
        self.total_text_bytes = self.total_text_bytes.saturating_add(assistant_bytes);
        match finish {
            GatewayTurnFinish::Completed { text, .. } => self.emit_session_event(
                session_id,
                "message.complete",
                json!({"text": text, "status": "complete"}),
                Some(admission_id.to_owned()),
            ),
            GatewayTurnFinish::Failed { reason, message } => {
                let message = bounded_failure(&message);
                self.emit_session_event(
                    session_id,
                    "error",
                    json!({"message": message, "code": reason}),
                    Some(admission_id.to_owned()),
                );
                self.emit_session_event(
                    session_id,
                    "message.complete",
                    json!({
                        "text": "",
                        "status": "error",
                        "error": message,
                        "failure_reason": reason,
                    }),
                    Some(admission_id.to_owned()),
                );
            }
            GatewayTurnFinish::Cancelled { reason } => self.emit_session_event(
                session_id,
                "message.complete",
                json!({
                    "text": "",
                    "status": "cancelled",
                    "failure_reason": reason,
                }),
                Some(admission_id.to_owned()),
            ),
        }
        // Steer/redirect text accepted while this turn ran becomes the immediate follow-up
        // turn. Starting it here (after the terminal completion was emitted) keeps the event
        // order one complete turn at a time.
        let followup = self.take_correction_job(state, session_id);
        let title_upgrade = if followup.is_none() {
            self.sessions
                .get_mut(session_id)
                .and_then(|session| session.pending_title_upgrade.take())
        } else {
            None
        };
        if followup.is_none()
            && !claimed_terminal
            && suggestion_text.is_some()
            && prompt_suggestions_enabled(&self.profile_home())
        {
            if let Some(provider) = self.config.provider.clone() {
                let eligible = self.sessions.get(session_id).is_some_and(|session| {
                    session.active_turn.is_none()
                        && prompt_suggestion_eligible(&session.messages, receipt_usage)
                });
                if eligible {
                    if let Some(session) = self.sessions.get(session_id) {
                        let (mut messages, history) = provider_history_from_transcript(
                            &session.messages,
                            MAX_TOOL_CONVERSATION_MESSAGES.saturating_sub(1),
                        );
                        messages.push(ProviderMessage::user(PROMPT_SUGGESTION_PROMPT));
                        self.spawn_prompt_suggestion(
                            state,
                            session_id,
                            execution_generation,
                            admission_id,
                            provider,
                            messages,
                            history,
                        );
                    }
                }
            }
        }
        if let Some(upgrade) = title_upgrade {
            spawn_auto_title_upgrade(state, upgrade);
        }
        followup
    }

    /// Turn the oldest accepted correction into a fresh gateway turn. The caller holds the
    /// gateway lock, so the admission, active-turn record, receipt and `message.start` all
    /// commit atomically; the returned job is spawned after the lock is released.
    fn take_correction_job(
        &mut self,
        state: &Arc<Mutex<GatewayState>>,
        session_id: &str,
    ) -> Option<GatewayTurnJob> {
        let mut provider = self.config.provider.clone()?;
        let admission_id = format!("admission-{}", self.next_admission);
        self.next_admission += 1;
        let job = {
            let session = self.sessions.get_mut(session_id)?;
            if let Some(model) = session
                .model
                .clone()
                .filter(|model| !model.trim().is_empty())
            {
                provider.model = model;
            }
            if session.provider.is_some() {
                provider.provider = session.provider.clone();
            }
            if session.pending_corrections.is_empty() {
                return None;
            }
            // A redirect outranks steers accepted before it: it is the instruction that
            // replaced the running turn.
            if let Some(index) = session
                .pending_corrections
                .iter()
                .position(|correction| correction.redirect)
            {
                let redirect = session.pending_corrections.remove(index);
                session.pending_corrections.insert(0, redirect);
            }
            let correction = session.pending_corrections.remove(0);
            let sequence = session.next_sequence + 1;
            let execution_generation = session.execution_generation.saturating_add(1);
            let durable_session_id = session.durable_session_id.clone();
            let title = session.title.clone();
            let subject = session.owner_subject.clone();
            let toolsets = session.toolsets.clone();
            let stream_deltas = matches!(session.source.as_str(), "desktop" | "gui");
            let text = correction.text;
            let text_bytes = text.len();
            self.total_text_bytes = self.total_text_bytes.saturating_add(text_bytes);
            session.messages.push(TranscriptMessage {
                role: "user".to_owned(),
                text: Some(text.clone()),
                ..TranscriptMessage::default()
            });
            session.revision += 1;
            session.last_active_at = unix_timestamp();
            session.api_calls = session.api_calls.saturating_add(1);
            session.execution_generation = execution_generation;
            let receipt = AdmissionStatus {
                admission_id: admission_id.clone(),
                reference: CanonicalSessionRef {
                    profile_id: self.config.profile_id.clone(),
                    session_id: session_id.to_owned(),
                },
                sequence,
                status: "started".to_owned(),
                outcome: None,
                authority_epoch: self.authority_epoch,
                execution_generation: Some(execution_generation),
            };
            let input_id = admission_id.clone();
            session.submissions.insert(
                input_id.clone(),
                StoredSubmission {
                    frozen_params: json!({
                        "session_id": session_id,
                        "text": text,
                        "input_id": input_id,
                        "correction": if correction.redirect { "redirect" } else { "steer" }
                    }),
                    receipt,
                    input_id,
                    result_text: None,
                    usage: None,
                },
            );
            let cancel = CancelToken::new();
            session.active_turn = Some(ActiveTurn {
                admission_id: admission_id.clone(),
                execution_generation,
                started_at: unix_timestamp(),
                cancel: cancel.clone(),
                pending_controls: BTreeSet::new(),
            });
            let job = GatewayTurnJob {
                state: Arc::clone(state),
                provider,
                profile_id: self.config.profile_id.clone(),
                subject,
                session_id: session_id.to_owned(),
                execution_generation,
                admission_id: admission_id.clone(),
                durable_session_id,
                text,
                title,
                cancel,
                profile_home: self.config.profile_home.clone(),
                toolsets,
                stream_deltas,
            };
            job
        };
        self.emit_session_event(
            session_id,
            "message.start",
            json!({"turn_id": admission_id}),
            Some(admission_id),
        );
        Some(job)
    }

    /// Commit the deferred final assistant row after the caller has checked the
    /// in-memory lifecycle/quota state. The store is opened per commit so the gateway
    /// does not share the worker's SQLite connection across threads.
    fn commit_gateway_assistant(
        &self,
        durable_session_id: &str,
        text: &str,
        usage: Option<&UsageRecord>,
    ) -> Result<(), AppError> {
        let store = self.open_store()?;
        store.append_messages_with_usage(
            durable_session_id,
            &[MessageInput::new("assistant", text, now_seconds())],
            usage,
        )?;
        Ok(())
    }

    fn commit_gateway_usage(
        &self,
        durable_session_id: &str,
        usage: &UsageRecord,
    ) -> Result<(), AppError> {
        self.open_store()?.record_usage(durable_session_id, usage)
    }

    fn open_store(&self) -> Result<SessionStore, AppError> {
        let home = ProfileHome {
            root: self.config.profile_home.clone(),
            home: self.config.profile_home.clone(),
            name: self.config.profile_id.clone(),
        };
        SessionStore::open(&home)
    }

    fn cancel_all_active_turns(&mut self) {
        for session in self.sessions.values_mut() {
            if let Some(turn) = session.active_turn.take() {
                turn.cancel.cancel();
            }
        }
    }

    /// Push a live title change to attached viewers: the oracle's `session.title` event
    /// (`{session_id, title}`) followed by the refreshed `session.info` projection.
    fn emit_session_title_update(&mut self, session_id: &str, title: &str) {
        self.emit_session_event(
            session_id,
            "session.title",
            json!({"session_id": session_id, "title": title}),
            None,
        );
        let info = self
            .sessions
            .get(session_id)
            .and_then(|session| serde_json::to_value(self.session_info_result(session)).ok());
        if let Some(info) = info {
            self.emit_session_event(session_id, "session.info", info, None);
        }
    }

    /// Mirror the oracle turn-start auto-title lane: write the instant derived title for an
    /// untitled session (or retry a derived placeholder through the third exchange), then return
    /// the bounded model-upgrade job for the caller to start after `message.start`.
    fn maybe_auto_title_for_turn(
        &mut self,
        session_id: &str,
        user_text: &str,
    ) -> AutoTitleTurnUpdate {
        let mut update = AutoTitleTurnUpdate::default();
        let Some((
            source,
            durable_session_id,
            current_title,
            auto_derived,
            hidden,
            prior_user_count,
        )) = self.sessions.get(session_id).map(|session| {
            (
                session.source.clone(),
                session.durable_session_id.clone(),
                session.title.clone(),
                session.auto_title_derived.clone(),
                session.hidden,
                session
                    .messages
                    .iter()
                    .filter(|message| message.role == "user")
                    .count(),
            )
        })
        else {
            return update;
        };
        if hidden || matches!(source.as_str(), "oneshot" | "tool" | "cron") {
            return update;
        }
        if !is_titleable_user_message(user_text) {
            return update;
        }
        let settings =
            load_title_generation_settings(&self.config.profile_home, &self.config.profile_id);
        if !settings.enabled {
            return update;
        }
        let is_untitled = current_title.is_empty() && auto_derived.is_none();
        let is_derived_retry = auto_derived.as_deref() == Some(current_title.as_str())
            && prior_user_count > 0
            && prior_user_count < 3;
        if !is_untitled && !is_derived_retry {
            return update;
        }
        let derived_title = if is_untitled {
            let Some(derived) = derive_session_title(user_text) else {
                return update;
            };
            let stored = self
                .open_store()
                .ok()
                .and_then(|store| {
                    store
                        .set_auto_title(&durable_session_id, &derived)
                        .ok()
                        .flatten()
                })
                .unwrap_or_else(|| derived.clone());
            if let Some(session) = self.sessions.get_mut(session_id) {
                session.title = stored.clone();
                session.auto_title_derived = Some(stored.clone());
                session.revision = session.revision.saturating_add(1);
                session.last_active_at = unix_timestamp();
            }
            update.event_title = Some(stored.clone());
            stored
        } else {
            current_title
        };
        if !settings.model_upgrade_enabled {
            return update;
        }
        if let Some(provider) = self.config.provider.clone() {
            update.upgrade = Some(AutoTitleUpgradeJob {
                provider,
                session_id: session_id.to_owned(),
                durable_session_id,
                derived_title,
                user_message: user_text.to_owned(),
                language: settings.language,
            });
        }
        update
    }

    /// Apply a validated model title only while the session still carries the exact derived
    /// placeholder this upgrade was started for, and not when the durable row was renamed by a
    /// user (or another process) in the meantime.
    fn apply_generated_title(&mut self, job: AutoTitleUpgradeJob, title: String) {
        let Some((durable_session_id, current_title, auto_derived)) =
            self.sessions.get(&job.session_id).map(|session| {
                (
                    session.durable_session_id.clone(),
                    session.title.clone(),
                    session.auto_title_derived.clone(),
                )
            })
        else {
            return;
        };
        if durable_session_id != job.durable_session_id
            || current_title != job.derived_title
            || auto_derived.as_deref() != Some(current_title.as_str())
        {
            return;
        }
        let stored = match self.open_store() {
            Ok(store) => {
                if let Ok(Some(row)) = store.get(&job.durable_session_id) {
                    if let Some(existing) = row.title.as_deref() {
                        if !existing.is_empty() && existing != job.derived_title {
                            return;
                        }
                    }
                }
                match store.set_auto_title(&job.durable_session_id, &title) {
                    Ok(Some(stored)) => stored,
                    _ => return,
                }
            }
            Err(_) => return,
        };
        let Some(session) = self.sessions.get_mut(&job.session_id) else {
            return;
        };
        if session.title != job.derived_title
            || session.auto_title_derived.as_deref() != Some(job.derived_title.as_str())
        {
            return;
        }
        session.title = stored.clone();
        session.auto_title_derived = None;
        session.revision = session.revision.saturating_add(1);
        session.last_active_at = unix_timestamp();
        self.emit_session_title_update(&job.session_id, &stored);
    }
}

/// Run one best-effort title upgrade off the turn worker: a single bounded auxiliary-style
/// provider call (thinking/temperature/response-format knobs are not exposed by the shared
/// provider seam; the prompt asks for JSON only). Any failure keeps the instant derived title.
fn spawn_auto_title_upgrade(state: &Arc<Mutex<GatewayState>>, job: AutoTitleUpgradeJob) {
    let state = Arc::clone(state);
    let _ = std::thread::Builder::new()
        .name("hermes-gw-title".to_owned())
        .spawn(move || {
            let Ok(provider) = job.provider.build_provider(job.provider.provider_timeout) else {
                return;
            };
            let snippet = build_session_title_input(&job.user_message);
            if snippet.trim().is_empty() {
                return;
            }
            let content = {
                let prompt = session_title_prompt(&job.language);
                let messages = [ProviderMessage::user(snippet)];
                let request = ProviderConversationRequest {
                    model: &job.provider.model,
                    messages: &messages,
                    mode: CompletionMode::NonStreaming,
                    system: Some(prompt.as_str()),
                };
                match provider.execute_conversation(&request) {
                    Ok(response) => response.content,
                    Err(_) => return,
                }
            };
            let Some(title) = extract_model_session_title(&content) else {
                return;
            };
            if is_provisional_session_title(&title) {
                return;
            }
            let mut state = match state.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            state.apply_generated_title(job, title);
        });
}

/// Validate every supplied `submission_id` / `input_id` against the session's existing
/// receipt table. Each supplied identifier that already exists must describe the same
/// frozen request and the same admission; otherwise the call conflicts on that field.
/// Both the validation and the subsequent insert run under the same gateway-state lock,
/// so an alias is never admitted twice or overwritten.
fn submission_alias_match(
    session: &SessionRecord,
    submission_id: Option<&str>,
    input_id: Option<&str>,
    frozen_params: &Value,
) -> Result<Option<AdmissionStatus>, &'static str> {
    let mut matched: Option<&AdmissionStatus> = None;
    for (field, identifier) in [("submission_id", submission_id), ("input_id", input_id)] {
        let Some(identifier) = identifier else {
            continue;
        };
        let Some(existing) = session.submissions.get(identifier) else {
            continue;
        };
        if &existing.frozen_params != frozen_params {
            return Err(field);
        }
        if let Some(current) = matched {
            if current.admission_id != existing.receipt.admission_id {
                return Err(field);
            }
        } else {
            matched = Some(&existing.receipt);
        }
    }
    Ok(matched.cloned())
}

/// Bind any supplied alias that did not exist to the receipt it just replayed. The
/// caller has already validated every existing alias under the same lock; vacant
/// insertion cannot overwrite one.
fn bind_missing_submission_aliases(
    session: &mut SessionRecord,
    submission_id: Option<&str>,
    input_id: Option<&str>,
    frozen_params: &Value,
    receipt: &AdmissionStatus,
) {
    let admission_input = input_id
        .or(submission_id)
        .filter(|value| !value.is_empty())
        .unwrap_or_default()
        .to_owned();
    for identifier in [submission_id, input_id].into_iter().flatten() {
        session
            .submissions
            .entry(identifier.to_owned())
            .or_insert_with(|| StoredSubmission {
                frozen_params: frozen_params.clone(),
                receipt: receipt.clone(),
                input_id: admission_input.clone(),
                result_text: None,
                usage: None,
            });
    }
}

fn bounded_failure(message: &str) -> String {
    message.chars().take(MAX_GATEWAY_FAILURE_BYTES).collect()
}

/// One detached provider turn. The gateway event loop only enqueues this job; the worker
/// owns the durable store, provider socket, and tool loop. Its terminal state is committed
/// back under the gateway lock exactly once, if the session and generation still match.
fn run_gateway_turn(job: GatewayTurnJob) {
    let finish =
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| execute_gateway_turn(&job)))
            .unwrap_or_else(|_| GatewayTurnFinish::Failed {
                reason: "internal_error".to_owned(),
                message: "provider turn worker panicked".to_owned(),
            });
    let state_arc = Arc::clone(&job.state);
    let mut state = match state_arc.lock() {
        Ok(state) => state,
        Err(poisoned) => poisoned.into_inner(),
    };
    let followup = state.finish_gateway_turn(
        &state_arc,
        &job.session_id,
        job.execution_generation,
        &job.admission_id,
        finish,
    );
    drop(state);
    if let Some(followup) = followup {
        let state = Arc::clone(&followup.state);
        let session_id = followup.session_id.clone();
        let execution_generation = followup.execution_generation;
        let admission_id = followup.admission_id.clone();
        match std::thread::Builder::new()
            .name("hermes-gw-turn".to_owned())
            .spawn(move || run_gateway_turn(followup))
        {
            Ok(_) => {}
            Err(_) => {
                let mut state = match state.lock() {
                    Ok(state) => state,
                    Err(poisoned) => poisoned.into_inner(),
                };
                let _ = state.finish_gateway_turn(
                    &state_arc,
                    &session_id,
                    execution_generation,
                    &admission_id,
                    GatewayTurnFinish::Failed {
                        reason: "provider_turn_worker_unavailable".to_owned(),
                        message: "follow-up turn worker unavailable".to_owned(),
                    },
                );
            }
        }
    }
}

fn execute_gateway_turn(job: &GatewayTurnJob) -> GatewayTurnFinish {
    // A cancellation observed here still runs one bounded setup pass: the input the caller was
    // admitted for must reach the durable transcript before the turn is reported cancelled.
    // `run_tool_turn` observes the token at its first round boundary, so no provider call or
    // tool side effect follows a stop.
    match execute_gateway_turn_inner(job) {
        Ok((text, usage, cache_miss)) => GatewayTurnFinish::Completed {
            text,
            usage: Some(usage),
            cache_miss,
        },
        Err(_error) if job.cancel.is_cancelled() => GatewayTurnFinish::Cancelled {
            reason: "cancelled".to_owned(),
        },
        Err(AppError::Deadline(message)) => {
            let provider_name = job
                .provider
                .provider
                .clone()
                .unwrap_or_else(|| "custom".to_owned());
            let scope = crate::provider_log::provider_scope(&provider_name, &job.provider.base_url);
            let visible = crate::provider_log::format_provider_error(
                &provider_name,
                &job.provider.base_url,
                &message,
            );
            crate::provider_log::log_provider_error(
                &job.profile_home,
                &job.profile_id,
                &job.session_id,
                &job.durable_session_id,
                &provider_name,
                &job.provider.model,
                &job.provider.base_url,
                "timeout",
                scope,
                crate::provider_log::status_from_message(&message),
                &visible,
                &message,
            );
            GatewayTurnFinish::Failed {
                reason: "timeout".to_owned(),
                message: visible,
            }
        }
        Err(AppError::InvalidInput(message)) if message.contains("tool loop cancelled") => {
            GatewayTurnFinish::Cancelled {
                reason: "cancelled".to_owned(),
            }
        }
        Err(AppError::Provider(message)) => {
            let lower = message.to_ascii_lowercase();
            let reason = if lower.contains("timed out")
                || lower.contains("timeout")
                || lower.contains("deadline")
                || lower.contains("elapsed")
            {
                "timeout"
            } else {
                "provider_error"
            };
            let provider_name = job
                .provider
                .provider
                .clone()
                .unwrap_or_else(|| "custom".to_owned());
            let scope = crate::provider_log::provider_scope(&provider_name, &job.provider.base_url);
            let visible = crate::provider_log::format_provider_error(
                &provider_name,
                &job.provider.base_url,
                &message,
            );
            crate::provider_log::log_provider_error(
                &job.profile_home,
                &job.profile_id,
                &job.session_id,
                &job.durable_session_id,
                &provider_name,
                &job.provider.model,
                &job.provider.base_url,
                reason,
                scope,
                crate::provider_log::status_from_message(&message),
                &visible,
                &message,
            );
            GatewayTurnFinish::Failed {
                reason: reason.to_owned(),
                message: visible,
            }
        }
        Err(AppError::Persistence(error)) => GatewayTurnFinish::Failed {
            reason: "persistence_error".to_owned(),
            message: error.to_string(),
        },
        Err(error) => GatewayTurnFinish::Failed {
            reason: "turn_error".to_owned(),
            message: error.to_string(),
        },
    }
}

fn execute_gateway_turn_inner(
    job: &GatewayTurnJob,
) -> Result<(String, UsageRecord, Option<Value>), AppError> {
    let home = ProfileHome {
        root: job.profile_home.clone(),
        home: job.profile_home.clone(),
        name: job.profile_id.clone(),
    };
    home.ensure()?;
    let store = SessionStore::open(&home)?;
    if store.get(&job.durable_session_id)?.is_none() {
        store.create_session_with_id(
            &job.durable_session_id,
            &job.profile_id,
            &job.provider.model,
            (!job.title.is_empty()).then_some(job.title.as_str()),
            now_seconds(),
        )?;
    }
    let host = {
        let mut state = job
            .state
            .lock()
            .map_err(|_| AppError::Gateway("gateway state unavailable".to_owned()))?;
        state
            .interactive_host_at_generation(
                &job.subject,
                &job.session_id,
                job.execution_generation,
                Arc::clone(&job.state),
            )
            .map_err(|error| {
                AppError::Gateway(format!("interactive host binding failed: {error}"))
            })?
    };
    let runtime = if job.toolsets.is_empty() {
        // Ordinary desktop/webapp/gui sessions get the same production tool surface as the
        // CLI: files, terminal, web, memory, skills, cron, delegation, and profile tools.
        ToolRuntime::production_for_home(home.clone())
    } else {
        // Explicit bounded capabilities keep their negotiated least-privilege surface.
        let code_config = CodeExecutionConfig::from_env()
            .with_default_workspace_root(home.home.join("execute-code"));
        let mut registry =
            gateway_registry_for_toolsets_with_code_config(&job.toolsets, code_config).map_err(
                |error| AppError::Gateway(format!("capability registry unavailable: {error}")),
            )?;
        crate::secure_input::register_if_installed(&mut registry, &home.home).map_err(|error| {
            AppError::Gateway(format!("secure-input plugin unavailable: {error}"))
        })?;
        ToolRuntime::from_registry_with_limits(registry, DispatchLimits::default())
            .map_err(|error| AppError::Gateway(format!("tool runtime unavailable: {error}")))?
            .with_profile_home(Arc::new(home.clone()))
    };
    let runtime = runtime.with_interactive_host(host);
    let agent = Agent::open_with_registry_and_tools(
        home,
        job.provider.route(),
        default_provider_registry(),
        runtime,
    )?;
    let provider = job.provider.build_provider(job.provider.turn_timeout)?;
    let tool_round_fence: Arc<dyn ToolRoundCommitFence> = Arc::new(GatewayToolRoundFence {
        state: Arc::clone(&job.state),
        session_id: job.session_id.clone(),
        durable_session_id: job.durable_session_id.clone(),
        execution_generation: job.execution_generation,
        admission_id: job.admission_id.clone(),
    });
    let options = AgentToolOptions {
        scope: Scope::Local,
        cancel: Some(job.cancel.clone()),
        max_rounds: GATEWAY_MAX_TOOL_ROUNDS,
        max_calls: GATEWAY_MAX_TOOL_CALLS,
        max_calls_per_round: GATEWAY_MAX_TOOL_CALLS_PER_ROUND,
        timeout: Some(job.provider.turn_timeout),
        deadline: Some(Instant::now() + job.provider.turn_timeout),
        defer_final_assistant_commit: true,
        tool_round_fence: Some(tool_round_fence),
    };
    let result = if job.stream_deltas {
        agent.chat_existing_with_tools_options_and_provider_current_turn_with_usage_streaming(
            &job.durable_session_id,
            &job.text,
            provider.as_ref(),
            &options,
            &mut |event| emit_gateway_delta(job, event),
        )
    } else {
        agent.chat_existing_with_tools_options_and_provider_current_turn_with_usage(
            &job.durable_session_id,
            &job.text,
            provider.as_ref(),
            &options,
        )
    };
    let (text, usage) = result?;
    Ok((text, usage, agent.prompt_cache_miss()))
}

/// Forward one provider text delta to attached desktop viewers as `message.delta`.
///
/// The gateway lock serializes this with cancellation, redirect claims, and turn settlement;
/// a delta is appended only while this exact admission/generation is still the live turn and
/// has not already been claimed terminal.
fn emit_gateway_delta(job: &GatewayTurnJob, event: TurnEvent) -> Result<(), AppError> {
    let TurnEvent::TextDelta { text } = event else {
        return Ok(());
    };
    if text.is_empty() {
        return Ok(());
    }
    let mut state = match job.state.lock() {
        Ok(state) => state,
        Err(poisoned) => poisoned.into_inner(),
    };
    let admitted = state.sessions.get(&job.session_id).is_some_and(|session| {
        session.execution_generation == job.execution_generation
            && session.active_turn.as_ref().is_some_and(|turn| {
                turn.admission_id == job.admission_id
                    && turn.execution_generation == job.execution_generation
                    && !turn.cancel.is_cancelled()
            })
            && !session.submissions.values().any(|submission| {
                submission.receipt.admission_id == job.admission_id
                    && submission.receipt.status == "terminal"
            })
    });
    if admitted {
        state.emit_session_event(
            &job.session_id,
            "message.delta",
            json!({"text": text}),
            Some(job.admission_id.clone()),
        );
    }
    Ok(())
}

fn event_frame(event: CanonicalReplayEvent) -> GatewayEvent {
    let payload = event
        .payload
        .iter()
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect::<BTreeMap<_, _>>();
    GatewayEvent {
        jsonrpc: "2.0".to_owned(),
        method: "event".to_owned(),
        params: GatewayEventParams {
            event_type: event.event_type,
            payload: Value::Object(payload.into_iter().collect()),
            extra: {
                let mut extra = BTreeMap::new();
                extra.insert("session_id".to_owned(), Value::String(event.session_id));
                extra.insert("replay_epoch".to_owned(), Value::String(event.replay_epoch));
                extra.insert("seq".to_owned(), Value::Number(event.seq.into()));
                if let Some(authority_epoch) = event.authority_epoch {
                    extra.insert(
                        "authority_epoch".to_owned(),
                        Value::Number(authority_epoch.into()),
                    );
                }
                if let Some(execution_generation) = event.execution_generation {
                    extra.insert(
                        "execution_generation".to_owned(),
                        Value::Number(execution_generation.into()),
                    );
                }
                if let Some(admission_id) = event.admission_id {
                    extra.insert("admission_id".to_owned(), Value::String(admission_id));
                }
                extra
            },
        },
    }
}

// ── Capability surfaces ─────────────────────────────────────────────────────────────────────
//
// These verbs expose capability the crate already owns: the cron job store, the kanban board,
// the built-in memory stores, the workspace-confined file tools, and the durable session
// transcript. Mutations and reads that a registered tool already implements dispatch through
// that tool (`cronjob_manage`, `kanban_*`, `memory`, `read_file`) exactly like `hermes <cmd>`
// does; the gateway never opens those stores itself. The remaining reads hit the same
// `SessionStore` methods the session kernel uses. None of these verbs creates a live session.

const MAX_HISTORY_PAGE_DEFAULT: u64 = 100;
const MAX_HISTORY_PAGE_LIMIT: u64 = 500;
/// Byte budget for one `session.history` page. The wire frame cap is 512 KiB; a page stays
/// well below it even when individual rows carry tool payloads.
const MAX_HISTORY_PAGE_BYTES: usize = 256 * 1024;
/// One transcript row is cut at this many UTF-8 bytes and marked `text_truncated`.
const MAX_HISTORY_MESSAGE_BYTES: usize = 32 * 1024;
const MAX_MEMORY_STORE_BYTES: u64 = 1024 * 1024;
const MAX_SEARCH_QUERY_CHARS: usize = 2048;
const DEFAULT_SESSION_SEARCH_RESULTS: u64 = 10;
const MAX_SESSION_SEARCH_RESULTS: u64 = 50;
const DEFAULT_KANBAN_LIMIT: u64 = 50;
const MAX_KANBAN_LIMIT: u64 = 200;

fn is_surface_method(method: &str) -> bool {
    compat::is_compat_method(method)
        || delta::is_delta_method(method)
        || matches!(
            method,
            "cron.list"
                | "cron.show"
                | "cron.pause"
                | "cron.resume"
                | "cron.remove"
                | "cron.run"
                | "kanban.boards"
                | "kanban.list"
                | "kanban.show"
                | "memory.list"
                | "memory.add"
                | "memory.remove"
                | "files.list"
                | "files.read"
                | "session.history"
                | "session.search"
                | "session.prune"
        )
}

fn dispatch_surface_request(
    state: &Arc<Mutex<GatewayState>>,
    connection: &ConnectionContext,
    request: JsonRpcRequest,
) -> DispatchOutcome {
    let id = request.id.clone();
    let method = request.method;
    let config = match state.lock() {
        Ok(state) => state.config.clone(),
        Err(_) => {
            return DispatchOutcome {
                response: Some(storage_unavailable(id)),
                events: Vec::new(),
            }
        }
    };
    if compat::is_compat_method(&method) {
        let outcome = compat::dispatch(
            state,
            &config,
            connection,
            id.clone(),
            &method,
            request.params.unwrap_or(Value::Null),
        );
        return match outcome {
            Ok((response, events)) => DispatchOutcome {
                response: Some(response),
                events,
            },
            Err(response) => DispatchOutcome {
                response: Some(response),
                events: Vec::new(),
            },
        };
    }
    if delta::is_delta_method(&method) {
        let outcome = delta::dispatch(
            &method,
            &config,
            connection,
            id.clone(),
            request.params.unwrap_or(Value::Null),
        );
        return DispatchOutcome {
            response: Some(match outcome {
                Ok(response) => response,
                Err(response) => response,
            }),
            events: Vec::new(),
        };
    }
    let result = match method.as_str() {
        "cron.list" => typed_params_strict::<CronListParams>(&id, request.params)
            .and_then(|params| surface_cron_list(&config, connection, id.clone(), params)),
        "cron.show" => typed_params_strict::<CronJobParams>(&id, request.params)
            .and_then(|params| surface_cron_show(&config, connection, id.clone(), params)),
        "cron.pause" => {
            typed_params_strict::<CronJobParams>(&id, request.params).and_then(|params| {
                surface_cron_action(&config, connection, id.clone(), params, "pause")
            })
        }
        "cron.resume" => {
            typed_params_strict::<CronJobParams>(&id, request.params).and_then(|params| {
                surface_cron_action(&config, connection, id.clone(), params, "resume")
            })
        }
        "cron.remove" => {
            typed_params_strict::<CronJobParams>(&id, request.params).and_then(|params| {
                surface_cron_action(&config, connection, id.clone(), params, "remove")
            })
        }
        "cron.run" => typed_params_strict::<CronJobParams>(&id, request.params)
            .and_then(|params| surface_cron_action(&config, connection, id.clone(), params, "run")),
        "kanban.boards" => typed_params_strict::<KanbanBoardsParams>(&id, request.params)
            .and_then(|params| surface_kanban_boards(&config, connection, id.clone(), params)),
        "kanban.list" => typed_params_strict::<KanbanListParams>(&id, request.params)
            .and_then(|params| surface_kanban_list(&config, connection, id.clone(), params)),
        "kanban.show" => typed_params_strict::<KanbanShowParams>(&id, request.params)
            .and_then(|params| surface_kanban_show(&config, connection, id.clone(), params)),
        "memory.list" => typed_params_strict::<MemoryListParams>(&id, request.params)
            .and_then(|params| surface_memory_list(&config, connection, id.clone(), params)),
        "memory.add" => typed_params_strict::<MemoryAddParams>(&id, request.params)
            .and_then(|params| surface_memory_add(&config, connection, id.clone(), params)),
        "memory.remove" => typed_params_strict::<MemoryRemoveParams>(&id, request.params)
            .and_then(|params| surface_memory_remove(&config, connection, id.clone(), params)),
        "files.list" => typed_params_strict::<FilesListParams>(&id, request.params)
            .and_then(|params| surface_files_list(&config, connection, id.clone(), params)),
        "files.read" => typed_params_strict::<FilesReadParams>(&id, request.params)
            .and_then(|params| surface_files_read(&config, connection, id.clone(), params)),
        "session.history" => typed_params_strict::<SessionHistoryParams>(&id, request.params)
            .and_then(|params| {
                surface_session_history(state, &config, connection, id.clone(), params)
            }),
        "session.search" => typed_params_strict::<SessionSearchParams>(&id, request.params)
            .and_then(|params| {
                surface_session_search(state, &config, connection, id.clone(), params)
            }),
        "session.prune" => typed_params_strict::<SessionPruneParams>(&id, request.params)
            .and_then(|params| surface_session_prune(&config, connection, id.clone(), params)),
        other => Err(error_response(
            id.clone(),
            -32601,
            &format!("unknown method: {other}"),
            None,
        )),
    };
    DispatchOutcome {
        response: Some(match result {
            Ok(response) => response,
            Err(response) => response,
        }),
        events: Vec::new(),
    }
}

fn authorize_grant(
    config: &GatewayConfig,
    connection: &ConnectionContext,
    id: &JsonRpcId,
    capability: &str,
) -> Result<(), JsonRpcResponse> {
    if connection.grant.profile_id != config.profile_id
        || !connection
            .grant
            .capabilities
            .iter()
            .any(|value| value == capability)
    {
        return Err(error_response(
            id.clone(),
            INVALID_PARAMS_CODE,
            "permission_denied",
            Some(json!({"reason": "permission_denied"})),
        ));
    }
    Ok(())
}

fn check_grant_profile(
    config: &GatewayConfig,
    connection: &ConnectionContext,
    requested: Option<&str>,
    id: &JsonRpcId,
) -> Result<(), JsonRpcResponse> {
    if connection.grant.profile_id != config.profile_id
        || requested.is_some_and(|profile| profile != config.profile_id)
    {
        Err(error_response(
            id.clone(),
            INVALID_PARAMS_CODE,
            "profile_mismatch",
            Some(json!({"reason": "profile_mismatch"})),
        ))
    } else {
        Ok(())
    }
}

fn gateway_provider_config_for_home(home: &ProfileHome) -> Option<GatewayProviderConfig> {
    let route = crate::web_server::configured_provider_route(home)?;
    let base_url = route.base_url.clone();
    gateway_provider_config_for_route_with_base(home, &route.provider, route.model, base_url)
}

fn gateway_provider_config_for_route(
    home: &ProfileHome,
    provider: &str,
    model: &str,
) -> Option<GatewayProviderConfig> {
    gateway_provider_config_for_route_with_base(home, provider, model.to_owned(), None)
}

fn gateway_provider_config_for_route_with_base(
    home: &ProfileHome,
    provider: &str,
    model: String,
    base_url: Option<String>,
) -> Option<GatewayProviderConfig> {
    let custom_entry = crate::custom_endpoints::provider_entry(home, provider);
    let base_url = base_url
        .or_else(|| {
            custom_entry
                .as_ref()
                .and_then(|entry| entry.get("base_url").and_then(Value::as_str))
                .map(str::to_owned)
        })
        .or_else(|| crate::provider::runtime::configured_provider_base_url(home, provider))
        .or_else(|| crate::provider::runtime::default_base_url(provider))
        .unwrap_or_default();
    if base_url.trim().is_empty() || model.trim().is_empty() {
        return None;
    }
    let resolved = crate::provider::runtime::resolve_auth(home, provider, &base_url);
    let keyless = custom_entry.is_some()
        || matches!(
            crate::provider::runtime::canonical_provider(provider).as_str(),
            "custom" | "ollama" | "ollama-cloud" | "lmstudio" | "vertex" | "bedrock"
        );
    let api_key = match resolved {
        Ok((key, _)) if key.is_some() || keyless => key,
        Ok(_) => None,
        Err(_) if keyless => None,
        Err(_) => return None,
    };
    Some(
        GatewayProviderConfig::new(base_url, model)
            .with_provider(provider)
            .with_profile_home(home.clone())
            .with_api_key(api_key),
    )
}

fn profile_home_from_config(config: &GatewayConfig) -> ProfileHome {
    ProfileHome {
        root: config.profile_home.clone(),
        home: config.profile_home.clone(),
        name: config.profile_id.clone(),
    }
}

fn profile_tool_runtime(config: &GatewayConfig) -> ToolRuntime {
    ToolRuntime::production_for_home(profile_home_from_config(config))
        .without_background_processes()
}

fn dispatch_surface_tool(
    runtime: &ToolRuntime,
    tool: &str,
    arguments: &Value,
) -> ToolDispatchOutcome {
    runtime.dispatch(
        DispatchRequest::new(tool, &arguments.to_string())
            .scope(Scope::Local)
            .timeout(MAX_TOOL_TIMEOUT),
    )
}

fn surface_not_found(id: &JsonRpcId, details: impl Into<String>) -> JsonRpcResponse {
    error_response(
        id.clone(),
        INVALID_PARAMS_CODE,
        "not_found",
        Some(json!({"reason": "not_found", "details": details.into()})),
    )
}

fn surface_tool_failure(
    id: &JsonRpcId,
    tool: &str,
    code: &str,
    message: String,
    status: ToolDispatchStatus,
) -> JsonRpcResponse {
    match status {
        ToolDispatchStatus::Timeout => error_response(
            id.clone(),
            INTERNAL_ERROR_CODE,
            "internal_error",
            Some(json!({"reason": "tool_timeout", "tool": tool})),
        ),
        ToolDispatchStatus::Cancelled => error_response(
            id.clone(),
            INTERNAL_ERROR_CODE,
            "internal_error",
            Some(json!({"reason": "tool_cancelled", "tool": tool})),
        ),
        _ if code == "not_implemented" => error_response(
            id.clone(),
            INVALID_PARAMS_CODE,
            "invalid_params",
            Some(json!({
                "reason": "not_implemented",
                "tool": tool,
                "details": message
            })),
        ),
        _ if code == "internal" => error_response(
            id.clone(),
            INTERNAL_ERROR_CODE,
            "internal_error",
            Some(json!({
                "reason": "tool_failure",
                "tool": tool,
                "details": message
            })),
        ),
        // Handler refusals (`read_file` path safety, credential denials, store drift) and
        // argument rejections are client-visible domain errors, exactly as the CLI's
        // `tool_call` reports them. A missing task/job keeps the not_found shape.
        _ if matches!(
            code,
            "handler_error"
                | "invalid_arguments"
                | "missing_argument"
                | "unknown_argument"
                | "argument_type"
                | "argument_range"
                | "argument_limit"
        ) =>
        {
            surface_domain_failure(id, tool, message)
        }
        _ => error_response(
            id.clone(),
            INVALID_PARAMS_CODE,
            "invalid_params",
            Some(json!({
                "reason": "invalid_params",
                "tool": tool,
                "details": message
            })),
        ),
    }
}

/// A tool's own success:false refusal (a store/domain rejection, not a dispatch failure).
/// Missing jobs/entries/tasks keep the gateway's not_found shape; everything else is an
/// invalid request with the tool's message preserved.
fn surface_domain_failure(id: &JsonRpcId, tool: &str, message: String) -> JsonRpcResponse {
    let lower = message.to_ascii_lowercase();
    if lower.contains("not found")
        || lower.contains("no entry matched")
        || lower.contains("unknown task")
    {
        return error_response(
            id.clone(),
            INVALID_PARAMS_CODE,
            "not_found",
            Some(json!({
                "reason": "not_found",
                "tool": tool,
                "details": message
            })),
        );
    }
    error_response(
        id.clone(),
        INVALID_PARAMS_CODE,
        "invalid_params",
        Some(json!({
            "reason": "invalid_params",
            "tool": tool,
            "details": message
        })),
    )
}

fn surface_tool_result(
    id: &JsonRpcId,
    tool: &str,
    outcome: ToolDispatchOutcome,
) -> Result<Value, JsonRpcResponse> {
    if outcome.truncated {
        return Err(error_response(
            id.clone(),
            INTERNAL_ERROR_CODE,
            "internal_error",
            Some(json!({"reason": "result_too_large", "tool": tool})),
        ));
    }
    let value: Value = serde_json::from_str(&outcome.content).map_err(|_| {
        error_response(
            id.clone(),
            INTERNAL_ERROR_CODE,
            "internal_error",
            Some(json!({"reason": "invalid_tool_result", "tool": tool})),
        )
    })?;
    if outcome.status != ToolDispatchStatus::Ok {
        let message = value
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("tool execution failed")
            .to_owned();
        let code = value.get("code").and_then(Value::as_str).unwrap_or("");
        return Err(surface_tool_failure(
            id,
            tool,
            code,
            message,
            outcome.status,
        ));
    }
    if value.get("success").and_then(Value::as_bool) == Some(false) {
        let message = value
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("tool call failed")
            .to_owned();
        return Err(surface_domain_failure(id, tool, message));
    }
    Ok(value)
}

// ── cron ────────────────────────────────────────────────────────────────────────────────────

fn surface_cron_list(
    config: &GatewayConfig,
    connection: &ConnectionContext,
    id: JsonRpcId,
    params: CronListParams,
) -> Result<JsonRpcResponse, JsonRpcResponse> {
    authorize_grant(config, connection, &id, "session:read")?;
    check_grant_profile(config, connection, params.profile.as_deref(), &id)?;
    let runtime = profile_tool_runtime(config);
    let outcome = dispatch_surface_tool(&runtime, "cronjob_manage", &json!({"action": "list"}));
    let value = surface_tool_result(&id, "cronjob_manage", outcome)?;
    Ok(success_response(id, value))
}

fn surface_cron_show(
    config: &GatewayConfig,
    connection: &ConnectionContext,
    id: JsonRpcId,
    params: CronJobParams,
) -> Result<JsonRpcResponse, JsonRpcResponse> {
    authorize_grant(config, connection, &id, "session:read")?;
    check_grant_profile(config, connection, params.profile.as_deref(), &id)?;
    if params.job_id.trim().is_empty() {
        return Err(invalid_params_field(
            id,
            "job_id",
            "job_id must not be empty",
        ));
    }
    let runtime = profile_tool_runtime(config);
    let outcome = dispatch_surface_tool(&runtime, "cronjob_manage", &json!({"action": "list"}));
    let value = surface_tool_result(&id, "cronjob_manage", outcome)?;
    let jobs = value
        .get("jobs")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let job = resolve_cron_job(&id, &jobs, params.job_id.trim())?;
    Ok(success_response(id, json!({"job": job})))
}

fn resolve_cron_job(
    id: &JsonRpcId,
    jobs: &[Value],
    reference: &str,
) -> Result<Value, JsonRpcResponse> {
    if let Some(job) = jobs
        .iter()
        .find(|job| job.get("job_id").and_then(Value::as_str) == Some(reference))
    {
        return Ok(job.clone());
    }
    let lower = reference.to_lowercase();
    let matches = jobs
        .iter()
        .filter(|job| {
            job.get("name")
                .and_then(Value::as_str)
                .is_some_and(|name| name.to_lowercase() == lower)
        })
        .cloned()
        .collect::<Vec<_>>();
    match matches.as_slice() {
        [job] => Ok(job.clone()),
        [] => Err(surface_not_found(
            id,
            format!("cron job '{reference}' not found"),
        )),
        _ => {
            let ids = matches
                .iter()
                .filter_map(|job| job.get("job_id").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join(", ");
            Err(invalid_params_field(
                id.clone(),
                "job_id",
                &format!(
                    "job reference '{reference}' is ambiguous; matches {} jobs: {ids}",
                    matches.len()
                ),
            ))
        }
    }
}

fn surface_cron_action(
    config: &GatewayConfig,
    connection: &ConnectionContext,
    id: JsonRpcId,
    params: CronJobParams,
    action: &str,
) -> Result<JsonRpcResponse, JsonRpcResponse> {
    authorize_grant(config, connection, &id, "session:control")?;
    check_grant_profile(config, connection, params.profile.as_deref(), &id)?;
    if params.job_id.trim().is_empty() {
        return Err(invalid_params_field(
            id,
            "job_id",
            "job_id must not be empty",
        ));
    }
    let runtime = profile_tool_runtime(config);
    let outcome = dispatch_surface_tool(
        &runtime,
        "cronjob_manage",
        &json!({"action": action, "job_id": params.job_id.trim()}),
    );
    let value = surface_tool_result(&id, "cronjob_manage", outcome)?;
    Ok(success_response(id, value))
}

// ── kanban ──────────────────────────────────────────────────────────────────────────────────

fn surface_kanban_boards(
    config: &GatewayConfig,
    connection: &ConnectionContext,
    id: JsonRpcId,
    params: KanbanBoardsParams,
) -> Result<JsonRpcResponse, JsonRpcResponse> {
    authorize_grant(config, connection, &id, "session:read")?;
    check_grant_profile(config, connection, params.profile.as_deref(), &id)?;
    let home = profile_home_from_config(config);
    let db_path = home.home.join("kanban.db");
    let exists = fs::symlink_metadata(&db_path)
        .map(|metadata| metadata.is_file())
        .unwrap_or(false);
    let board = json!({
        "slug": "default",
        "name": "Default",
        "db_path": db_path.to_string_lossy(),
        "current": true,
        "archived": false,
        "exists": exists,
    });
    Ok(success_response(
        id,
        json!({"boards": [board], "current": "default", "count": 1}),
    ))
}

fn surface_check_board(id: &JsonRpcId, board: Option<&str>) -> Result<(), JsonRpcResponse> {
    match board {
        None | Some("default") => Ok(()),
        Some(other) => Err(invalid_params_field(
            id.clone(),
            "board",
            &format!(
                "unknown board '{other}': this runtime serves the profile's default board only"
            ),
        )),
    }
}

fn kanban_board_exists(home: &ProfileHome) -> bool {
    fs::symlink_metadata(home.home.join("kanban.db"))
        .map(|metadata| metadata.is_file())
        .unwrap_or(false)
}

fn surface_kanban_list(
    config: &GatewayConfig,
    connection: &ConnectionContext,
    id: JsonRpcId,
    params: KanbanListParams,
) -> Result<JsonRpcResponse, JsonRpcResponse> {
    authorize_grant(config, connection, &id, "session:read")?;
    check_grant_profile(config, connection, params.profile.as_deref(), &id)?;
    surface_check_board(&id, params.board.as_deref())?;
    let limit = params.limit.unwrap_or(DEFAULT_KANBAN_LIMIT);
    if !(1..=MAX_KANBAN_LIMIT).contains(&limit) {
        return Err(invalid_params_field(
            id,
            "limit",
            "limit must be between 1 and 200",
        ));
    }
    let home = profile_home_from_config(config);
    if !kanban_board_exists(&home) {
        // The tool bootstraps an empty board on first read. A read path must not create the
        // database, so answer with the same empty-board shape without opening it.
        return Ok(success_response(
            id,
            json!({
                "tasks": [],
                "count": 0,
                "limit": limit,
                "truncated": false,
                "next_limit": Value::Null,
                "promoted": 0,
            }),
        ));
    }
    let mut arguments = Map::new();
    if let Some(value) = params.assignee {
        arguments.insert("assignee".to_owned(), json!(value));
    }
    if let Some(value) = params.status {
        arguments.insert("status".to_owned(), json!(value));
    }
    if let Some(value) = params.tenant {
        arguments.insert("tenant".to_owned(), json!(value));
    }
    if let Some(value) = params.include_archived {
        arguments.insert("include_archived".to_owned(), json!(value));
    }
    arguments.insert("limit".to_owned(), json!(limit));
    let runtime = profile_tool_runtime(config);
    let outcome = dispatch_surface_tool(&runtime, "kanban_list", &Value::Object(arguments));
    let value = surface_tool_result(&id, "kanban_list", outcome)?;
    Ok(success_response(id, value))
}

fn surface_kanban_show(
    config: &GatewayConfig,
    connection: &ConnectionContext,
    id: JsonRpcId,
    params: KanbanShowParams,
) -> Result<JsonRpcResponse, JsonRpcResponse> {
    authorize_grant(config, connection, &id, "session:read")?;
    check_grant_profile(config, connection, params.profile.as_deref(), &id)?;
    surface_check_board(&id, params.board.as_deref())?;
    let home = profile_home_from_config(config);
    if !kanban_board_exists(&home) {
        return Err(surface_not_found(
            &id,
            format!("kanban task '{}' not found", params.task_id),
        ));
    }
    let runtime = profile_tool_runtime(config);
    let outcome =
        dispatch_surface_tool(&runtime, "kanban_show", &json!({"task_id": params.task_id}));
    let value = surface_tool_result(&id, "kanban_show", outcome)?;
    Ok(success_response(id, value))
}

// ── memory ──────────────────────────────────────────────────────────────────────────────────

fn surface_memory_target(
    id: &JsonRpcId,
    target: Option<&str>,
) -> Result<&'static str, JsonRpcResponse> {
    match target.unwrap_or("memory") {
        "memory" => Ok("memory"),
        "user" => Ok("user"),
        other => Err(invalid_params_field(
            id.clone(),
            "target",
            &format!("unknown memory target '{other}'; expected 'memory' or 'user'"),
        )),
    }
}

fn memory_store_path(home: &ProfileHome, target: &str) -> PathBuf {
    home.home.join("memories").join(if target == "user" {
        "USER.md"
    } else {
        "MEMORY.md"
    })
}

/// Read-only mirror of the memory tool's store contract: same delimiter, BOM strip, trim,
/// and first-wins dedupe. The tool has no read action, so `memory.list` reads the store the
/// tool owns without ever writing it.
fn read_memory_entries(home: &ProfileHome, target: &str) -> Result<Vec<String>, String> {
    let path = memory_store_path(home, target);
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(format!("cannot stat {}: {error}", path.display())),
    };
    if metadata.file_type().is_symlink() {
        return Err(format!(
            "refusing to follow symlinked memory store {}",
            path.display()
        ));
    }
    if !metadata.is_file() {
        return Err(format!("{} is not a regular file", path.display()));
    }
    if metadata.len() > MAX_MEMORY_STORE_BYTES {
        return Err(format!(
            "memory store {} exceeds the {}-byte read cap",
            path.display(),
            MAX_MEMORY_STORE_BYTES
        ));
    }
    let text = fs::read_to_string(&path)
        .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    let mut seen = BTreeSet::new();
    let mut entries = Vec::new();
    for part in text.split("\n§\n") {
        let entry = part.strip_prefix('\u{feff}').unwrap_or(part).trim();
        if entry.is_empty() {
            continue;
        }
        let entry = entry.to_owned();
        if seen.insert(entry.clone()) {
            entries.push(entry);
        }
    }
    Ok(entries)
}

fn surface_memory_list(
    config: &GatewayConfig,
    connection: &ConnectionContext,
    id: JsonRpcId,
    params: MemoryListParams,
) -> Result<JsonRpcResponse, JsonRpcResponse> {
    authorize_grant(config, connection, &id, "session:read")?;
    check_grant_profile(config, connection, params.profile.as_deref(), &id)?;
    let target = surface_memory_target(&id, params.target.as_deref())?;
    let home = profile_home_from_config(config);
    let entries = read_memory_entries(&home, target)
        .map_err(|details| invalid_params_field(id.clone(), "target", &details))?;
    let count = entries.len();
    let chars = entries.join("\n§\n").chars().count();
    let limit = if target == "user" { 1375 } else { 2200 };
    Ok(success_response(
        id,
        json!({
            "target": target,
            "entries": entries,
            "count": count,
            "chars": chars,
            "limit": limit,
        }),
    ))
}

fn surface_memory_add(
    config: &GatewayConfig,
    connection: &ConnectionContext,
    id: JsonRpcId,
    params: MemoryAddParams,
) -> Result<JsonRpcResponse, JsonRpcResponse> {
    authorize_grant(config, connection, &id, "session:control")?;
    check_grant_profile(config, connection, params.profile.as_deref(), &id)?;
    let target = surface_memory_target(&id, params.target.as_deref())?;
    if params.content.trim().is_empty() {
        return Err(invalid_params_field(
            id,
            "content",
            "content must not be empty",
        ));
    }
    let runtime = profile_tool_runtime(config);
    let outcome = dispatch_surface_tool(
        &runtime,
        "memory",
        &json!({"target": target, "action": "add", "content": params.content}),
    );
    let value = surface_tool_result(&id, "memory", outcome)?;
    Ok(success_response(id, value))
}

fn surface_memory_remove(
    config: &GatewayConfig,
    connection: &ConnectionContext,
    id: JsonRpcId,
    params: MemoryRemoveParams,
) -> Result<JsonRpcResponse, JsonRpcResponse> {
    authorize_grant(config, connection, &id, "session:control")?;
    check_grant_profile(config, connection, params.profile.as_deref(), &id)?;
    let target = surface_memory_target(&id, params.target.as_deref())?;
    if params.old_text.trim().is_empty() {
        return Err(invalid_params_field(
            id,
            "old_text",
            "old_text must not be empty",
        ));
    }
    let runtime = profile_tool_runtime(config);
    let outcome = dispatch_surface_tool(
        &runtime,
        "memory",
        &json!({"target": target, "action": "remove", "old_text": params.old_text}),
    );
    let value = surface_tool_result(&id, "memory", outcome)?;
    Ok(success_response(id, value))
}

// ── files ───────────────────────────────────────────────────────────────────────────────────

/// The filesystem tools resolve their own default root when none is given; an explicit
/// `workspace` member pins this call to that root. A bad root is refused by the registered
/// tool with its own fail-closed wording.
fn surface_workspace_root(requested: Option<&str>) -> Option<PathBuf> {
    if let Some(value) = requested {
        if !value.trim().is_empty() {
            return Some(PathBuf::from(value.trim()));
        }
    }
    if let Ok(value) = std::env::var("HERMES_WORKSPACE") {
        if !value.trim().is_empty() {
            return Some(PathBuf::from(value.trim()));
        }
    }
    std::env::current_dir().ok()
}

fn surface_files_list(
    config: &GatewayConfig,
    connection: &ConnectionContext,
    id: JsonRpcId,
    params: FilesListParams,
) -> Result<JsonRpcResponse, JsonRpcResponse> {
    authorize_grant(config, connection, &id, "session:read")?;
    check_grant_profile(config, connection, params.profile.as_deref(), &id)?;
    let runtime =
        ToolRuntime::production_with_root(surface_workspace_root(params.workspace.as_deref()))
            .without_background_processes();
    let outcome = dispatch_surface_tool(&runtime, "read_file", &json!({"path": params.path}));
    let value = surface_tool_result(&id, "read_file", outcome)?;
    if value.get("is_directory").and_then(Value::as_bool) != Some(true) {
        return Err(invalid_params_field(
            id,
            "path",
            "path is a file; files.list lists directories (use files.read for a file)",
        ));
    }
    Ok(success_response(id, value))
}

fn surface_files_read(
    config: &GatewayConfig,
    connection: &ConnectionContext,
    id: JsonRpcId,
    params: FilesReadParams,
) -> Result<JsonRpcResponse, JsonRpcResponse> {
    authorize_grant(config, connection, &id, "session:read")?;
    check_grant_profile(config, connection, params.profile.as_deref(), &id)?;
    let mut arguments = Map::new();
    arguments.insert("path".to_owned(), json!(params.path));
    if let Some(offset) = params.offset {
        arguments.insert("offset".to_owned(), json!(offset));
    }
    if let Some(limit) = params.limit {
        arguments.insert("limit".to_owned(), json!(limit));
    }
    let runtime =
        ToolRuntime::production_with_root(surface_workspace_root(params.workspace.as_deref()))
            .without_background_processes();
    let outcome = dispatch_surface_tool(&runtime, "read_file", &Value::Object(arguments));
    let value = surface_tool_result(&id, "read_file", outcome)?;
    if value.get("is_directory").and_then(Value::as_bool) == Some(true) {
        return Err(invalid_params_field(
            id,
            "path",
            "path is a directory; use files.list",
        ));
    }
    Ok(success_response(id, value))
}

// ── durable session reads ──────────────────────────────────────────────────────────────────

fn state_db_exists(home: &ProfileHome) -> bool {
    fs::symlink_metadata(home.state_path())
        .map(|metadata| metadata.is_file())
        .unwrap_or(false)
}

/// A live gateway session is addressed by its `session-N` key; its transcript lives under a
/// process-random durable id. Stored-only sessions use their id directly. Ownership is checked
/// for a live session without taking the state lock across any store I/O.
fn surface_durable_session_id(
    state: &Arc<Mutex<GatewayState>>,
    connection: &ConnectionContext,
    id: &JsonRpcId,
    session_id: &str,
) -> Result<String, JsonRpcResponse> {
    let live = {
        let state = state.lock().map_err(|_| storage_unavailable(id.clone()))?;
        state.sessions.get(session_id).map(|session| {
            (
                session.durable_session_id.clone(),
                session.owner_subject.clone(),
            )
        })
    };
    if let Some((durable_id, owner)) = live {
        if owner != connection.grant.subject {
            return Err(error_response(
                id.clone(),
                INVALID_PARAMS_CODE,
                "permission_denied",
                Some(json!({"reason": "permission_denied"})),
            ));
        }
        return Ok(durable_id);
    }
    Ok(session_id.to_owned())
}

fn truncate_history_text(text: &str) -> (String, bool) {
    const MARKER: &str = "… [truncated]";
    if text.len() <= MAX_HISTORY_MESSAGE_BYTES {
        return (text.to_owned(), false);
    }
    let mut end = MAX_HISTORY_MESSAGE_BYTES;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    (format!("{}{MARKER}", &text[..end]), true)
}

fn stored_transcript_message(message: &SessionMessage) -> TranscriptMessage {
    let (text, text_truncated) = truncate_history_text(&message.content);
    let mut extra = BTreeMap::new();
    extra.insert("timestamp".to_owned(), json!(message.created_at as f64));
    if text_truncated {
        extra.insert("text_truncated".to_owned(), json!(true));
        extra.insert("full_text_bytes".to_owned(), json!(message.content.len()));
    }
    if let Some(name) = &message.tool_name {
        extra.insert("name".to_owned(), json!(name));
    }
    if let Some(call_id) = &message.tool_call_id {
        extra.insert("tool_call_id".to_owned(), json!(call_id));
    }
    if let Some(tool_calls) = &message.tool_calls {
        extra.insert("tool_calls".to_owned(), tool_calls.clone());
    }
    TranscriptMessage {
        role: message.role.clone(),
        text: Some(text.clone()),
        content: Some(Value::String(text)),
        row_id: u64::try_from(message.id).ok(),
        extra,
    }
}

fn surface_session_history(
    state: &Arc<Mutex<GatewayState>>,
    config: &GatewayConfig,
    connection: &ConnectionContext,
    id: JsonRpcId,
    params: SessionHistoryParams,
) -> Result<JsonRpcResponse, JsonRpcResponse> {
    authorize_grant(config, connection, &id, "session:read")?;
    check_grant_profile(config, connection, params.profile.as_deref(), &id)?;
    let limit = params.limit.unwrap_or(MAX_HISTORY_PAGE_DEFAULT);
    if !(1..=MAX_HISTORY_PAGE_LIMIT).contains(&limit) {
        return Err(invalid_params_field(
            id,
            "limit",
            "limit must be between 1 and 500",
        ));
    }
    let offset = usize::try_from(params.offset.unwrap_or(0)).unwrap_or(usize::MAX);
    let durable_id = surface_durable_session_id(state, connection, &id, &params.session_id)?;
    let home = profile_home_from_config(config);
    if !state_db_exists(&home) {
        return Err(surface_not_found(
            &id,
            format!("session '{}' is not stored", params.session_id),
        ));
    }
    let store = SessionStore::open(&home).map_err(|_| storage_unavailable(id.clone()))?;
    let resume = store.resume(&durable_id).map_err(|error| match error {
        AppError::InvalidInput(_) => surface_not_found(
            &id,
            format!("session '{}' is not stored", params.session_id),
        ),
        _ => storage_unavailable(id.clone()),
    })?;
    let total = resume.messages.len();
    let mut messages = Vec::new();
    let mut used = 0usize;
    for message in resume.messages.iter().skip(offset).take(limit as usize) {
        let transcript = stored_transcript_message(message);
        let size = transcript.text.as_deref().map(str::len).unwrap_or(0)
            + transcript.role.len()
            + transcript
                .extra
                .get("tool_calls")
                .map(|value| value.to_string().len())
                .unwrap_or(0);
        if !messages.is_empty() && used.saturating_add(size) > MAX_HISTORY_PAGE_BYTES {
            break;
        }
        used = used.saturating_add(size);
        messages.push(transcript);
    }
    let end = offset.saturating_add(messages.len());
    let mut response = json!({
        "session_id": params.session_id,
        "stored_session_id": durable_id,
        "count": total,
        "offset": offset,
        "limit": limit,
        "messages": messages,
        "truncated": end < total,
    });
    if end < total {
        response["next_offset"] = json!(end);
    }
    Ok(success_response(id, response))
}

fn surface_session_search(
    state: &Arc<Mutex<GatewayState>>,
    config: &GatewayConfig,
    connection: &ConnectionContext,
    id: JsonRpcId,
    params: SessionSearchParams,
) -> Result<JsonRpcResponse, JsonRpcResponse> {
    authorize_grant(config, connection, &id, "session:read")?;
    check_grant_profile(config, connection, params.profile.as_deref(), &id)?;
    let query = params.query.trim().to_owned();
    if query.is_empty() {
        return Err(invalid_params_field(id, "query", "query must not be empty"));
    }
    if query.chars().count() > MAX_SEARCH_QUERY_CHARS {
        return Err(invalid_params_field(
            id,
            "query",
            &format!("query must be at most {MAX_SEARCH_QUERY_CHARS} characters"),
        ));
    }
    let limit = params.limit.unwrap_or(DEFAULT_SESSION_SEARCH_RESULTS);
    if !(1..=MAX_SESSION_SEARCH_RESULTS).contains(&limit) {
        return Err(invalid_params_field(
            id,
            "limit",
            "limit must be between 1 and 50",
        ));
    }
    let session_filter = match params.session_id.as_deref() {
        Some(session_id) => Some(surface_durable_session_id(
            state, connection, &id, session_id,
        )?),
        None => None,
    };
    let home = profile_home_from_config(config);
    if !state_db_exists(&home) {
        return Ok(success_response(
            id,
            json!({"query": query, "count": 0, "hits": []}),
        ));
    }
    let store = SessionStore::open(&home).map_err(|_| storage_unavailable(id.clone()))?;
    let hits = store
        .search_messages(&query, limit as u32, session_filter.as_deref())
        .map_err(|_| storage_unavailable(id.clone()))?;
    let hits: Vec<Value> = hits
        .iter()
        .map(|hit| {
            json!({
                "id": hit.message_id,
                "session_id": hit.session_id,
                "title": hit.title,
                "role": hit.role,
                "created_at": hit.created_at,
                "snippet": hit.snippet,
                "rank": hit.rank,
            })
        })
        .collect();
    let count = hits.len();
    Ok(success_response(
        id,
        json!({"query": query, "count": count, "hits": hits}),
    ))
}

/// `session.prune`: the owner runs the store's retention pass. Supports the oracle's four
/// modes: filters (bounded to `older_than_days` and `last_active_before` on this store's
/// columns), never-active sweep, named-id batch delete and empty-session sweep. Unsupported
/// filter keys are refused explicitly instead of deleting the wrong rows.
fn surface_session_prune(
    config: &GatewayConfig,
    connection: &ConnectionContext,
    id: JsonRpcId,
    params: SessionPruneParams,
) -> Result<JsonRpcResponse, JsonRpcResponse> {
    // The oracle gates this on a native-owner ticket carrying `session:operator`. This
    // candidate serves one local profile over loopback tickets, so the owning subject's
    // `session:control` is the equivalent local-operator check for the same store.
    authorize_grant(config, connection, &id, "session:control")?;
    check_grant_profile(config, connection, params.profile.as_deref(), &id)?;
    let modes = [
        params.filters.is_some(),
        params.never_active_days.is_some(),
        params.ids.is_some(),
        params.empty == Some(true),
    ]
    .into_iter()
    .filter(|present| *present)
    .count();
    if modes != 1 {
        return Err(invalid_params(
            id,
            "exactly one of filters, never_active_days, ids, or empty is required",
        ));
    }
    let now = now_seconds();
    if let Some(days) = params.never_active_days {
        if !days.is_finite() || days < 0.0 {
            return Err(invalid_params_field(
                id,
                "never_active_days",
                "never_active_days must be a non-negative number",
            ));
        }
        let home = profile_home_from_config(config);
        if !state_db_exists(&home) {
            return Ok(success_response(
                id,
                SessionPruneResult {
                    deleted: 0,
                    routing_deleted: Some(0),
                    skipped: Some(0),
                    skipped_ids: None,
                },
            ));
        }
        let store = SessionStore::open(&home).map_err(|_| storage_unavailable(id.clone()))?;
        let deleted = store
            .prune_never_active(days, now)
            .map_err(|_| storage_unavailable(id.clone()))?;
        return Ok(success_response(
            id,
            SessionPruneResult {
                deleted: deleted as u64,
                routing_deleted: Some(0),
                skipped: Some(0),
                skipped_ids: None,
            },
        ));
    }
    if let Some(ids) = params.ids {
        if ids.len() > 500 || ids.iter().any(String::is_empty) {
            return Err(invalid_params_field(
                id,
                "ids",
                "ids must be at most 500 non-empty session ids",
            ));
        }
        let home = profile_home_from_config(config);
        if !state_db_exists(&home) {
            return Ok(success_response(
                id,
                SessionPruneResult {
                    deleted: 0,
                    routing_deleted: None,
                    skipped: None,
                    skipped_ids: Some(ids),
                },
            ));
        }
        let store = SessionStore::open(&home).map_err(|_| storage_unavailable(id.clone()))?;
        let outcome = store
            .delete_sessions(&ids)
            .map_err(|_| storage_unavailable(id.clone()))?;
        return Ok(success_response(
            id,
            SessionPruneResult {
                deleted: outcome.deleted as u64,
                routing_deleted: None,
                skipped: None,
                skipped_ids: Some(outcome.skipped_ids),
            },
        ));
    }
    if params.empty == Some(true) {
        let home = profile_home_from_config(config);
        if !state_db_exists(&home) {
            return Ok(success_response(
                id,
                SessionPruneResult {
                    deleted: 0,
                    routing_deleted: None,
                    skipped: None,
                    skipped_ids: None,
                },
            ));
        }
        let store = SessionStore::open(&home).map_err(|_| storage_unavailable(id.clone()))?;
        let removed = store
            .delete_empty()
            .map_err(|_| storage_unavailable(id.clone()))?;
        return Ok(success_response(
            id,
            SessionPruneResult {
                deleted: removed.len() as u64,
                routing_deleted: None,
                skipped: None,
                skipped_ids: None,
            },
        ));
    }
    let Some(filters) = params.filters else {
        return Err(invalid_params(id, "filters is required"));
    };
    if filters.is_empty() {
        return Err(invalid_params(
            id,
            "filters must select at least one criterion",
        ));
    }
    if filters.values().any(|value| {
        !(value.is_null() || value.is_boolean() || value.is_number() || value.is_string())
    }) {
        return Err(invalid_params(id, "filters values must be scalar"));
    }
    let mut max_age_seconds: Option<i64> = None;
    for (key, value) in &filters {
        match key.as_str() {
            "older_than_days" => {
                let days = value
                    .as_f64()
                    .filter(|days| days.is_finite() && *days >= 0.0)
                    .ok_or_else(|| {
                        invalid_params_field(
                            id.clone(),
                            "filters.older_than_days",
                            "older_than_days must be a non-negative number",
                        )
                    })?;
                let seconds = (days * 86_400.0).min(i64::MAX as f64) as i64;
                max_age_seconds =
                    Some(max_age_seconds.map_or(seconds, |current| current.min(seconds)));
            }
            "last_active_before" => {
                let cutoff = value
                    .as_f64()
                    .filter(|cutoff| cutoff.is_finite())
                    .ok_or_else(|| {
                        invalid_params_field(
                            id.clone(),
                            "filters.last_active_before",
                            "last_active_before must be an epoch-seconds number",
                        )
                    })?;
                let seconds = (now as f64 - cutoff).max(0.0).min(i64::MAX as f64) as i64;
                max_age_seconds =
                    Some(max_age_seconds.map_or(seconds, |current| current.min(seconds)));
            }
            other => {
                return Err(method_not_available_response(
                    id,
                    "session.prune",
                    &format!("prune_filter:{other}"),
                ))
            }
        }
    }
    let home = profile_home_from_config(config);
    if !state_db_exists(&home) {
        return Ok(success_response(
            id,
            SessionPruneResult {
                deleted: 0,
                routing_deleted: None,
                skipped: None,
                skipped_ids: None,
            },
        ));
    }
    let store = SessionStore::open(&home).map_err(|_| storage_unavailable(id.clone()))?;
    let report = store
        .prune(RetentionPolicy {
            max_age_seconds,
            max_total_bytes: None,
            keep_newest: 0,
            vacuum: false,
        })
        .map_err(|_| storage_unavailable(id.clone()))?;
    Ok(success_response(
        id,
        SessionPruneResult {
            deleted: report.removed_ids.len() as u64,
            routing_deleted: None,
            skipped: None,
            skipped_ids: None,
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

    fn config() -> GatewayConfig {
        let base = std::env::temp_dir().join(format!("hermes-rs-unit-{}", std::process::id()));
        GatewayConfig {
            bind_addr: "127.0.0.1:0".parse().unwrap(),
            instance_id: "test-instance".to_owned(),
            profile_id: "default".to_owned(),
            profile_home: base.clone(),
            control_socket_path: base.join("gateway.sock"),
            control_pointer_path: base.join("gateway.sock.path"),
            readiness_path: base.join("gateway.ready.json"),
            provider: None,
        }
    }

    fn connection() -> ConnectionContext {
        ConnectionContext {
            id: 0,
            grant: TicketGrant {
                instance_id: "test-instance".to_owned(),
                profile_id: "default".to_owned(),
                subject: "unit".to_owned(),
                purpose: TicketPurpose::Interactive,
                scope: "profile".to_owned(),
                capabilities: INTERACTIVE_CAPABILITIES
                    .iter()
                    .map(|value| (*value).to_owned())
                    .collect(),
                via: None,
                refuse_restart_wait: false,
                expires_at: Instant::now() + Duration::from_secs(30),
            },
            attached_sessions: HashSet::new(),
            client_capabilities: None,
            client_identity: None,
            device: None,
        }
    }

    fn state(config: GatewayConfig) -> Arc<Mutex<GatewayState>> {
        Arc::new(Mutex::new(GatewayState {
            config,
            sessions: BTreeMap::new(),
            draining_sessions: BTreeMap::new(),
            create_requests: HashMap::new(),
            connections: BTreeMap::new(),
            next_connection: 1,
            next_session: 1,
            next_admission: 1,
            authority_epoch: 1,
            replay_epoch: "unit-epoch".to_owned(),
            skills_revision: 1,
            skills_signature: None,
            total_text_bytes: 0,
            total_event_bytes: 0,
            controls: ControlPlane::new(),
            control_bindings: BTreeMap::new(),
            turns: Arc::new(TurnExecutor::new()),
            compat: compat::CompatState::default(),
        }))
    }

    fn request(method: &str, id: i64, params: Value) -> JsonRpcRequest {
        JsonRpcRequest {
            jsonrpc: "2.0".to_owned(),
            id: JsonRpcId::Number(Number::from(id)),
            method: method.to_owned(),
            params: Some(params),
            extra: BTreeMap::new(),
        }
    }

    #[test]
    fn ready_and_runtime_contracts_use_oracle_field_names() {
        let ready = GatewayReadyPayload {
            skin: SkinPayload::default(),
            change_events: true,
            replay_epoch: "epoch".to_owned(),
            heartbeat: Some(true),
            session_authority: Some(true),
            skin_etag: String::new(),
            skin_profile: None,
            profile_skins: None,
            resumed_handshake: Some(true),
        };
        let value = serde_json::to_value(ready).unwrap();
        assert_eq!(value["replay_epoch"], "epoch");
        assert_eq!(value["session_authority"], true);
        assert_eq!(value["resumed_handshake"], true);
        let described = RuntimeDescribeResult {
            instance_id: "i".to_owned(),
            profile_id: "p".to_owned(),
            authority_epoch: 1,
            capabilities: Vec::new(),
            session_create: SessionCreateDescriptor {
                sources: vec!["tui".to_owned()],
                parameters: vec!["request_id".to_owned(), "source".to_owned()],
            },
            skin: None,
        };
        let round_trip: RuntimeDescribeResult =
            serde_json::from_value(serde_json::to_value(described).unwrap()).unwrap();
        assert_eq!(round_trip.session_create.sources, ["tui"]);

        let receipt = AdmissionStatus {
            admission_id: "admission-1".to_owned(),
            reference: CanonicalSessionRef {
                profile_id: "default".to_owned(),
                session_id: "session-1".to_owned(),
            },
            sequence: 1,
            status: "terminal".to_owned(),
            outcome: Some("provider_unavailable".to_owned()),
            authority_epoch: 1,
            execution_generation: None,
        };
        let receipt_value = serde_json::to_value(receipt).unwrap();
        assert!(receipt_value.get("ref").is_some());
        assert!(receipt_value.get("reference").is_none());
    }

    #[test]
    fn canonical_golden_vectors_and_event_watermark_precedence() {
        let state = state(config());
        let mut connection = connection();
        let ping = dispatch_request(&state, &mut connection, request("ping", 1, json!({})));
        assert_eq!(
            ping.response.unwrap().result.unwrap(),
            json!({"pong": true})
        );

        let gateway_ping = dispatch_request(
            &state,
            &mut connection,
            request("gateway.ping", 2, json!({})),
        );
        assert_eq!(
            gateway_ping.response.unwrap().result.unwrap(),
            json!({"ok": true})
        );

        let gateway_capabilities = dispatch_request(
            &state,
            &mut connection,
            request("gateway.capabilities", 20, json!({})),
        );
        assert_eq!(
            gateway_capabilities.response.unwrap().result.unwrap(),
            json!({"per_session_exclusive_submit": true, "resumed_handshake": true})
        );

        let client_capabilities = dispatch_request(
            &state,
            &mut connection,
            request("client.capabilities", 21, json!({"server_requests": true})),
        );
        assert_eq!(
            client_capabilities.response.unwrap().result.unwrap()["server_requests"],
            json!(["approval", "clarify", "secret", "sudo"])
        );

        let create: SessionCreateParams = serde_json::from_value(json!({
            "source": "tui",
            "request_id": "golden-create",
            "max_turns": "7",
            "client": {"name": "desktop", "version": "1", "kind": "desktop"}
        }))
        .unwrap();
        assert_eq!(create.source, "tui");
        assert_eq!(create.max_turns, Some(MaxTurns::Text("7".to_owned())));
        assert!(serde_json::from_value::<SessionCreateParams>(json!({
            "source": "tui",
            "unsupported": true
        }))
        .is_err());

        let list: ProfileListParams = serde_json::from_value(json!({})).unwrap();
        assert!(list.include_sessions);
        let events: SessionEventsSinceParams = serde_json::from_value(json!({
            "session_id": "session-1",
            "last_seen": 4
        }))
        .unwrap();
        assert_eq!(events.last_sequence, 0);
        assert_eq!(events.last_seen, 4);
        assert_eq!(
            event_watermark(Some(&json!({
                "last_sequence": 3,
                "last_seen": 1
            }))),
            3
        );

        let receipt = serde_json::to_value(AdmissionStatus {
            admission_id: "admission-1".to_owned(),
            reference: CanonicalSessionRef {
                profile_id: "default".to_owned(),
                session_id: "session-1".to_owned(),
            },
            sequence: 1,
            status: "terminal".to_owned(),
            outcome: Some("provider_unavailable".to_owned()),
            authority_epoch: 1,
            execution_generation: None,
        })
        .unwrap();
        assert_eq!(
            receipt,
            json!({
                "admission_id": "admission-1",
                "ref": {"profile_id": "default", "session_id": "session-1"},
                "sequence": 1,
                "status": "terminal",
                "outcome": "provider_unavailable",
                "authority_epoch": 1,
                "execution_generation": null
            })
        );

        let hello = dispatch_request(
            &state,
            &mut connection,
            request(
                "client.hello",
                3,
                json!({"capabilities": {"server_requests": true}}),
            ),
        );
        assert_eq!(
            hello.response.unwrap().result.unwrap()["capabilities_result"]["server_requests"],
            json!(["approval", "clarify", "secret", "sudo"])
        );
        assert!(connection
            .client_capabilities
            .as_ref()
            .is_some_and(|value| value.server_requests));
    }

    #[test]
    fn ticket_store_is_one_use_expiring_and_bound() {
        let store = TicketStore::with_ttl("instance", "profile", Duration::from_secs(10));
        let now = Instant::now();
        let ticket = store.mint_at(TicketPurpose::Interactive, now).unwrap();
        assert!(store
            .redeem_at(&ticket, "wrong", "profile", TicketPurpose::Interactive, now)
            .is_err());
        assert_eq!(
            store.redeem_at(
                &ticket,
                "instance",
                "profile",
                TicketPurpose::LocalControl,
                now
            ),
            Err(TicketError::BindingMismatch)
        );
        let grant = store
            .redeem_at(
                &ticket,
                "instance",
                "profile",
                TicketPurpose::Interactive,
                now,
            )
            .unwrap();
        assert_eq!(grant.subject, "local");
        assert_eq!(grant.scope, "profile");
        assert!(grant
            .capabilities
            .iter()
            .any(|value| value == "session:submit"));
        assert_eq!(
            store.redeem_at(
                &ticket,
                "instance",
                "profile",
                TicketPurpose::Interactive,
                now
            ),
            Err(TicketError::Invalid)
        );
        let expired = store.mint_at(TicketPurpose::Interactive, now).unwrap();
        assert_eq!(
            store.redeem_at(
                &expired,
                "instance",
                "profile",
                TicketPurpose::Interactive,
                now + Duration::from_secs(11)
            ),
            Err(TicketError::Expired)
        );
        let revoked = store.mint(TicketPurpose::Interactive).unwrap();
        store.revoke();
        assert_eq!(
            store.redeem(&revoked, "instance", "profile", TicketPurpose::Interactive),
            Err(TicketError::Invalid)
        );
        assert!(!store.outstanding());
    }

    #[cfg(unix)]
    #[test]
    fn control_identify_and_status_are_distinct_fixed_vectors() {
        let config = config();
        let readiness = json!({"protocol": 1, "state": "ready", "profile_id": "default"});
        let tickets = TicketStore::new("test-instance", "default");
        let identify = control_request(
            br#"{"protocol":1,"id":1,"verb":"identify"}"#,
            &tickets,
            &config,
            &readiness,
            0,
        );
        assert_eq!(identify["ok"], true);
        assert_eq!(identify["result"]["protocol"], 1);
        assert_eq!(identify["result"]["kind"], "hermes-gateway");
        assert!(identify["result"].get("state").is_none());

        let status = control_request(
            br#"{"protocol":1,"id":2,"verb":"status"}"#,
            &tickets,
            &config,
            &readiness,
            0,
        );
        assert_eq!(status["result"]["state"], "ready");
        assert!(status["result"].get("answered_at").is_some());
        let optional_params = control_request(
            br#"{"protocol":1,"id":3,"verb":"status","params":{}}"#,
            &tickets,
            &config,
            &readiness,
            0,
        );
        assert_eq!(optional_params["ok"], true);
        assert_eq!(optional_params["result"]["state"], "ready");
    }

    #[test]
    fn unsupported_ticket_scope_and_purpose_are_rejected_before_storage() {
        let store = TicketStore::new("instance", "profile");
        assert_eq!(
            store.mint_for("profile", "uid:7", TicketPurpose::Interactive, "host"),
            Err(TicketError::BindingMismatch)
        );
        assert_eq!(
            store.mint_for("profile", "uid:7", TicketPurpose::NativeHttp, "profile"),
            Err(TicketError::BindingMismatch)
        );
        assert!(!store.outstanding());
    }

    #[test]
    fn forwarded_subjects_use_the_oracle_three_string_json_grammar() {
        let config = config();
        let store = TicketStore::new("test-instance", "default");
        for subject in [
            "auth:v1:not-json",
            "auth:v1:[\"provider\",\"issuer\"]",
            "auth:v1:[\"provider\",7,\"user\"]",
            "auth:v1:{\"provider\":\"issuer\"}",
            "auth:v1:[\"provider\",\"issuer\",\"user\"] trailing",
        ] {
            let request = json!({
                "protocol": 1,
                "id": 1,
                "verb": "session-ticket",
                "params": {
                    "profile_id": "default",
                    "instance_id": "test-instance",
                    "purpose": "interactive",
                    "subject": subject
                }
            });
            let response = control_request(
                format!("{}\n", request).as_bytes(),
                &store,
                &config,
                &json!({"state": "ready"}),
                7,
            );
            assert_eq!(response["ok"], false, "subject {subject:?} was accepted");
        }
        let valid = control_request(
            br#"{"protocol":1,"id":2,"verb":"session-ticket","params":{"profile_id":"default","instance_id":"test-instance","purpose":"interactive","subject":"auth:v1:[\"provider\",\"issuer\",\"user\"]"}}"#,
            &store,
            &config,
            &json!({"state": "ready"}),
            7,
        );
        assert_eq!(valid["ok"], true);
    }

    #[test]
    fn legacy_client_hello_epoch_is_ignored_but_session_epoch_is_authoritative() {
        let state = state(config());
        let mut connection = connection();
        let created = dispatch_request(
            &state,
            &mut connection,
            request("session.create", 1, json!({"source": "tui"})),
        );
        let session_id = created.response.unwrap().result.unwrap()["session_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let session_epoch = state
            .lock()
            .unwrap()
            .sessions
            .get(&session_id)
            .unwrap()
            .replay_epoch
            .clone();

        let hello = dispatch_request(
            &state,
            &mut connection,
            request(
                "client.hello",
                2,
                json!({
                    "replay_epoch": "stale-process-epoch",
                    "watermarks": {session_id.clone(): 0},
                    "session_epochs": {session_id.clone(): session_epoch}
                }),
            ),
        );
        let replay = &hello.response.unwrap().result.unwrap()["per_session_replay"][0];
        assert_eq!(replay["error"], Value::Null);
        assert_eq!(replay["snapshot_required"], false);

        let mismatch = dispatch_request(
            &state,
            &mut connection,
            request(
                "client.hello",
                3,
                json!({
                    "replay_epoch": "still-ignored",
                    "watermarks": {session_id.clone(): 0},
                    "session_epochs": {session_id: "wrong-session-epoch"}
                }),
            ),
        );
        let replay = &mismatch.response.unwrap().result.unwrap()["per_session_replay"][0];
        assert_eq!(replay["error"], Value::Null);
        assert_eq!(replay["snapshot_required"], true);
    }

    #[test]
    fn foreign_subject_and_profile_are_denied_before_mutation() {
        let state = state(config());
        let mut owner = connection();
        let created = dispatch_request(
            &state,
            &mut owner,
            request("session.create", 1, json!({"source": "tui"})),
        );
        let session_id = created.response.unwrap().result.unwrap()["session_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let mut intruder = connection();
        intruder.grant.subject = "intruder".to_owned();

        let resume = dispatch_request(
            &state,
            &mut intruder,
            request("session.resume", 2, json!({"session_id": session_id})),
        );
        assert_eq!(
            resume.response.unwrap().error.unwrap().message,
            "permission_denied"
        );
        let events = dispatch_request(
            &state,
            &mut intruder,
            request(
                "session.events.since",
                3,
                json!({"session_id": session_id, "last_sequence": 0}),
            ),
        );
        assert_eq!(
            events.response.unwrap().error.unwrap().message,
            "permission_denied"
        );
        let receipt = dispatch_request(
            &state,
            &mut intruder,
            request(
                "prompt.receipt",
                4,
                json!({"session_id": session_id, "admission_id": "admission-1"}),
            ),
        );
        assert_eq!(
            receipt.response.unwrap().error.unwrap().message,
            "permission_denied"
        );
        let close = dispatch_request(
            &state,
            &mut intruder,
            request("session.close", 5, json!({"session_id": session_id})),
        );
        assert_eq!(
            close.response.unwrap().error.unwrap().message,
            "permission_denied"
        );
        assert!(state.lock().unwrap().sessions.contains_key(&session_id));

        let mismatch = dispatch_request(
            &state,
            &mut owner,
            request(
                "session.resume",
                6,
                json!({"profile": "other", "session_id": session_id}),
            ),
        );
        assert_eq!(
            mismatch.response.unwrap().error.unwrap().message,
            "profile_mismatch"
        );
        let create_mismatch = dispatch_request(
            &state,
            &mut owner,
            request(
                "session.create",
                7,
                json!({"profile": "other", "source": "tui"}),
            ),
        );
        assert_eq!(
            create_mismatch.response.unwrap().error.unwrap().message,
            "profile_mismatch"
        );
    }

    #[test]
    fn latest_resume_filters_owner_before_numeric_creation_selection() {
        let state = state(config());
        let mut owner = connection();
        for index in 0..10 {
            let created = dispatch_request(
                &state,
                &mut owner,
                request("session.create", index, json!({"source": "cli"})),
            );
            assert!(created.response.unwrap().error.is_none());
        }
        state.lock().unwrap().create_session(
            &SessionCreateParams {
                source: "cli".to_owned(),
                ..SessionCreateParams::default()
            },
            "foreign-subject",
            &[],
            None,
        );
        let resumed = dispatch_request(
            &state,
            &mut owner,
            request("session.resume", 99, json!({"latest": "cli"})),
        );
        assert_eq!(
            resumed.response.unwrap().result.unwrap()["session_id"],
            "session-10"
        );
    }

    #[test]
    fn latest_cli_resume_includes_oneshot_family_sessions() {
        let state = state(config());
        let mut owner = connection();
        let created = dispatch_request(
            &state,
            &mut owner,
            request("session.create", 1, json!({"source": "oneshot"})),
        );
        let session_id = created.response.unwrap().result.unwrap()["session_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let resumed = dispatch_request(
            &state,
            &mut owner,
            request("session.resume", 2, json!({"latest": "cli"})),
        );
        assert_eq!(
            resumed.response.unwrap().result.unwrap()["session_id"],
            session_id
        );
    }

    #[test]
    fn sensitive_create_fields_are_rejected_before_request_id_freezing() {
        let state = state(config());
        let mut connection = connection();
        let outcome = dispatch_request(
            &state,
            &mut connection,
            request(
                "session.create",
                1,
                json!({
                    "source": "tui",
                    "request_id": "secret-request",
                    "api_key": "super-secret",
                    "client_env": {"TOKEN": "also-secret"}
                }),
            ),
        );
        assert_eq!(
            outcome.response.unwrap().error.unwrap().message,
            "invalid_params"
        );
        let guard = state.lock().unwrap();
        assert!(guard.create_requests.is_empty());
        assert!(!format!("{guard:?}").contains("super-secret"));
        assert!(!format!("{guard:?}").contains("also-secret"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn control_read_and_outbound_serialization_are_bounded() {
        let (_client, mut server) = tokio::io::duplex(16);
        assert!(
            timeout(Duration::from_millis(20), read_control_line(&mut server))
                .await
                .is_err()
        );
        let oversized = bounded_json_text(&"x".repeat(MAX_OUTBOUND_BYTES + 1));
        assert!(matches!(
            oversized,
            Err(GatewayError::Protocol(message)) if message == "outbound_message_too_large"
        ));
    }

    #[test]
    fn subprotocol_and_query_rules_never_fall_back_to_query_credentials() {
        let ticket = validate_gateway_subprotocols(&[
            GATEWAY_WS_PROTOCOL.to_owned(),
            format!("{GATEWAY_WS_TICKET_PREFIX}abc"),
        ])
        .unwrap();
        assert_eq!(ticket, "abc");
        assert!(
            validate_gateway_subprotocols(&[format!("{GATEWAY_WS_TICKET_PREFIX}abc")]).is_err()
        );
        assert!(validate_gateway_subprotocols(&[
            GATEWAY_WS_PROTOCOL.to_owned(),
            format!("{GATEWAY_WS_TICKET_PREFIX}abc"),
            "other".to_owned(),
        ])
        .is_err());
        assert!(query_contains_ticket(Some("ticket=abc")));
        assert!(query_contains_ticket(Some("%74icket=abc")));
        assert!(query_contains_ticket(Some("ticket=abc&%74icket=def")));
        assert!(query_contains_ticket(Some("ticket%ZZ=abc")));
        assert!(!query_contains_ticket(Some("profile=default")));
    }

    #[tokio::test]
    async fn public_tcp_bind_is_rejected_before_listener_creation() {
        let mut config = config();
        config.bind_addr = "0.0.0.0:43199".parse().unwrap();
        match GatewayServer::new(config).bind().await {
            Err(error) => assert!(error
                .to_string()
                .contains("non-loopback TCP binds are rejected")),
            Ok(_) => panic!("public bind unexpectedly succeeded"),
        }
    }

    #[test]
    fn cancellation_cleanup_revokes_runtime_tickets_without_async_drop() {
        let tickets = Arc::new(TicketStore::new("instance", "profile"));
        let ticket = tickets.mint(TicketPurpose::Interactive).unwrap();
        assert!(tickets.outstanding());
        let cleanup = RuntimeCleanup {
            tickets: Arc::clone(&tickets),
        };
        drop(cleanup);
        assert!(!tickets.outstanding());
        assert_eq!(
            tickets.redeem(&ticket, "instance", "profile", TicketPurpose::Interactive),
            Err(TicketError::Invalid)
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn control_paths_reject_a_symlinked_trusted_root_before_af_unix() {
        let base = std::env::temp_dir().join(format!(
            "hermes-rs-control-root-{}-{}",
            std::process::id(),
            random_nonzero_u64()
        ));
        let real = base.join("real");
        let linked = base.join("linked");
        std::fs::create_dir_all(&real).unwrap();
        use std::os::unix::fs::{symlink, PermissionsExt};
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o700)).unwrap();
        symlink(&real, &linked).unwrap();
        let mut config = config();
        config.profile_home = linked.clone();
        config.control_socket_path = linked.join("gateway.sock");
        config.control_pointer_path = linked.join("gateway.sock.path");
        config.readiness_path = linked.join("gateway.ready.json");
        let result = start_control(
            &config,
            Arc::new(TicketStore::new("test-instance", "default")),
            config.bind_addr,
            1,
            "epoch".to_owned(),
        )
        .await;
        assert!(matches!(
            result,
            Err(GatewayError::Protocol(message)) if message.contains("trusted control root")
        ));
    }

    #[cfg(unix)]
    #[tokio::test]
    #[ignore = "sandbox-dependent: AF_UNIX listener creation; run explicitly with --ignored"]
    async fn unix_control_socket_publishes_records_and_mints_one_use_tickets() {
        let root = std::env::temp_dir().join(format!(
            "hgcu-{}-{}",
            std::process::id(),
            random_nonzero_u64()
        ));
        std::fs::create_dir_all(&root).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
        let config = GatewayConfig {
            bind_addr: "127.0.0.1:43210".parse().unwrap(),
            instance_id: "control-instance".to_owned(),
            profile_id: "default".to_owned(),
            profile_home: root.clone(),
            control_socket_path: root.join("gateway.sock"),
            control_pointer_path: root.join("gateway.sock.path"),
            readiness_path: root.join("gateway.ready.json"),
            provider: None,
        };
        let tickets = Arc::new(TicketStore::new("control-instance", "default"));
        let runtime = start_control(
            &config,
            Arc::clone(&tickets),
            config.bind_addr,
            9,
            "epoch-control".to_owned(),
        )
        .await
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(&config.control_pointer_path)
                .unwrap()
                .trim(),
            config.control_socket_path.display().to_string()
        );
        let readiness: Value =
            serde_json::from_str(&std::fs::read_to_string(&config.readiness_path).unwrap())
                .unwrap();
        assert_eq!(readiness["instance_id"], "control-instance");
        assert_eq!(readiness["runtime_protocol"], 1);

        async fn query(path: &Path, request: Value) -> Value {
            let mut stream = tokio::net::UnixStream::connect(path).await.unwrap();
            stream
                .write_all(format!("{}\n", serde_json::to_string(&request).unwrap()).as_bytes())
                .await
                .unwrap();
            let mut reader = BufReader::new(stream);
            let mut line = Vec::new();
            timeout(Duration::from_secs(2), reader.read_until(b'\n', &mut line))
                .await
                .unwrap()
                .unwrap();
            serde_json::from_slice(&line).unwrap()
        }

        let identify = query(
            &config.control_socket_path,
            json!({"protocol": 1, "id": 1, "verb": "identify"}),
        )
        .await;
        assert_eq!(identify["ok"], true);
        let status = query(
            &config.control_socket_path,
            json!({"protocol": 1, "id": 2, "verb": "status"}),
        )
        .await;
        assert_eq!(status["result"]["state"], "ready");
        let ticket_reply = query(
            &config.control_socket_path,
            json!({
                "protocol": 1,
                "id": 3,
                "verb": "session-ticket",
                "params": {"profile_id": "default", "instance_id": "control-instance", "purpose": "interactive"}
            }),
        )
        .await;
        assert_eq!(ticket_reply["ok"], true);
        let ticket = ticket_reply["result"]["ticket"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(tickets
            .redeem(
                &ticket,
                "control-instance",
                "default",
                TicketPurpose::Interactive
            )
            .is_ok());
        let replay = tickets.redeem(
            &ticket,
            "control-instance",
            "default",
            TicketPurpose::Interactive,
        );
        assert_eq!(replay, Err(TicketError::Invalid));
        let unknown = query(
            &config.control_socket_path,
            json!({"protocol": 1, "verb": "unknown"}),
        )
        .await;
        assert_eq!(unknown["ok"], false);
        let malformed = query(&config.control_socket_path, json!({"verb": "status"})).await;
        assert_eq!(malformed["ok"], false);
        let _ = runtime.stop().await;
        assert!(!config.control_socket_path.exists());
        assert!(!config.control_pointer_path.exists());
        assert!(!config.readiness_path.exists());
    }

    #[test]
    fn malformed_and_unknown_requests_have_deterministic_errors() {
        assert_eq!(parse_rpc_frame("{"), Err(RpcParseError::Parse));
        let malformed = parse_rpc_frame(r#"{"jsonrpc":"2.0","id":1}"#).unwrap_err();
        assert!(matches!(malformed, RpcParseError::InvalidRequest { .. }));
        let state = state(config());
        let mut authorized = connection();
        let outcome = dispatch_request(
            &state,
            &mut authorized,
            request("not.implemented", 1, json!({})),
        );
        let unknown = outcome.response.unwrap().error.unwrap();
        assert_eq!(unknown.code, -32601);
        assert!(unknown
            .message
            .contains("not available on this Hermes backend"));

        let invalid = dispatch_request(
            &state,
            &mut authorized,
            request("session.create", 2, json!({"unexpected": true})),
        );
        assert_eq!(
            invalid.response.unwrap().error.unwrap().code,
            INVALID_PARAMS_CODE
        );

        let invalid_required = dispatch_request(
            &state,
            &mut authorized,
            request("session.events.since", 3, json!({})),
        );
        assert_eq!(
            invalid_required.response.unwrap().error.unwrap().code,
            INVALID_PARAMS_CODE
        );

        let stored = dispatch_request(
            &state,
            &mut authorized,
            request("session.list", 4, json!({"scope": "stored"})),
        );
        let stored_response = stored.response.unwrap();
        assert!(stored_response.error.is_none(), "{stored_response:?}");
        assert_eq!(stored_response.result.unwrap()["scope"], "stored");

        let poisoned = Arc::clone(&state);
        let _ = std::thread::spawn(move || {
            let _guard = poisoned.lock().unwrap();
            panic!("intentional mutex poison for storage error contract");
        })
        .join();
        let storage = dispatch_request(
            &state,
            &mut authorized,
            request("profiles.list", 5, json!({})),
        );
        assert_eq!(
            storage.response.unwrap().error.unwrap().code,
            STORAGE_UNAVAILABLE_CODE
        );
    }

    #[test]
    fn client_response_frames_are_classified_and_never_become_requests() {
        // Oracle ``tui_gateway/server_requests.is_response_frame``: no method, an id, and a
        // result/error member is the client answering a backend-initiated request.
        let Ok(IncomingRpc::Response(response)) = parse_rpc_frame(
            r#"{"jsonrpc":"2.0","id":"srq-000000000001","result":{"choice":"once"}}"#,
        ) else {
            panic!("result response was not classified");
        };
        assert_eq!(
            response.id,
            JsonRpcId::String("srq-000000000001".to_owned())
        );
        assert_eq!(response.result, Some(json!({"choice": "once"})));

        let Ok(IncomingRpc::Response(response)) = parse_rpc_frame(
            r#"{"jsonrpc":"2.0","id":"srq-000000000002","error":{"code":-32601,"message":"unsupported"}}"#,
        ) else {
            panic!("error response was not classified");
        };
        assert!(response.error.is_some_and(|error| error.code == -32601));

        // A frame without a method and without an outcome is still an invalid request.
        let missing_outcome =
            parse_rpc_frame(r#"{"jsonrpc":"2.0","id":"srq-000000000003"}"#).unwrap_err();
        assert!(matches!(
            missing_outcome,
            RpcParseError::InvalidRequest { .. }
        ));
        // A present-but-non-string method is an invalid request, not a response, even with a result.
        let null_method = parse_rpc_frame(
            r#"{"jsonrpc":"2.0","id":"srq-000000000004","method":null,"result":{}}"#,
        )
        .unwrap_err();
        assert!(matches!(null_method, RpcParseError::InvalidRequest { .. }));
    }

    #[test]
    fn non_object_params_use_json_rpc_invalid_params() {
        let state = state(config());
        let mut connection = connection();
        let outcome = dispatch_request(
            &state,
            &mut connection,
            request("ping", 1, json!(["not", "an", "object"])),
        );
        let error = outcome.response.unwrap().error.unwrap();
        assert_eq!(error.code, -32602);
        assert_eq!(error.message, "invalid params: expected an object");
    }

    #[test]
    fn live_event_frames_carry_authority_and_execution_generation() {
        let state = state(config());
        let mut state = state.lock().unwrap();
        let session_id = state.create_session(
            &SessionCreateParams {
                source: "tui".to_owned(),
                ..SessionCreateParams::default()
            },
            "unit",
            &[],
            None,
        );
        let replay = state.add_event(
            &session_id,
            "message.start",
            json!({"turn_id": "admission-1"}),
            Some("admission-1".to_owned()),
        );
        assert_eq!(replay.authority_epoch, Some(1));
        assert_eq!(replay.execution_generation, Some(0));
        let frame = event_frame(replay);
        assert_eq!(frame.params.extra["authority_epoch"], json!(1));
        assert_eq!(frame.params.extra["execution_generation"], json!(0));
        assert_eq!(frame.params.extra["admission_id"], json!("admission-1"));
    }

    #[test]
    fn prompt_admission_emits_receipt_and_failure_lifecycle_without_assistant_text() {
        let state = state(config());
        let mut connection = connection();
        let created = dispatch_request(
            &state,
            &mut connection,
            request(
                "session.create",
                1,
                json!({"source": "tui", "title": "fixture"}),
            ),
        );
        assert!(created.response.unwrap().error.is_none());
        let submitted = dispatch_request(
            &state,
            &mut connection,
            request(
                "prompt.submit",
                2,
                json!({"session_id": "session-1", "text": "hello", "input_id": "input-1"}),
            ),
        );
        let response = submitted.response.unwrap();
        let receipt: CanonicalSubmitResult =
            serde_json::from_value(response.result.unwrap()).unwrap();
        let CanonicalSubmitResult::Admission(receipt) = receipt else {
            panic!("expected admission")
        };
        assert_eq!(receipt.outcome.as_deref(), Some("provider_unavailable"));
        assert_eq!(submitted.events.len(), 3);
        assert_eq!(submitted.events[0].params.event_type, "message.start");
        assert_eq!(submitted.events[1].params.event_type, "error");
        assert_eq!(submitted.events[2].params.event_type, "message.complete");
        assert_eq!(submitted.events[2].params.payload["text"], "");
        assert_ne!(submitted.events[2].params.payload["status"], "complete");
    }

    #[test]
    fn create_and_prompt_retry_identities_are_atomic_and_subscription_bound() {
        let state = state(config());
        let mut authorized = connection();
        let create_params = json!({"source": "tui", "request_id": "create-1", "title": "one"});
        let first = dispatch_request(
            &state,
            &mut authorized,
            request("session.create", 1, create_params.clone()),
        );
        let first_snapshot = first.response.unwrap().result.unwrap();
        let session_id = first_snapshot["session_id"].as_str().unwrap().to_owned();
        let retry = dispatch_request(
            &state,
            &mut authorized,
            request("session.create", 2, create_params),
        );
        assert_eq!(
            retry.response.unwrap().result.unwrap()["session_id"],
            session_id
        );
        let conflict = dispatch_request(
            &state,
            &mut authorized,
            request(
                "session.create",
                3,
                json!({"source": "tui", "request_id": "create-1", "title": "changed"}),
            ),
        );
        let conflict_error = conflict.response.unwrap().error.unwrap();
        assert_eq!(conflict_error.message, "admission_conflict");
        assert_eq!(conflict_error.data.unwrap()["field"], "request_id");

        let prompt = json!({
            "session_id": session_id,
            "text": "hello",
            "submission_id": "submission-1",
            "input_id": "input-1"
        });
        let admitted = dispatch_request(
            &state,
            &mut authorized,
            request("prompt.submit", 4, prompt.clone()),
        );
        let receipt = admitted.response.unwrap().result.unwrap();
        assert_eq!(admitted.events.len(), 3);
        let duplicate =
            dispatch_request(&state, &mut authorized, request("prompt.submit", 5, prompt));
        assert_eq!(duplicate.events.len(), 0);
        assert_eq!(duplicate.response.unwrap().result.unwrap(), receipt);
        let input_alias = dispatch_request(
            &state,
            &mut authorized,
            request(
                "prompt.submit",
                51,
                json!({"session_id": session_id, "text": "hello", "input_id": "input-1"}),
            ),
        );
        assert_eq!(input_alias.events.len(), 0);
        assert_eq!(input_alias.response.unwrap().result.unwrap(), receipt);
        let changed = dispatch_request(
            &state,
            &mut authorized,
            request(
                "prompt.submit",
                6,
                json!({
                    "session_id": session_id,
                    "text": "changed",
                    "submission_id": "submission-1"
                }),
            ),
        );
        assert_eq!(
            changed.response.unwrap().error.unwrap().message,
            "admission_conflict"
        );

        let mut unattached = connection();
        let denied = dispatch_request(
            &state,
            &mut unattached,
            request(
                "prompt.submit",
                7,
                json!({
                    "session_id": session_id,
                    "text": "no",
                    "input_id": "input-2"
                }),
            ),
        );
        let error = denied.response.unwrap().error.unwrap();
        assert_eq!(error.code, INVALID_PARAMS_CODE);
        assert_eq!(error.data.unwrap()["detail"], "resume required");
    }

    #[test]
    fn submission_and_input_aliases_are_validated_atomically() {
        let state = state(config());
        let mut connection = connection();
        let created = dispatch_request(
            &state,
            &mut connection,
            request(
                "session.create",
                1,
                json!({"source": "tui", "title": "fixture"}),
            ),
        );
        assert!(created.response.unwrap().error.is_none());
        let base = json!({
            "session_id": "session-1",
            "text": "hello",
            "submission_id": "submission-1",
            "input_id": "input-1"
        });
        let admitted = dispatch_request(&state, &mut connection, request("prompt.submit", 2, base));
        let admitted_events = admitted.events.len();
        let admitted = admitted.response.unwrap();
        assert!(admitted.error.is_none());
        let receipt = admitted.result.unwrap();
        assert_eq!(admitted_events, 3);

        // Each identifier independently replays the same receipt without lifecycle.
        for (index, key) in [(3, "submission_id"), (4, "input_id")] {
            let mut params = json!({"session_id": "session-1", "text": "hello"});
            params[key] = json!(if key == "submission_id" {
                "submission-1"
            } else {
                "input-1"
            });
            let replay = dispatch_request(
                &state,
                &mut connection,
                request("prompt.submit", index, params),
            );
            assert_eq!(replay.events.len(), 0);
            assert_eq!(replay.response.unwrap().result.unwrap(), receipt);
        }

        // A fresh submission id cannot smuggle a changed payload past the existing
        // input alias.
        let conflict = dispatch_request(
            &state,
            &mut connection,
            request(
                "prompt.submit",
                5,
                json!({
                    "session_id": "session-1",
                    "text": "changed",
                    "submission_id": "submission-2",
                    "input_id": "input-1"
                }),
            ),
        );
        let error = conflict.response.unwrap().error.unwrap();
        assert_eq!(error.message, "admission_conflict");
        assert_eq!(error.data.unwrap()["field"], "input_id");

        // The symmetric case: a fresh input id against the existing submission alias.
        let conflict = dispatch_request(
            &state,
            &mut connection,
            request(
                "prompt.submit",
                6,
                json!({
                    "session_id": "session-1",
                    "text": "changed",
                    "submission_id": "submission-1",
                    "input_id": "input-2"
                }),
            ),
        );
        let error = conflict.response.unwrap().error.unwrap();
        assert_eq!(error.message, "admission_conflict");
        assert_eq!(error.data.unwrap()["field"], "submission_id");

        // Identical payload through an existing alias and a fresh one replays and binds
        // the fresh alias; it never overwrites the existing entry.
        let replay = dispatch_request(
            &state,
            &mut connection,
            request(
                "prompt.submit",
                7,
                json!({
                    "session_id": "session-1",
                    "text": "hello",
                    "submission_id": "submission-3",
                    "input_id": "input-1"
                }),
            ),
        );
        assert_eq!(replay.events.len(), 0);
        assert_eq!(replay.response.unwrap().result.unwrap(), receipt);
        let rebound = dispatch_request(
            &state,
            &mut connection,
            request(
                "prompt.submit",
                8,
                json!({
                    "session_id": "session-1",
                    "text": "hello",
                    "submission_id": "submission-3"
                }),
            ),
        );
        assert_eq!(rebound.events.len(), 0);
        assert_eq!(rebound.response.unwrap().result.unwrap(), receipt);
        let conflict = dispatch_request(
            &state,
            &mut connection,
            request(
                "prompt.submit",
                9,
                json!({
                    "session_id": "session-1",
                    "text": "changed",
                    "submission_id": "submission-3"
                }),
            ),
        );
        assert_eq!(
            conflict.response.unwrap().error.unwrap().data.unwrap()["field"],
            "submission_id"
        );

        let admission_id = receipt["admission_id"].as_str().unwrap();
        let fetched = dispatch_request(
            &state,
            &mut connection,
            request(
                "prompt.receipt",
                10,
                json!({"session_id": "session-1", "admission_id": admission_id}),
            ),
        );
        assert_eq!(
            fetched.response.unwrap().result.unwrap()["admission_id"],
            receipt["admission_id"]
        );
    }

    #[test]
    fn notification_dispatch_performs_side_effect_without_a_response() {
        let state = state(config());
        let mut connection = connection();
        let notification = parse_rpc_frame(
            r#"{"jsonrpc":"2.0","method":"session.create","params":{"source":"tui"}}"#,
        )
        .unwrap();
        let IncomingRpc::Notification(notification) = notification else {
            panic!("expected notification");
        };
        let outcome = dispatch_notification(&state, &mut connection, notification);
        assert!(outcome.response.is_none());
        let guard = state.lock().unwrap();
        assert_eq!(guard.sessions.len(), 1);
        assert!(connection.attached_sessions.contains("session-1"));
    }

    #[test]
    fn admission_quotas_fail_closed_at_the_declared_session_limit() {
        let state = state(config());
        let mut connection = connection();
        let created = dispatch_request(
            &state,
            &mut connection,
            request("session.create", 1, json!({"source": "tui"})),
        );
        assert!(created.response.unwrap().error.is_none());
        for index in 0..MAX_MESSAGES_PER_SESSION {
            let result = dispatch_request(
                &state,
                &mut connection,
                request(
                    "prompt.submit",
                    index as i64 + 2,
                    json!({
                        "session_id": "session-1",
                        "text": "x",
                        "input_id": format!("quota-{index}")
                    }),
                ),
            );
            assert!(result.response.unwrap().error.is_none());
        }
        let exhausted = dispatch_request(
            &state,
            &mut connection,
            request(
                "prompt.submit",
                999,
                json!({
                    "session_id": "session-1",
                    "text": "x",
                    "input_id": "quota-overflow"
                }),
            ),
        );
        assert_eq!(
            exhausted.response.unwrap().error.unwrap().message,
            "quota_exceeded"
        );
    }

    #[test]
    fn replay_epoch_and_ring_retention_require_a_snapshot() {
        let state = state(config());
        let mut connection = connection();
        let created = dispatch_request(
            &state,
            &mut connection,
            request("session.create", 1, json!({"source": "tui"})),
        );
        let session_id = created.response.unwrap().result.unwrap()["session_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let mut state_guard = state.lock().unwrap();
        for index in 0..(MAX_EVENT_RING_ENTRIES + 1) {
            state_guard.add_event(
                &session_id,
                "status.update",
                json!({"kind": "test", "text": index.to_string()}),
                None,
            );
        }
        let (epoch, next_sequence) = {
            let session = state_guard.sessions.get(&session_id).unwrap();
            assert!(session.events.len() <= MAX_EVENT_RING_ENTRIES);
            (session.replay_epoch.clone(), session.next_sequence)
        };
        let old = state_guard
            .events_since(&session_id, 0, Some(&epoch))
            .unwrap();
        assert!(old.truncated);
        assert!(old.snapshot_required);
        let wrong_epoch = state_guard
            .events_since(&session_id, next_sequence, Some("old"))
            .unwrap();
        assert!(wrong_epoch.truncated);
        assert!(wrong_epoch.snapshot_required);
    }
    #[tokio::test]
    async fn control_protocol_duplex_harness_enforces_peer_binding() {
        let config = config();
        let tickets = Arc::new(TicketStore::new("test-instance", "default"));
        let protocol = ControlProtocol::new(&config, tickets, json!({"state": "ready"}), 7);
        let denied_protocol = protocol.clone();
        let (mut client, server) = tokio::io::duplex(CONTROL_MAX_RESPONSE_BYTES);
        let server_task = tokio::spawn(async move {
            protocol
                .serve(server, Some(7))
                .await
                .expect("control duplex should complete");
        });
        client
            .write_all(b"{\"protocol\":1,\"id\":1,\"verb\":\"status\"}\n")
            .await
            .unwrap();
        client.shutdown().await.unwrap();
        let mut bytes = Vec::new();
        client.read_to_end(&mut bytes).await.unwrap();
        server_task.await.unwrap();
        let response: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(response["ok"], true);
        assert_eq!(response["id"], 1);
        assert_eq!(response["result"]["state"], "ready");
        assert_eq!(
            denied_protocol.request(
                br#"{"protocol":1,"id":2,"verb":"status"}
"#,
                Some(8),
            )["error"],
            "authenticated private request required"
        );
    }

    #[test]
    fn session_controls_cover_receipt_cancel_detach_and_close() {
        let state = state(config());
        let mut connection = connection();
        let created = dispatch_request(
            &state,
            &mut connection,
            request("session.create", 1, json!({"source": "tui"})),
        );
        let session_id = created.response.unwrap().result.unwrap()["session_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let submitted = dispatch_request(
            &state,
            &mut connection,
            request(
                "prompt.submit",
                2,
                json!({
                    "session_id": &session_id,
                    "text": "hello",
                    "input_id": "input-1"
                }),
            ),
        );
        let admission_id = submitted.response.unwrap().result.unwrap()["admission_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let receipt = dispatch_request(
            &state,
            &mut connection,
            request(
                "prompt.receipt",
                3,
                json!({
                    "profile": "default",
                    "session_id": &session_id,
                    "admission_id": &admission_id,
                    "include_result": true
                }),
            ),
        );
        assert_eq!(
            receipt.response.unwrap().result.unwrap()["outcome"],
            "provider_unavailable"
        );
        let cancelled = dispatch_request(
            &state,
            &mut connection,
            request(
                "prompt.cancel",
                4,
                json!({
                    "profile": "default",
                    "session_id": &session_id,
                    "admission_id": &admission_id
                }),
            ),
        );
        assert_eq!(
            cancelled.response.unwrap().result.unwrap()["outcome"],
            "provider_unavailable"
        );
        let unknown = dispatch_request(
            &state,
            &mut connection,
            request(
                "prompt.cancel",
                5,
                json!({
                    "profile": "default",
                    "session_id": &session_id,
                    "admission_id": &admission_id,
                    "unexpected": true
                }),
            ),
        );
        assert_eq!(
            unknown.response.unwrap().error.unwrap().message,
            "invalid_params"
        );
        let wrong_detach = dispatch_request(
            &state,
            &mut connection,
            request(
                "session.detach",
                6,
                json!({
                    "session_id": &session_id,
                    "subscription_id": "wrong",
                    "end_reason": "user_request"
                }),
            ),
        );
        assert_eq!(
            wrong_detach.response.unwrap().result.unwrap()["detached"],
            false
        );
        let detached = dispatch_request(
            &state,
            &mut connection,
            request(
                "session.detach",
                7,
                json!({
                    "session_id": &session_id,
                    "subscription_id": format!("subscription-{session_id}"),
                    "end_reason": "user_request"
                }),
            ),
        );
        assert_eq!(detached.response.unwrap().result.unwrap()["detached"], true);
        let unsubscribed_submit = dispatch_request(
            &state,
            &mut connection,
            request(
                "prompt.submit",
                8,
                json!({
                    "session_id": &session_id,
                    "text": "after detach",
                    "input_id": "input-2"
                }),
            ),
        );
        assert_eq!(
            unsubscribed_submit.response.unwrap().error.unwrap().message,
            "permission_denied"
        );
        let resumed = dispatch_request(
            &state,
            &mut connection,
            request(
                "session.resume",
                9,
                json!({"session_id": &session_id, "omit_messages": true}),
            ),
        );
        assert!(resumed.response.unwrap().error.is_none());
        let closed = dispatch_request(
            &state,
            &mut connection,
            request(
                "session.close",
                10,
                json!({"profile": "default", "session_id": &session_id}),
            ),
        );
        assert_eq!(closed.response.unwrap().result.unwrap()["closed"], true);
        let after_close = dispatch_request(
            &state,
            &mut connection,
            request(
                "session.resume",
                11,
                json!({"session_id": &session_id, "omit_messages": true}),
            ),
        );
        assert_eq!(
            after_close.response.unwrap().error.unwrap().message,
            "not_found"
        );
    }
}
