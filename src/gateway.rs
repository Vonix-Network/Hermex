//! Small, native Rust foundation for the Hermes `hermes-gateway-v1` socket.
//!
//! The wire shapes in this module are copied from the v1.0.2 oracle's
//! `tui_gateway/contracts` models.  The implementation deliberately stops at
//! deterministic in-memory admission: it does not run providers, tools,
//! approvals, MCP, or durable storage.
#![allow(clippy::result_large_err)]

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use futures_util::{SinkExt, StreamExt};
use rand::{rngs::OsRng, RngCore};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{json, Map, Number, Value};
use std::collections::{BTreeMap, HashMap};
use std::fmt::{Display, Formatter};
use std::future::Future;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::net::{TcpListener, TcpStream};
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
    let method = object
        .get("method")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcParseError::InvalidRequest {
            id: id.clone(),
            message: "invalid request: method must be a non-empty string".to_owned(),
        })?;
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
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub kind: Option<String>,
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
    pub device: Option<Value>,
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
    #[serde(default)]
    pub include_sessions: Option<IncludeSessions>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum IncludeSessions {
    Bool(bool),
    Text(String),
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

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum MaxTurns {
    Integer(i64),
    Text(String),
}

fn default_true() -> bool {
    true
}

fn profile_include_sessions(value: Option<&IncludeSessions>) -> bool {
    match value {
        None => true,
        Some(IncludeSessions::Bool(value)) => *value,
        Some(IncludeSessions::Text(value)) => matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        ),
    }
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

// ── Ticket/auth foundation ─────────────────────────────────────────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TicketPurpose {
    Interactive,
    LocalControl,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TicketGrant {
    pub instance_id: String,
    pub profile_id: String,
    pub purpose: TicketPurpose,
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
    entries: Mutex<HashMap<String, TicketEntry>>,
}

impl TicketStore {
    pub fn new(instance_id: impl Into<String>, profile_id: impl Into<String>) -> Self {
        Self {
            instance_id: instance_id.into(),
            profile_id: profile_id.into(),
            ttl: Duration::from_secs(30),
            max_entries: 1024,
            entries: Mutex::new(HashMap::new()),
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
        self.mint_at(purpose, Instant::now())
    }

    pub fn mint_at(&self, purpose: TicketPurpose, now: Instant) -> Result<String, TicketError> {
        let mut entries = self.entries.lock().map_err(|_| TicketError::Capacity)?;
        entries.retain(|_, entry| entry.grant.expires_at > now);
        if entries.len() >= self.max_entries {
            return Err(TicketError::Capacity);
        }
        let mut bytes = [0_u8; 32];
        OsRng.fill_bytes(&mut bytes);
        let ticket = URL_SAFE_NO_PAD.encode(bytes);
        entries.insert(
            ticket.clone(),
            TicketEntry {
                grant: TicketGrant {
                    instance_id: self.instance_id.clone(),
                    profile_id: self.profile_id.clone(),
                    purpose,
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
        if ticket.is_empty()
            || ticket.len() > 256
            || !ticket
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
        {
            return Err(TicketError::Invalid);
        }
        let mut entries = self.entries.lock().map_err(|_| TicketError::Invalid)?;
        let entry = entries.get(ticket).ok_or(TicketError::Invalid)?;
        if entry.grant.expires_at <= now {
            entries.remove(ticket);
            return Err(TicketError::Expired);
        }
        if entry.grant.instance_id != instance_id
            || entry.grant.profile_id != profile_id
            || entry.grant.purpose != purpose
        {
            return Err(TicketError::BindingMismatch);
        }
        let entry = entries.remove(ticket).ok_or(TicketError::Invalid)?;
        Ok(entry.grant)
    }

    pub fn outstanding(&self) -> bool {
        let now = Instant::now();
        self.entries
            .lock()
            .map(|entries| entries.values().any(|entry| entry.grant.expires_at > now))
            .unwrap_or(false)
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
            let key = part.split('=').next().unwrap_or_default();
            key == "ticket"
        })
    })
}

// ── In-memory authority and WebSocket runtime ───────────────────────────────────────────────

#[derive(Clone, Debug)]
pub struct GatewayConfig {
    pub bind_addr: SocketAddr,
    pub instance_id: String,
    pub profile_id: String,
}

#[derive(Debug)]
pub enum GatewayError {
    Io(std::io::Error),
    Ticket(TicketError),
    Protocol(String),
}

impl Display for GatewayError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(error) => write!(f, "gateway I/O: {error}"),
            Self::Ticket(error) => write!(f, "gateway ticket: {error}"),
            Self::Protocol(message) => write!(f, "gateway protocol: {message}"),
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
}

#[derive(Debug)]
struct SessionRecord {
    id: String,
    source: String,
    cwd: Option<String>,
    title: String,
    messages: Vec<TranscriptMessage>,
    events: Vec<StoredEvent>,
    revision: u64,
    next_sequence: u64,
    execution_generation: u64,
}

#[derive(Debug)]
struct GatewayState {
    config: GatewayConfig,
    sessions: BTreeMap<String, SessionRecord>,
    next_session: u64,
    next_admission: u64,
}

#[derive(Debug)]
pub struct GatewayServer {
    config: GatewayConfig,
}

pub struct GatewayRuntime {
    listener: TcpListener,
    state: Arc<Mutex<GatewayState>>,
    tickets: Arc<TicketStore>,
    config: GatewayConfig,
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
        let listener = TcpListener::bind(self.config.bind_addr).await?;
        let tickets = Arc::new(TicketStore::new(
            self.config.instance_id.clone(),
            self.config.profile_id.clone(),
        ));
        let state = Arc::new(Mutex::new(GatewayState {
            config: self.config.clone(),
            sessions: BTreeMap::new(),
            next_session: 1,
            next_admission: 1,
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

    pub async fn run(self) -> Result<(), GatewayError> {
        self.run_until(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await
    }

    pub async fn run_until<F>(self, shutdown: F) -> Result<(), GatewayError>
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let GatewayRuntime {
            listener,
            state,
            tickets,
            config,
        } = self;
        let shutdown = Box::pin(shutdown);
        tokio::pin!(shutdown);
        loop {
            tokio::select! {
                accepted = listener.accept() => {
                    let (stream, _) = accepted?;
                    let state = Arc::clone(&state);
                    let tickets = Arc::clone(&tickets);
                    let config = config.clone();
                    tokio::spawn(async move {
                        let _ = serve_connection(stream, state, tickets, config).await;
                    });
                }
                () = &mut shutdown => break,
            }
        }
        Ok(())
    }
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
    let mut socket = accept_hdr_async_with_config(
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
            callback_tickets
                .redeem(
                    &ticket,
                    &callback_config.instance_id,
                    &callback_config.profile_id,
                    TicketPurpose::Interactive,
                )
                .map_err(|_| handshake_error(StatusCode::UNAUTHORIZED, "unauthorized"))?;
            response.headers_mut().insert(
                "Sec-WebSocket-Protocol",
                HeaderValue::from_static(GATEWAY_WS_PROTOCOL),
            );
            Ok(response)
        },
        Some(protocol_config),
    )
    .await
    .map_err(|error| GatewayError::Protocol(error.to_string()))?;

    let ready = GatewayEvent {
        jsonrpc: "2.0".to_owned(),
        method: "event".to_owned(),
        params: GatewayEventParams {
            event_type: "gateway.ready".to_owned(),
            payload: serde_json::to_value(GatewayReadyPayload {
                skin: SkinPayload {
                    name: "default".to_owned(),
                    ..SkinPayload::default()
                },
                change_events: false,
                replay_epoch: format!("{}-epoch-1", config.instance_id),
                heartbeat: Some(true),
                session_authority: Some(true),
                skin_etag: "".to_owned(),
                skin_profile: Some(config.profile_id.clone()),
                profile_skins: None,
                resumed_handshake: Some(true),
            })
            .map_err(|error| GatewayError::Protocol(error.to_string()))?,
            extra: BTreeMap::new(),
        },
    };
    send_json(&mut socket, &ready).await?;

    loop {
        let next = timeout(REQUEST_TIMEOUT, socket.next()).await;
        let message = match next {
            Ok(Some(Ok(message))) => message,
            Ok(Some(Err(error))) => return Err(GatewayError::Protocol(error.to_string())),
            Ok(None) => return Ok(()),
            Err(_) => return Ok(()),
        };
        match message {
            Message::Text(text) => {
                let outcome = match parse_rpc_frame(&text) {
                    Ok(IncomingRpc::Request(request)) => dispatch_request(&state, request),
                    Ok(IncomingRpc::Notification(_)) => DispatchOutcome {
                        response: None,
                        events: Vec::new(),
                    },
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
            Message::Ping(payload) => socket
                .send(Message::Pong(payload))
                .await
                .map_err(ws_error)?,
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
    let text =
        serde_json::to_string(value).map_err(|error| GatewayError::Protocol(error.to_string()))?;
    socket.send(Message::Text(text)).await.map_err(ws_error)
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

fn storage_unavailable(id: JsonRpcId) -> JsonRpcResponse {
    error_response(
        id,
        STORAGE_UNAVAILABLE_CODE,
        "storage_unavailable",
        Some(json!({"reason": "storage_unavailable"})),
    )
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
        return Err(invalid_params(id.clone(), "params must be an object"));
    }
    serde_json::from_value(value).map_err(|error| invalid_params(id.clone(), error.to_string()))
}

fn dispatch_request(state: &Arc<Mutex<GatewayState>>, request: JsonRpcRequest) -> DispatchOutcome {
    let id = request.id.clone();
    let mut state = match state.lock() {
        Ok(state) => state,
        Err(_) => {
            return DispatchOutcome {
                response: Some(storage_unavailable(id)),
                events: Vec::new(),
            }
        }
    };
    let result = match request.method.as_str() {
        "gateway.ping" => match typed_params::<RuntimeDescribeParams>(&id, request.params) {
            Ok(_) => Ok((success_response(id, json!({"ok": true})), Vec::new())),
            Err(error) => Err(error),
        },
        "runtime.describe" => match typed_params::<RuntimeDescribeParams>(&id, request.params) {
            Ok(_) => Ok((success_response(id, state.runtime_describe()), Vec::new())),
            Err(error) => Err(error),
        },
        "client.hello" => match typed_params::<ClientHelloParams>(&id, request.params) {
            Ok(params) => state.client_hello(id, params),
            Err(error) => Err(error),
        },
        "profiles.list" => match typed_params::<ProfileListParams>(&id, request.params) {
            Ok(params) => state.profiles_list(id, params),
            Err(error) => Err(error),
        },
        "session.create" => match typed_params::<SessionCreateParams>(&id, request.params) {
            Ok(params) => state.session_create(id, params),
            Err(error) => Err(error),
        },
        "session.resume" => match typed_params::<SessionResumeParams>(&id, request.params) {
            Ok(params) => state.session_resume(id, params),
            Err(error) => Err(error),
        },
        "session.list" => match typed_params::<SessionListParams>(&id, request.params) {
            Ok(params) => state.session_list(id, params),
            Err(error) => Err(error),
        },
        "session.events.since" => {
            match typed_params::<SessionEventsSinceParams>(&id, request.params) {
                Ok(params) => state.session_events_since(id, params),
                Err(error) => Err(error),
            }
        }
        "prompt.submit" => match typed_params::<SessionSubmitParams>(&id, request.params) {
            Ok(params) => state.prompt_submit(id, params),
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
    match result {
        Ok((response, events)) => DispatchOutcome {
            response: Some(response),
            events,
        },
        Err(response) => DispatchOutcome {
            response: Some(response),
            events: Vec::new(),
        },
    }
}

impl GatewayState {
    fn runtime_describe(&self) -> RuntimeDescribeResult {
        RuntimeDescribeResult {
            instance_id: self.config.instance_id.clone(),
            profile_id: self.config.profile_id.clone(),
            authority_epoch: 1,
            capabilities: vec![
                "durable-admission-v1".to_owned(),
                "event-replay-v1".to_owned(),
                "session-client-v1".to_owned(),
            ],
            session_create: SessionCreateDescriptor {
                sources: vec!["acp", "cli", "gui", "oneshot", "tool", "tui"]
                    .into_iter()
                    .map(str::to_owned)
                    .collect(),
                parameters: vec![
                    "accept_hooks",
                    "api_key",
                    "base_url",
                    "checkpoints",
                    "client",
                    "client_env",
                    "cwd",
                    "cwd_explicit",
                    "editor",
                    "follow_profile_config",
                    "ignore_rules",
                    "ignore_user_config",
                    "max_turns",
                    "model",
                    "pass_session_id",
                    "project_id",
                    "provider",
                    "reasoning",
                    "request_id",
                    "row_cwd",
                    "run_budget",
                    "safe_mode",
                    "service_tier",
                    "skills",
                    "source",
                    "title",
                    "toolsets",
                    "verbose",
                    "yolo",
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

    fn check_profile(&self, requested: Option<&str>) -> Result<(), JsonRpcResponse> {
        if requested.is_some_and(|profile| profile != self.config.profile_id) {
            Err(error_response(
                JsonRpcId::Null,
                INVALID_PARAMS_CODE,
                "profile_mismatch",
                Some(json!({"reason": "profile_mismatch"})),
            ))
        } else {
            Ok(())
        }
    }

    fn profiles_list(
        &self,
        id: JsonRpcId,
        params: ProfileListParams,
    ) -> Result<(JsonRpcResponse, Vec<GatewayEvent>), JsonRpcResponse> {
        if let Err(mut error) = self.check_profile(params.profile.as_deref()) {
            if let Some(existing) = error.error.as_mut() {
                existing.data = Some(json!({"reason": "profile_mismatch"}));
            }
            error.id = id;
            return Err(error);
        }
        let last_session =
            self.sessions
                .values()
                .next_back()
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
            profiles: vec![CanonicalProfileRow {
                name: self.config.profile_id.clone(),
                path: self.config.profile_id.clone(),
                is_default: true,
                last_session: if profile_include_sessions(params.include_sessions.as_ref()) {
                    last_session
                } else {
                    None
                },
                ..CanonicalProfileRow::default()
            }],
            bot_mode_protocol: true,
            install_id: self.config.instance_id.clone(),
        };
        Ok((success_response(id, result), Vec::new()))
    }

    fn session_create(
        &mut self,
        id: JsonRpcId,
        params: SessionCreateParams,
    ) -> Result<(JsonRpcResponse, Vec<GatewayEvent>), JsonRpcResponse> {
        if let Err(mut error) = self.check_profile(params.profile.as_deref()) {
            error.id = id;
            return Err(error);
        }
        if !["cli", "tui", "gui", "acp", "tool", "oneshot"].contains(&params.source.as_str()) {
            return Err(invalid_params(id, "source is not supported"));
        }
        let session_id = format!("session-{}", self.next_session);
        self.next_session += 1;
        let title = params.title.clone().unwrap_or_default();
        self.sessions.insert(
            session_id.clone(),
            SessionRecord {
                id: session_id.clone(),
                source: params.source.clone(),
                cwd: params.cwd.clone(),
                title,
                messages: Vec::new(),
                events: Vec::new(),
                revision: 1,
                next_sequence: 0,
                execution_generation: 0,
            },
        );
        let snapshot = self
            .snapshot(&session_id, false)
            .map_err(|reason| invalid_params(id.clone(), reason))?;
        Ok((success_response(id, snapshot), Vec::new()))
    }

    fn session_resume(
        &self,
        id: JsonRpcId,
        params: SessionResumeParams,
    ) -> Result<(JsonRpcResponse, Vec<GatewayEvent>), JsonRpcResponse> {
        if let Err(mut error) = self.check_profile(params.profile.as_deref()) {
            error.id = id;
            return Err(error);
        }
        if params
            .latest
            .as_deref()
            .is_some_and(|latest| !matches!(latest, "cli" | "tui"))
        {
            return Err(invalid_params(id, "latest must be cli or tui"));
        }
        let session_id =
            if params.session_id.is_empty() {
                self.sessions.keys().next_back().cloned().ok_or_else(|| {
                    error_response(id.clone(), INVALID_PARAMS_CODE, "not_found", None)
                })?
            } else {
                params.session_id
            };
        if !self.sessions.contains_key(&session_id) {
            return Err(error_response(id, INVALID_PARAMS_CODE, "not_found", None));
        }
        let snapshot = self
            .snapshot(&session_id, params.omit_messages)
            .map_err(|reason| invalid_params(id.clone(), reason))?;
        Ok((success_response(id, snapshot), Vec::new()))
    }

    fn session_list(
        &self,
        id: JsonRpcId,
        params: SessionListParams,
    ) -> Result<(JsonRpcResponse, Vec<GatewayEvent>), JsonRpcResponse> {
        if let Err(mut error) = self.check_profile(params.profile.as_deref()) {
            error.id = id;
            return Err(error);
        }
        if !matches!(params.scope.as_str(), "live" | "stored") || !(1..=200).contains(&params.limit)
        {
            return Err(invalid_params(id, "scope or limit is invalid"));
        }
        let sessions = self
            .sessions
            .values()
            .rev()
            .take(params.limit as usize)
            .map(|session| CanonicalSessionListRow {
                session_id: session.id.clone(),
                id: session.id.clone(),
                title: session.title.clone(),
                source: Some(session.source.clone()),
                message_count: session.messages.len() as u64,
                running: false,
                model: None,
                resolved_id: Some(session.id.clone()),
                root_title: Some(session.title.clone()),
                started_at: None,
                extra: BTreeMap::new(),
            })
            .collect();
        Ok((
            success_response(
                id,
                CanonicalListResult {
                    sessions,
                    scope: params.scope,
                    next_cursor: None,
                },
            ),
            Vec::new(),
        ))
    }

    fn session_events_since(
        &self,
        id: JsonRpcId,
        params: SessionEventsSinceParams,
    ) -> Result<(JsonRpcResponse, Vec<GatewayEvent>), JsonRpcResponse> {
        if let Err(mut error) = self.check_profile(params.profile.as_deref()) {
            error.id = id;
            return Err(error);
        }
        let session = self
            .sessions
            .get(&params.session_id)
            .ok_or_else(|| error_response(id.clone(), INVALID_PARAMS_CODE, "not_found", None))?;
        let result = self.events_since(
            session,
            params.last_sequence.max(params.last_seen),
            params.replay_epoch.as_deref(),
        );
        Ok((success_response(id, result), Vec::new()))
    }

    fn client_hello(
        &self,
        id: JsonRpcId,
        params: ClientHelloParams,
    ) -> Result<(JsonRpcResponse, Vec<GatewayEvent>), JsonRpcResponse> {
        if params.watermarks.len() > 256
            || params.session_epochs.len() > 256
            || params.session_profiles.len() > 256
        {
            return Err(invalid_params(id, "client.hello maps exceed 256 entries"));
        }
        let mut replay = Vec::new();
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
            let Some(session) = self.sessions.get(&session_id) else {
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
            };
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
            let epoch = params.session_epochs.get(&session.id).map(String::as_str);
            let result = self.events_since(session, watermark as u64, epoch);
            replay.push(SessionReplaySnapshot {
                session_id: session.id.clone(),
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
        let _ = params.capabilities;
        Ok((
            success_response(
                id,
                SessionResumedResult {
                    capabilities_result: ClientCapabilitiesResult {
                        server_requests: Vec::new(),
                        declines_not_shown: false,
                        canonical_clarify_batch: false,
                        client_activity: false,
                        client_activity_connection: false,
                        project_sessions_paging: false,
                        device_bridge: false,
                        device_bridge_profiles: false,
                        device_bridge_connections: false,
                    },
                    skin_etag: String::new(),
                    per_session_replay: replay,
                    open_requests: Vec::new(),
                },
            ),
            Vec::new(),
        ))
    }

    fn prompt_submit(
        &mut self,
        id: JsonRpcId,
        params: SessionSubmitParams,
    ) -> Result<(JsonRpcResponse, Vec<GatewayEvent>), JsonRpcResponse> {
        if let Err(mut error) = self.check_profile(params.profile.as_deref()) {
            error.id = id;
            return Err(error);
        }
        if params.text.is_empty() {
            return Err(invalid_params(id, "text must not be empty"));
        }
        if params
            .display_kind
            .as_deref()
            .is_some_and(|kind| kind != "hidden")
        {
            return Err(invalid_params(id, "display_kind must be hidden"));
        }
        let admission_id = format!("admission-{}", self.next_admission);
        self.next_admission += 1;
        let receipt = {
            let session = self.sessions.get_mut(&params.session_id).ok_or_else(|| {
                error_response(id.clone(), INVALID_PARAMS_CODE, "not_found", None)
            })?;
            session.messages.push(TranscriptMessage {
                role: "user".to_owned(),
                text: Some(params.text.clone()),
                ..TranscriptMessage::default()
            });
            session.revision += 1;
            AdmissionStatus {
                admission_id: admission_id.clone(),
                reference: CanonicalSessionRef {
                    profile_id: self.config.profile_id.clone(),
                    session_id: params.session_id.clone(),
                },
                sequence: session.next_sequence + 1,
                status: "terminal".to_owned(),
                outcome: Some("provider_unavailable".to_owned()),
                authority_epoch: 1,
                execution_generation: None,
            }
        };
        let events = vec![
            self.add_event(
                &params.session_id,
                "message.start",
                json!({"turn_id": admission_id}),
                Some(admission_id.clone()),
            ),
            self.add_event(
                &params.session_id,
                "error",
                json!({"message": "provider execution unavailable", "code": "provider_unavailable"}),
                Some(admission_id.clone()),
            ),
            self.add_event(
                &params.session_id,
                "message.complete",
                json!({
                    "text": "",
                    "status": "error",
                    "error": "provider execution unavailable",
                    "failure_reason": "provider_unavailable"
                }),
                Some(admission_id),
            ),
        ];
        Ok((
            success_response(id, CanonicalSubmitResult::Admission(receipt)),
            events.into_iter().map(event_frame).collect(),
        ))
    }

    fn snapshot(
        &self,
        session_id: &str,
        omit_messages: bool,
    ) -> Result<CanonicalSnapshot, &'static str> {
        let session = self.sessions.get(session_id).ok_or("not_found")?;
        Ok(CanonicalSnapshot {
            session_id: session.id.clone(),
            stored_session_id: session.id.clone(),
            messages: if omit_messages {
                Vec::new()
            } else {
                session.messages.clone()
            },
            messages_omitted: omit_messages.then_some(true),
            display_messages: None,
            message_count: session.messages.len() as u64,
            running: false,
            authority_epoch: 1,
            replay_epoch: self.replay_epoch(),
            last_sequence: session.next_sequence,
            subscription_id: format!("subscription-{}", session.id),
            revision: session.revision,
            execution_generation: session.execution_generation,
            pending: Vec::new(),
            queue_held: None,
            prompts: Vec::new(),
            info: CanonicalSnapshotInfo {
                desktop_protocol: GATEWAY_WS_PROTOCOL.to_owned(),
                source: Some(session.source.clone()),
                model: None,
                lazy: Some(false),
                profile_id: Some(self.config.profile_id.clone()),
                profile_name: Some(self.config.profile_id.clone()),
                cwd: session.cwd.clone(),
                title: (!session.title.is_empty()).then_some(session.title.clone()),
                archived: Some(false),
                extra: BTreeMap::new(),
            },
            pending_connection: None,
            todo_state: None,
            open_requests: Some(Vec::new()),
        })
    }

    fn replay_epoch(&self) -> String {
        format!("{}-epoch-1", self.config.instance_id)
    }

    fn events_since(
        &self,
        session: &SessionRecord,
        watermark: u64,
        epoch: Option<&str>,
    ) -> CanonicalEventsResult {
        let replay_epoch = self.replay_epoch();
        let snapshot_required = epoch.is_some_and(|value| value != replay_epoch);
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
        CanonicalEventsResult {
            count: events.len(),
            events,
            latest_seq: session.next_sequence,
            last_sequence: session.next_sequence,
            epoch: replay_epoch.clone(),
            replay_epoch,
            truncated: false,
            snapshot_required,
            open_requests: Some(Vec::new()),
        }
    }

    fn add_event(
        &mut self,
        session_id: &str,
        event_type: &str,
        payload: Value,
        admission_id: Option<String>,
    ) -> CanonicalReplayEvent {
        let epoch = self.replay_epoch();
        let session = self
            .sessions
            .get_mut(session_id)
            .expect("session checked before event append");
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
            authority_epoch: Some(1),
            execution_generation: Some(session.execution_generation),
            admission_id,
        };
        session.events.push(StoredEvent {
            event: event.clone(),
        });
        event
    }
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
                if let Some(admission_id) = event.admission_id {
                    extra.insert("admission_id".to_owned(), Value::String(admission_id));
                }
                extra
            },
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> GatewayConfig {
        GatewayConfig {
            bind_addr: "127.0.0.1:0".parse().unwrap(),
            instance_id: "test-instance".to_owned(),
            profile_id: "default".to_owned(),
        }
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
            change_events: false,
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
        assert!(store
            .redeem_at(
                &ticket,
                "instance",
                "profile",
                TicketPurpose::Interactive,
                now
            )
            .is_ok());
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
        assert!(!query_contains_ticket(Some("profile=default")));
    }

    #[test]
    fn malformed_and_unknown_requests_have_deterministic_errors() {
        assert_eq!(parse_rpc_frame("{"), Err(RpcParseError::Parse));
        let malformed = parse_rpc_frame(r#"{"jsonrpc":"2.0","id":1}"#).unwrap_err();
        assert!(matches!(malformed, RpcParseError::InvalidRequest { .. }));
        let state = Arc::new(Mutex::new(GatewayState {
            config: config(),
            sessions: BTreeMap::new(),
            next_session: 1,
            next_admission: 1,
        }));
        let outcome = dispatch_request(&state, request("not.implemented", 1, json!({})));
        let unknown = outcome.response.unwrap().error.unwrap();
        assert_eq!(unknown.code, -32601);
        assert!(unknown
            .message
            .contains("not available on this Hermes backend"));

        let invalid = dispatch_request(
            &state,
            request("session.create", 2, json!({"unexpected": true})),
        );
        assert_eq!(
            invalid.response.unwrap().error.unwrap().code,
            INVALID_PARAMS_CODE
        );

        let invalid_required =
            dispatch_request(&state, request("session.events.since", 3, json!({})));
        assert_eq!(
            invalid_required.response.unwrap().error.unwrap().code,
            INVALID_PARAMS_CODE
        );

        let poisoned = Arc::clone(&state);
        let _ = std::thread::spawn(move || {
            let _guard = poisoned.lock().unwrap();
            panic!("intentional mutex poison for storage error contract");
        })
        .join();
        let storage = dispatch_request(&state, request("profiles.list", 4, json!({})));
        assert_eq!(
            storage.response.unwrap().error.unwrap().code,
            STORAGE_UNAVAILABLE_CODE
        );
    }

    #[test]
    fn prompt_admission_emits_receipt_and_failure_lifecycle_without_assistant_text() {
        let state = Arc::new(Mutex::new(GatewayState {
            config: config(),
            sessions: BTreeMap::new(),
            next_session: 1,
            next_admission: 1,
        }));
        let created = dispatch_request(
            &state,
            request("session.create", 1, json!({"source": "tui"})),
        );
        assert!(created.response.unwrap().error.is_none());
        let submitted = dispatch_request(
            &state,
            request(
                "prompt.submit",
                2,
                json!({"session_id": "session-1", "text": "hello"}),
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
}
