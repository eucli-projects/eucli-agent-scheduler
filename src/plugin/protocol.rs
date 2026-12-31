use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

use crate::plugin::manifest::{PLUGIN_PROTOCOL_VERSION, PluginCapabilities};

#[derive(Debug, Error)]
pub enum ProtocolError {
    #[error("unsupported protocol version {actual} (expected {expected})")]
    InvalidProtocolVersion { expected: u32, actual: u32 },
    #[error("NDJSON frame must not contain embedded line breaks")]
    EmbeddedNewline,
    #[error("NDJSON line is empty")]
    EmptyLine,
    #[error("failed to serialize protocol message: {source}")]
    Serialize {
        #[source]
        source: serde_json::Error,
    },
    #[error("failed to deserialize protocol message: {source}")]
    Deserialize {
        #[source]
        source: serde_json::Error,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MigrationStatus {
    Success,
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MigrationState {
    DataUnchanged,
    Migrated,
    Recovered,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MigrationReport {
    pub status: MigrationStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub migration_state: Option<MigrationState>,
    #[serde(default)]
    pub error: Option<String>,
}

impl MigrationReport {
    pub fn is_allowed(&self) -> bool {
        self.status == MigrationStatus::Success
            && matches!(
                self.migration_state,
                Some(MigrationState::DataUnchanged | MigrationState::Migrated)
            )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionOpenMode {
    New,
    Resume,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WireManagedProcessKind {
    Shared,
    Session,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WireManagedProcess {
    pub process_id: String,
    pub kind: WireManagedProcessKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    pub command: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default)]
    pub session_ids: Vec<String>,
    pub started_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum WireContentBlock {
    Text {
        text: String,
    },
    Image {
        mime_type: String,
        data_base64: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        filename: Option<String>,
    },
    Resource {
        uri: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mime_type: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WireOptionChoice {
    pub value: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WireOptionDescriptor {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub category: String,
    pub option_type: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub choices: Vec<WireOptionChoice>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_value: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_value: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WirePermissionOption {
    pub id: String,
    pub name: String,
    pub kind: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WireElicitationFieldOption {
    pub value: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WireElicitationField {
    pub id: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub kind: String,
    #[serde(default)]
    pub required: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_value: Option<Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<WireElicitationFieldOption>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct WireUsage {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cached_input_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_used: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_size: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WirePlanEntry {
    pub content: String,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum WireEventBody {
    MessageDelta {
        text: String,
    },
    ThoughtDelta {
        text: String,
    },
    ToolStarted {
        id: String,
        title: String,
        #[serde(rename = "toolKind", default, skip_serializing_if = "Option::is_none")]
        kind: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        input: Option<Value>,
    },
    ToolOutput {
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stream: Option<String>,
        delta: String,
    },
    ToolCompleted {
        id: String,
        status: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    PlanUpdated {
        entries: Vec<WirePlanEntry>,
    },
    UsageUpdated {
        usage: WireUsage,
    },
    OptionsUpdated {
        options: Vec<WireOptionDescriptor>,
    },
    Notice {
        level: String,
        message: String,
    },
    Error {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        code: Option<String>,
        message: String,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostEnvelope {
    pub protocol_version: u32,
    #[serde(flatten)]
    pub message: HostMessage,
}

impl HostEnvelope {
    pub fn new(message: HostMessage) -> Self {
        Self {
            protocol_version: PLUGIN_PROTOCOL_VERSION,
            message,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum HostMessage {
    Hello {
        request_id: String,
        plugin_id: String,
        host_version: String,
        data_directory: String,
        #[serde(default)]
        plugin_config: BTreeMap<String, Value>,
    },
    Ping {
        sequence: u64,
    },
    Stop {
        request_id: String,
    },
    ProcessStop {
        request_id: String,
        process_id: String,
        reason: String,
    },
    SessionOptions {
        request_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cwd: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        plugin_config: Option<BTreeMap<String, Value>>,
    },
    SessionOpen {
        request_id: String,
        session_id: String,
        mode: SessionOpenMode,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        external_session_id: Option<String>,
        cwd: String,
        #[serde(default)]
        options: BTreeMap<String, Value>,
        #[serde(default)]
        env: BTreeMap<String, String>,
        permission_policy: String,
        #[serde(default)]
        plugin_config: BTreeMap<String, Value>,
    },
    SessionUpdate {
        request_id: String,
        session_id: String,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        options: BTreeMap<String, Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        permission_policy: Option<String>,
    },
    SessionClose {
        request_id: String,
        session_id: String,
        reason: String,
    },
    Prompt {
        request_id: String,
        session_id: String,
        turn: u64,
        blocks: Vec<WireContentBlock>,
    },
    Steer {
        request_id: String,
        session_id: String,
        turn: u64,
        blocks: Vec<WireContentBlock>,
    },
    Cancel {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        session_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target_request_id: Option<String>,
    },
    PermissionResponse {
        request_id: String,
        session_id: String,
        allow: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        option_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    ElicitationResponse {
        request_id: String,
        session_id: String,
        status: String,
        #[serde(default)]
        answers: BTreeMap<String, Value>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginEnvelope {
    pub protocol_version: u32,
    #[serde(flatten)]
    pub message: PluginMessage,
}

impl PluginEnvelope {
    pub fn new(message: PluginMessage) -> Self {
        Self {
            protocol_version: PLUGIN_PROTOCOL_VERSION,
            message,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum PluginMessage {
    Ready {
        request_id: String,
        plugin_id: String,
        #[serde(default)]
        capabilities: PluginCapabilities,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        options: Vec<WireOptionDescriptor>,
    },
    Pong {
        sequence: u64,
    },
    Stopped {
        request_id: String,
    },
    ProcessesUpdated {
        #[serde(default)]
        processes: Vec<WireManagedProcess>,
    },
    ProcessStopped {
        request_id: String,
        process_id: String,
        stopped: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    SessionOptionsResult {
        request_id: String,
        #[serde(default)]
        options: Vec<WireOptionDescriptor>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    SessionOpened {
        request_id: String,
        session_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        external_session_id: Option<String>,
        #[serde(default)]
        applied_options: BTreeMap<String, Value>,
        #[serde(default)]
        options: Vec<WireOptionDescriptor>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    SessionUpdated {
        request_id: String,
        session_id: String,
        #[serde(default)]
        applied_options: BTreeMap<String, Value>,
        #[serde(default)]
        options: Vec<WireOptionDescriptor>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    SessionClosed {
        request_id: String,
        session_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    TurnCompleted {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        session_id: String,
        turn: u64,
        stop_reason: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        usage: Option<WireUsage>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    SteerAck {
        request_id: String,
        session_id: String,
        turn: u64,
        outcome: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    Event {
        session_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turn: Option<u64>,
        body: WireEventBody,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        raw: Option<Value>,
    },
    PermissionRequest {
        request_id: String,
        session_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tool_call_id: Option<String>,
        title: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        kind: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        input: Option<Value>,
        #[serde(default)]
        options: Vec<WirePermissionOption>,
    },
    ElicitationRequest {
        request_id: String,
        session_id: String,
        title: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        description: Option<String>,
        #[serde(default)]
        fields: Vec<WireElicitationField>,
    },
    Error {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
        code: String,
        message: String,
    },
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProtocolVersionHeader {
    protocol_version: u32,
}

fn encode_framed_line<T: Serialize>(
    protocol_version: u32,
    envelope: &T,
) -> Result<String, ProtocolError> {
    if protocol_version != PLUGIN_PROTOCOL_VERSION {
        return Err(ProtocolError::InvalidProtocolVersion {
            expected: PLUGIN_PROTOCOL_VERSION,
            actual: protocol_version,
        });
    }
    let mut encoded =
        serde_json::to_string(envelope).map_err(|source| ProtocolError::Serialize { source })?;
    if encoded.contains('\n') || encoded.contains('\r') {
        return Err(ProtocolError::EmbeddedNewline);
    }
    encoded.push('\n');
    Ok(encoded)
}

fn sanitize_ndjson_line(line: &str) -> Result<&str, ProtocolError> {
    let without_lf = line.strip_suffix('\n').unwrap_or(line);
    let without_crlf = without_lf.strip_suffix('\r').unwrap_or(without_lf);
    if without_crlf.contains('\n') || without_crlf.contains('\r') {
        return Err(ProtocolError::EmbeddedNewline);
    }
    let trimmed = without_crlf.trim();
    if trimmed.is_empty() {
        return Err(ProtocolError::EmptyLine);
    }
    Ok(trimmed)
}

fn decode_versioned_line<T: serde::de::DeserializeOwned>(line: &str) -> Result<T, ProtocolError> {
    let trimmed = sanitize_ndjson_line(line)?;
    let header: ProtocolVersionHeader =
        serde_json::from_str(trimmed).map_err(|source| ProtocolError::Deserialize { source })?;
    if header.protocol_version != PLUGIN_PROTOCOL_VERSION {
        return Err(ProtocolError::InvalidProtocolVersion {
            expected: PLUGIN_PROTOCOL_VERSION,
            actual: header.protocol_version,
        });
    }
    serde_json::from_str(trimmed).map_err(|source| ProtocolError::Deserialize { source })
}

pub fn encode_host_line(envelope: &HostEnvelope) -> Result<String, ProtocolError> {
    encode_framed_line(envelope.protocol_version, envelope)
}

pub fn decode_host_line(line: &str) -> Result<HostEnvelope, ProtocolError> {
    decode_versioned_line(line)
}

pub fn encode_plugin_line(envelope: &PluginEnvelope) -> Result<String, ProtocolError> {
    encode_framed_line(envelope.protocol_version, envelope)
}

pub fn decode_plugin_line(line: &str) -> Result<PluginEnvelope, ProtocolError> {
    decode_versioned_line(line)
}

pub fn decode_migration_report(line: &str) -> Result<MigrationReport, ProtocolError> {
    let trimmed = sanitize_ndjson_line(line)?;
    serde_json::from_str(trimmed).map_err(|source| ProtocolError::Deserialize { source })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn host_messages_round_trip_with_ndjson_framing() {
        let fixtures = [
            json!({"protocolVersion":1,"type":"hello","requestId":"r1","pluginId":"generic-acp","hostVersion":"0.2.0","dataDirectory":"/data/rt","pluginConfig":{"cmd":"claude"}}),
            json!({"protocolVersion":1,"type":"ping","sequence":7}),
            json!({"protocolVersion":1,"type":"stop","requestId":"r2"}),
            json!({"protocolVersion":1,"type":"process_stop","requestId":"r2b","processId":"proc-1","reason":"stopped by operator"}),
            json!({"protocolVersion":1,"type":"session_options","requestId":"r3","cwd":"/repo","pluginConfig":{"p":"dev"}}),
            json!({"protocolVersion":1,"type":"session_open","requestId":"r4","sessionId":"s1","mode":"resume","externalSessionId":"ext-9","cwd":"/repo","options":{"model":"gpt-5"},"env":{"RUST_LOG":"info"},"permissionPolicy":"manual","pluginConfig":{}}),
            json!({"protocolVersion":1,"type":"session_update","requestId":"r4b","sessionId":"s1","options":{"model":"gpt-5-mini"},"permissionPolicy":"auto_approve"}),
            json!({"protocolVersion":1,"type":"session_update","requestId":"r4c","sessionId":"s1","permissionPolicy":"auto_approve"}),
            json!({"protocolVersion":1,"type":"session_close","requestId":"r5","sessionId":"s1","reason":"caller"}),
            json!({"protocolVersion":1,"type":"prompt","requestId":"r6","sessionId":"s1","turn":1,"blocks":[{"type":"text","text":"hello\nworld"},{"type":"image","mimeType":"image/png","dataBase64":"iVBORw0KGgo=","filename":"a.png"},{"type":"resource","uri":"file:///a.rs","mimeType":"text/plain","text":"fn main() {}"}]}),
            json!({"protocolVersion":1,"type":"steer","requestId":"r7","sessionId":"s1","turn":1,"blocks":[{"type":"text","text":"focus"}]}),
            json!({"protocolVersion":1,"type":"cancel","requestId":"r8","sessionId":"s1","targetRequestId":"r6"}),
            json!({"protocolVersion":1,"type":"permission_response","requestId":"p1","sessionId":"s1","allow":true,"optionId":"allow_once"}),
            json!({"protocolVersion":1,"type":"elicitation_response","requestId":"e1","sessionId":"s1","status":"submitted","answers":{"env":"staging"}}),
        ];
        for raw in fixtures {
            let env: HostEnvelope = serde_json::from_value(raw).unwrap();
            let encoded = encode_host_line(&env).unwrap();
            assert!(encoded.ends_with('\n') && !encoded[..encoded.len() - 1].contains('\n'));
            assert_eq!(decode_host_line(&encoded).unwrap(), env);
        }
        let constructed = HostEnvelope::new(HostMessage::Ping { sequence: 9 });
        assert_eq!(constructed.protocol_version, PLUGIN_PROTOCOL_VERSION);
    }

    #[test]
    fn plugin_messages_and_all_event_bodies_round_trip() {
        let opt = json!({"id":"model","name":"Model","description":"Pick","category":"model","optionType":"select","choices":[{"value":"gpt-5","label":"GPT-5"}],"defaultValue":"gpt-5","currentValue":"gpt-5"});
        let events = [
            json!({"kind":"message_delta","text":"hi"}),
            json!({"kind":"thought_delta","text":"hmm"}),
            json!({"kind":"tool_started","id":"t1","title":"Shell","toolKind":"execute","input":{"cmd":"ls"}}),
            json!({"kind":"tool_output","id":"t1","stream":"stdout","delta":"ok\n"}),
            json!({"kind":"tool_completed","id":"t1","status":"completed","output":"done"}),
            json!({"kind":"plan_updated","entries":[{"content":"test","status":"completed","priority":"high"}]}),
            json!({"kind":"usage_updated","usage":{"inputTokens":10,"outputTokens":5,"cachedInputTokens":2,"totalTokens":15,"contextUsed":15,"contextSize":128000,"costUsd":0.01}}),
            json!({"kind":"options_updated","options":[opt]}),
            json!({"kind":"notice","level":"info","message":"connected"}),
            json!({"kind":"error","code":"rate_limit","message":"slow down"}),
        ];
        let mut fixtures = vec![
            json!({"protocolVersion":1,"type":"ready","requestId":"r1","pluginId":"generic-acp","capabilities":{"resume":true,"steering":true},"options":[opt]}),
            json!({"protocolVersion":1,"type":"pong","sequence":7}),
            json!({"protocolVersion":1,"type":"stopped","requestId":"r2"}),
            json!({"protocolVersion":1,"type":"processes_updated","processes":[{"processId":"proc-shared","kind":"shared","pid":4242,"command":"claude-code --acp","cwd":"/repo","sessionIds":["s1","s2"],"startedAt":"2026-12-31T00:00:00Z"},{"processId":"proc-sess","kind":"session","command":"codex","startedAt":"2026-12-31T00:01:00Z"}]}),
            json!({"protocolVersion":1,"type":"process_stopped","requestId":"r2b","processId":"proc-shared","stopped":true}),
            json!({"protocolVersion":1,"type":"process_stopped","requestId":"r2c","processId":"proc-missing","stopped":false,"error":"not found"}),
            json!({"protocolVersion":1,"type":"session_options_result","requestId":"r3","options":[opt]}),
            json!({"protocolVersion":1,"type":"session_opened","requestId":"r4","sessionId":"s1","externalSessionId":"ext-9","appliedOptions":{"model":"gpt-5"},"options":[opt]}),
            json!({"protocolVersion":1,"type":"session_updated","requestId":"r4b","sessionId":"s1","appliedOptions":{"model":"gpt-5-mini"},"options":[opt]}),
            json!({"protocolVersion":1,"type":"session_updated","requestId":"r4c","sessionId":"s1","appliedOptions":{},"options":[],"error":"unsupported option"}),
            json!({"protocolVersion":1,"type":"session_closed","requestId":"r5","sessionId":"s1"}),
            json!({"protocolVersion":1,"type":"turn_completed","requestId":"r6","sessionId":"s1","turn":1,"stopReason":"end_turn","usage":{"inputTokens":10,"outputTokens":20}}),
            json!({"protocolVersion":1,"type":"steer_ack","requestId":"r7","sessionId":"s1","turn":1,"outcome":"injected"}),
            json!({"protocolVersion":1,"type":"permission_request","requestId":"p1","sessionId":"s1","toolCallId":"t1","title":"Allow?","kind":"edit","input":{"path":"a.rs"},"options":[{"id":"a","name":"Allow","kind":"allow_once"}]}),
            json!({"protocolVersion":1,"type":"elicitation_request","requestId":"e1","sessionId":"s1","title":"Env","description":"Pick","fields":[{"id":"env","label":"Env","kind":"select","required":true,"defaultValue":"staging","options":[{"value":"staging","label":"Staging"}]}]}),
            json!({"protocolVersion":1,"type":"error","requestId":"r1","code":"internal","message":"boom"}),
        ];
        for body in events {
            fixtures.push(json!({"protocolVersion":1,"type":"event","sessionId":"s1","turn":1,"body":body,"raw":{"src":"mock"}}));
        }
        for raw in fixtures {
            let env: PluginEnvelope = serde_json::from_value(raw).unwrap();
            let encoded = encode_plugin_line(&env).unwrap();
            assert!(encoded.ends_with('\n'));
            if matches!(
                env.message,
                PluginMessage::Event {
                    body: WireEventBody::ToolStarted { .. },
                    ..
                }
            ) {
                assert!(encoded.contains(r#""kind":"tool_started""#));
                assert!(encoded.contains(r#""toolKind":"execute""#));
            }
            assert_eq!(decode_plugin_line(&encoded).unwrap(), env);
        }
        let constructed = PluginEnvelope::new(PluginMessage::Pong { sequence: 9 });
        assert_eq!(constructed.protocol_version, PLUGIN_PROTOCOL_VERSION);
    }

    #[test]
    fn rejects_version_mismatch_malformed_lines_and_enforces_migration_rules() {
        for (line, expected_actual) in [
            (r#"{"protocolVersion":2,"type":"pong","sequence":1}"#, 2),
            (r#"{"protocolVersion":99,"type":"future_message"}"#, 99),
        ] {
            assert!(matches!(
                decode_plugin_line(line),
                Err(ProtocolError::InvalidProtocolVersion { expected: 1, actual })
                    if actual == expected_actual
            ));
        }
        assert!(matches!(
            decode_plugin_line("{not valid json"),
            Err(ProtocolError::Deserialize { .. })
        ));
        assert!(matches!(
            decode_plugin_line("   \n"),
            Err(ProtocolError::EmptyLine)
        ));
        assert!(matches!(
            decode_plugin_line(
                "{\"protocolVersion\":1,\"type\":\"pong\",\"sequence\":1}\n{\"protocolVersion\":1,\"type\":\"pong\",\"sequence\":2}"
            ),
            Err(ProtocolError::EmbeddedNewline)
        ));
        let bad_host = HostEnvelope {
            protocol_version: 2,
            message: HostMessage::Ping { sequence: 1 },
        };
        assert!(matches!(
            encode_host_line(&bad_host),
            Err(ProtocolError::InvalidProtocolVersion {
                expected: 1,
                actual: 2
            })
        ));
        for (raw, allowed) in [
            (
                r#"{"status":"success","migrationState":"data-unchanged","error":null}"#,
                true,
            ),
            (
                r#"{"status":"success","migrationState":"migrated","error":null}"#,
                true,
            ),
            (
                r#"{"status":"success","migrationState":"recovered","error":null}"#,
                false,
            ),
            (r#"{"status":"success","error":null}"#, false),
            (
                r#"{"status":"error","migrationState":"migrated","error":"corrupt"}"#,
                false,
            ),
        ] {
            assert_eq!(decode_migration_report(raw).unwrap().is_allowed(), allowed);
        }
    }
}
