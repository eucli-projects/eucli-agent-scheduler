use std::fmt;
use std::str::FromStr;

use chrono::{SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const EVENT_VERSION: u32 = 1;
pub const PREVIEW_MAX_BYTES: usize = 4096;

pub fn now_rfc3339() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionState {
    Starting,
    Idle,
    Running,
    WaitingPermission,
    Stopping,
    Stopped,
    Error,
}

impl SessionState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Starting => "starting",
            Self::Idle => "idle",
            Self::Running => "running",
            Self::WaitingPermission => "waiting_permission",
            Self::Stopping => "stopping",
            Self::Stopped => "stopped",
            Self::Error => "error",
        }
    }

    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Stopped | Self::Error)
    }

    pub fn is_active(self) -> bool {
        !self.is_terminal()
    }
}

impl fmt::Display for SessionState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for SessionState {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "starting" => Ok(Self::Starting),
            "idle" => Ok(Self::Idle),
            "running" => Ok(Self::Running),
            "waiting_permission" => Ok(Self::WaitingPermission),
            "stopping" => Ok(Self::Stopping),
            "stopped" => Ok(Self::Stopped),
            "error" => Ok(Self::Error),
            other => Err(format!("unknown session state '{other}'")),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionPolicy {
    #[default]
    Manual,
    AutoApprove,
    AutoApproveReads,
    AutoDeny,
}

impl PermissionPolicy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Manual => "manual",
            Self::AutoApprove => "auto_approve",
            Self::AutoApproveReads => "auto_approve_reads",
            Self::AutoDeny => "auto_deny",
        }
    }
}

impl fmt::Display for PermissionPolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for PermissionPolicy {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "manual" => Ok(Self::Manual),
            "auto_approve" => Ok(Self::AutoApprove),
            "auto_approve_reads" => Ok(Self::AutoApproveReads),
            "auto_deny" => Ok(Self::AutoDeny),
            other => Err(format!("unknown permission policy '{other}'")),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    EndTurn,
    MaxTokens,
    MaxTurnRequests,
    Refusal,
    Cancelled,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Usage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_used: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_size: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
}

impl Usage {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    pub fn merge(&mut self, other: &Usage) {
        if other.input_tokens.is_some() {
            self.input_tokens = other.input_tokens;
        }
        if other.output_tokens.is_some() {
            self.output_tokens = other.output_tokens;
        }
        if other.cached_input_tokens.is_some() {
            self.cached_input_tokens = other.cached_input_tokens;
        }
        if other.total_tokens.is_some() {
            self.total_tokens = other.total_tokens;
        }
        if other.context_used.is_some() {
            self.context_used = other.context_used;
        }
        if other.context_size.is_some() {
            self.context_size = other.context_size;
        }
        if other.cost_usd.is_some() {
            self.cost_usd = other.cost_usd;
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanEntry {
    pub content: String,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub priority: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionOption {
    pub id: String,
    pub name: String,
    pub kind: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PendingPermissionInfo {
    pub request_id: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_input: Option<Value>,
    #[serde(default)]
    pub options: Vec<PermissionOption>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ActiveTool {
    pub id: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub locations: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Event {
    pub v: u32,
    pub seq: u64,
    pub ts: String,
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn: Option<u64>,
    #[serde(flatten)]
    pub body: EventBody,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum EventBody {
    #[serde(rename = "session.started")]
    SessionStarted {
        agent: String,
        cwd: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        agent_session_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        adapter: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pid: Option<u32>,
    },
    #[serde(rename = "turn.started")]
    TurnStarted { prompt: String },
    #[serde(rename = "message.delta")]
    MessageDelta { text: String },
    #[serde(rename = "thought.delta")]
    ThoughtDelta { text: String },
    #[serde(rename = "message")]
    Message { text: String },
    #[serde(rename = "tool.started")]
    ToolStarted {
        id: String,
        title: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        kind: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        input: Option<Value>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        locations: Vec<String>,
    },
    #[serde(rename = "tool.updated")]
    ToolUpdated {
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        kind: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        input: Option<Value>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        locations: Vec<String>,
    },
    #[serde(rename = "tool.finished")]
    ToolFinished {
        id: String,
        status: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output: Option<String>,
    },
    #[serde(rename = "plan")]
    Plan { entries: Vec<PlanEntry> },
    #[serde(rename = "permission.requested")]
    PermissionRequested {
        request_id: String,
        title: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tool_call_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        kind: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        raw_input: Option<Value>,
        #[serde(default)]
        options: Vec<PermissionOption>,
    },
    #[serde(rename = "permission.answered")]
    PermissionAnswered {
        request_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        option_id: Option<String>,
        allow: bool,
        by: String,
    },
    #[serde(rename = "usage")]
    Usage(Usage),
    #[serde(rename = "config.changed")]
    ConfigChanged { option: String, value: String },
    #[serde(rename = "turn.finished")]
    TurnFinished {
        stop_reason: StopReason,
        #[serde(default, skip_serializing_if = "Usage::is_empty")]
        usage: Usage,
    },
    #[serde(rename = "turn.failed")]
    TurnFailed {
        error: String,
        #[serde(default)]
        retryable: bool,
    },
    #[serde(rename = "session.notice")]
    SessionNotice { text: String },
    #[serde(rename = "session.stopped")]
    SessionStopped { reason: String },
    #[serde(rename = "session.error")]
    SessionError { error: String },
}

impl EventBody {
    pub fn event_type(&self) -> &'static str {
        match self {
            Self::SessionStarted { .. } => "session.started",
            Self::TurnStarted { .. } => "turn.started",
            Self::MessageDelta { .. } => "message.delta",
            Self::ThoughtDelta { .. } => "thought.delta",
            Self::Message { .. } => "message",
            Self::ToolStarted { .. } => "tool.started",
            Self::ToolUpdated { .. } => "tool.updated",
            Self::ToolFinished { .. } => "tool.finished",
            Self::Plan { .. } => "plan",
            Self::PermissionRequested { .. } => "permission.requested",
            Self::PermissionAnswered { .. } => "permission.answered",
            Self::Usage(_) => "usage",
            Self::ConfigChanged { .. } => "config.changed",
            Self::TurnFinished { .. } => "turn.finished",
            Self::TurnFailed { .. } => "turn.failed",
            Self::SessionNotice { .. } => "session.notice",
            Self::SessionStopped { .. } => "session.stopped",
            Self::SessionError { .. } => "session.error",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProgressSnapshot {
    pub state: SessionState,
    pub last_seq: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_turn: Option<u64>,
    pub assistant_chars: u64,
    pub assistant_text_preview: String,
    #[serde(default)]
    pub active_tools: Vec<ActiveTool>,
    #[serde(default)]
    pub plan: Vec<PlanEntry>,
    #[serde(default)]
    pub pending_permissions: Vec<PendingPermissionInfo>,
    #[serde(default)]
    pub usage: Usage,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    #[serde(skip)]
    saw_delta_in_turn: bool,
}

impl Default for ProgressSnapshot {
    fn default() -> Self {
        Self {
            state: SessionState::Starting,
            last_seq: 0,
            current_turn: None,
            assistant_chars: 0,
            assistant_text_preview: String::new(),
            active_tools: Vec::new(),
            plan: Vec::new(),
            pending_permissions: Vec::new(),
            usage: Usage::default(),
            last_error: None,
            saw_delta_in_turn: false,
        }
    }
}

impl ProgressSnapshot {
    pub fn from_events<'a>(events: impl IntoIterator<Item = &'a Event>) -> Self {
        let mut snap = Self::default();
        for ev in events {
            snap.apply_event(ev);
        }
        snap
    }

    pub fn apply_event(&mut self, ev: &Event) {
        self.last_seq = self.last_seq.max(ev.seq);
        if ev.turn.is_some() {
            self.current_turn = ev.turn;
        }

        match &ev.body {
            EventBody::SessionStarted { .. } => {
                self.state = SessionState::Idle;
                self.last_error = None;
            }
            EventBody::TurnStarted { .. } => {
                self.state = SessionState::Running;
                self.last_error = None;
                self.saw_delta_in_turn = false;
            }
            EventBody::MessageDelta { text } => {
                self.saw_delta_in_turn = true;
                self.append_assistant_text(text);
            }
            EventBody::ThoughtDelta { .. } => {}
            EventBody::Message { text } => {
                if !self.saw_delta_in_turn {
                    self.append_assistant_text(text);
                }
            }
            EventBody::ToolStarted {
                id,
                title,
                kind,
                input,
                locations,
            } => {
                if let Some(existing) = self.active_tools.iter_mut().find(|t| t.id == *id) {
                    existing.title = title.clone();
                    if kind.is_some() {
                        existing.kind = kind.clone();
                    }
                    if input.is_some() {
                        existing.input = input.clone();
                    }
                    if !locations.is_empty() {
                        existing.locations = locations.clone();
                    }
                    existing.status = Some("running".to_string());
                } else {
                    self.active_tools.push(ActiveTool {
                        id: id.clone(),
                        title: title.clone(),
                        kind: kind.clone(),
                        input: input.clone(),
                        locations: locations.clone(),
                        status: Some("running".to_string()),
                    });
                }
            }
            EventBody::ToolUpdated {
                id,
                title,
                kind,
                input,
                locations,
            } => {
                if let Some(existing) = self.active_tools.iter_mut().find(|t| t.id == *id) {
                    if let Some(t) = title {
                        existing.title = t.clone();
                    }
                    if kind.is_some() {
                        existing.kind = kind.clone();
                    }
                    if input.is_some() {
                        existing.input = input.clone();
                    }
                    if !locations.is_empty() {
                        existing.locations = locations.clone();
                    }
                } else {
                    self.active_tools.push(ActiveTool {
                        id: id.clone(),
                        title: title.clone().unwrap_or_default(),
                        kind: kind.clone(),
                        input: input.clone(),
                        locations: locations.clone(),
                        status: Some("running".to_string()),
                    });
                }
            }
            EventBody::ToolFinished { id, .. } => {
                self.active_tools.retain(|t| t.id != *id);
            }
            EventBody::Plan { entries } => {
                self.plan = entries.clone();
            }
            EventBody::PermissionRequested {
                request_id,
                title,
                tool_call_id,
                kind,
                raw_input,
                options,
            } => {
                let info = PendingPermissionInfo {
                    request_id: request_id.clone(),
                    title: title.clone(),
                    tool_call_id: tool_call_id.clone(),
                    kind: kind.clone(),
                    raw_input: raw_input.clone(),
                    options: options.clone(),
                    created_at: Some(ev.ts.clone()),
                };
                if let Some(existing) = self
                    .pending_permissions
                    .iter_mut()
                    .find(|p| p.request_id == *request_id)
                {
                    *existing = info;
                } else {
                    self.pending_permissions.push(info);
                }
                self.state = SessionState::WaitingPermission;
            }
            EventBody::PermissionAnswered { request_id, .. } => {
                self.pending_permissions
                    .retain(|p| p.request_id != *request_id);
                if self.pending_permissions.is_empty()
                    && self.state == SessionState::WaitingPermission
                {
                    self.state = SessionState::Running;
                }
            }
            EventBody::Usage(usage) => {
                self.usage.merge(usage);
            }
            EventBody::ConfigChanged { .. } | EventBody::SessionNotice { .. } => {}
            EventBody::TurnFinished { usage, .. } => {
                if !usage.is_empty() {
                    self.usage.merge(usage);
                }
                self.active_tools.clear();
                self.pending_permissions.clear();
                self.state = SessionState::Idle;
                self.saw_delta_in_turn = false;
            }
            EventBody::TurnFailed { error, .. } => {
                self.last_error = Some(error.clone());
                self.active_tools.clear();
                self.pending_permissions.clear();
                self.state = SessionState::Idle;
                self.saw_delta_in_turn = false;
            }
            EventBody::SessionStopped { .. } => {
                self.active_tools.clear();
                self.pending_permissions.clear();
                self.state = SessionState::Stopped;
            }
            EventBody::SessionError { error } => {
                self.last_error = Some(error.clone());
                self.active_tools.clear();
                self.pending_permissions.clear();
                self.state = SessionState::Error;
            }
        }
    }

    fn append_assistant_text(&mut self, text: &str) {
        self.assistant_chars = self
            .assistant_chars
            .saturating_add(text.chars().count() as u64);
        self.assistant_text_preview.push_str(text);
        truncate_preview_tail(&mut self.assistant_text_preview, PREVIEW_MAX_BYTES);
    }
}

fn truncate_preview_tail(buf: &mut String, max_bytes: usize) {
    if buf.len() <= max_bytes {
        return;
    }
    let mut start = buf.len() - max_bytes;
    while start < buf.len() && !buf.is_char_boundary(start) {
        start += 1;
    }
    buf.drain(..start);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_event(seq: u64, turn: Option<u64>, body: EventBody) -> Event {
        Event {
            v: EVENT_VERSION,
            seq,
            ts: "2026-11-25T05:00:00.000Z".to_string(),
            session_id: "sess-1".to_string(),
            turn,
            body,
            raw: None,
        }
    }

    #[test]
    fn event_serializes_with_flat_type_tag() {
        let ev = mk_event(
            1,
            Some(2),
            EventBody::TurnFinished {
                stop_reason: StopReason::EndTurn,
                usage: Usage {
                    input_tokens: Some(10),
                    output_tokens: Some(25),
                    ..Usage::default()
                },
            },
        );
        assert_eq!(ev.body.event_type(), "turn.finished");
        let json = serde_json::to_string(&ev).unwrap();
        assert!(json.contains(r#""type":"turn.finished""#));
        assert!(json.contains(r#""stop_reason":"end_turn""#));
        let decoded: Event = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, ev);
    }

    #[test]
    fn all_event_body_variants_have_expected_type_names() {
        let cases = [
            (
                EventBody::SessionStarted {
                    agent: "codex".into(),
                    cwd: ".".into(),
                    agent_session_id: None,
                    adapter: None,
                    pid: None,
                },
                "session.started",
            ),
            (
                EventBody::TurnStarted {
                    prompt: "hi".into(),
                },
                "turn.started",
            ),
            (
                EventBody::MessageDelta { text: "a".into() },
                "message.delta",
            ),
            (
                EventBody::ThoughtDelta { text: "t".into() },
                "thought.delta",
            ),
            (
                EventBody::Message {
                    text: "full".into(),
                },
                "message",
            ),
            (
                EventBody::ToolStarted {
                    id: "t1".into(),
                    title: "Read".into(),
                    kind: None,
                    input: None,
                    locations: vec![],
                },
                "tool.started",
            ),
            (
                EventBody::ToolUpdated {
                    id: "t1".into(),
                    title: None,
                    kind: None,
                    input: None,
                    locations: vec![],
                },
                "tool.updated",
            ),
            (
                EventBody::ToolFinished {
                    id: "t1".into(),
                    status: "completed".into(),
                    title: None,
                    output: None,
                },
                "tool.finished",
            ),
            (EventBody::Plan { entries: vec![] }, "plan"),
            (
                EventBody::PermissionRequested {
                    request_id: "r1".into(),
                    title: "Run".into(),
                    tool_call_id: None,
                    kind: None,
                    raw_input: None,
                    options: vec![],
                },
                "permission.requested",
            ),
            (
                EventBody::PermissionAnswered {
                    request_id: "r1".into(),
                    option_id: Some("allow".into()),
                    allow: true,
                    by: "caller".into(),
                },
                "permission.answered",
            ),
            (EventBody::Usage(Usage::default()), "usage"),
            (
                EventBody::ConfigChanged {
                    option: "model".into(),
                    value: "gpt-5".into(),
                },
                "config.changed",
            ),
            (
                EventBody::TurnFinished {
                    stop_reason: StopReason::EndTurn,
                    usage: Usage::default(),
                },
                "turn.finished",
            ),
            (
                EventBody::TurnFailed {
                    error: "boom".into(),
                    retryable: false,
                },
                "turn.failed",
            ),
            (
                EventBody::SessionNotice {
                    text: "note".into(),
                },
                "session.notice",
            ),
            (
                EventBody::SessionStopped {
                    reason: "closed".into(),
                },
                "session.stopped",
            ),
            (
                EventBody::SessionError {
                    error: "crashed".into(),
                },
                "session.error",
            ),
        ];

        for (body, expected_type) in cases {
            assert_eq!(body.event_type(), expected_type);
            let value = serde_json::to_value(&body).unwrap();
            assert_eq!(value["type"], expected_type);
        }
    }

    #[test]
    fn progress_snapshot_folds_events_and_truncates_utf8_preview() {
        let long_chunk = "中".repeat(2000); // 6000 bytes, 2000 chars
        let events = vec![
            mk_event(
                1,
                None,
                EventBody::SessionStarted {
                    agent: "codex".into(),
                    cwd: "/repo".into(),
                    agent_session_id: Some("acp-1".into()),
                    adapter: None,
                    pid: Some(42),
                },
            ),
            mk_event(
                2,
                Some(1),
                EventBody::TurnStarted {
                    prompt: "go".into(),
                },
            ),
            mk_event(
                3,
                Some(1),
                EventBody::ToolStarted {
                    id: "tool-1".into(),
                    title: "Bash".into(),
                    kind: Some("execute".into()),
                    input: None,
                    locations: vec![],
                },
            ),
            mk_event(
                4,
                Some(1),
                EventBody::ToolUpdated {
                    id: "tool-1".into(),
                    title: Some("Bash ls".into()),
                    kind: None,
                    input: Some(serde_json::json!({"cmd": "ls"})),
                    locations: vec!["src/lib.rs".into()],
                },
            ),
            mk_event(
                5,
                Some(1),
                EventBody::PermissionRequested {
                    request_id: "perm-1".into(),
                    title: "Allow Bash?".into(),
                    tool_call_id: Some("tool-1".into()),
                    kind: Some("execute".into()),
                    raw_input: None,
                    options: vec![PermissionOption {
                        id: "allow".into(),
                        name: "Allow".into(),
                        kind: "allow_once".into(),
                    }],
                },
            ),
            mk_event(
                6,
                Some(1),
                EventBody::PermissionAnswered {
                    request_id: "perm-1".into(),
                    option_id: Some("allow".into()),
                    allow: true,
                    by: "caller".into(),
                },
            ),
            mk_event(
                7,
                Some(1),
                EventBody::ToolFinished {
                    id: "tool-1".into(),
                    status: "completed".into(),
                    title: None,
                    output: Some("ok".into()),
                },
            ),
            mk_event(
                8,
                Some(1),
                EventBody::Plan {
                    entries: vec![PlanEntry {
                        content: "Step 1".into(),
                        status: "completed".into(),
                        priority: "high".into(),
                    }],
                },
            ),
            mk_event(
                9,
                Some(1),
                EventBody::MessageDelta {
                    text: long_chunk.clone(),
                },
            ),
            mk_event(
                10,
                Some(1),
                EventBody::Message {
                    text: "ignored duplicate when delta seen".into(),
                },
            ),
            mk_event(
                11,
                Some(1),
                EventBody::TurnFinished {
                    stop_reason: StopReason::EndTurn,
                    usage: Usage {
                        output_tokens: Some(123),
                        ..Usage::default()
                    },
                },
            ),
        ];

        let snap = ProgressSnapshot::from_events(&events);
        assert_eq!(snap.state, SessionState::Idle);
        assert_eq!(snap.last_seq, 11);
        assert_eq!(snap.current_turn, Some(1));
        assert_eq!(snap.assistant_chars, 2000);
        assert!(snap.assistant_text_preview.len() <= PREVIEW_MAX_BYTES);
        assert!(snap.assistant_text_preview.ends_with("中"));
        assert!(snap.active_tools.is_empty());
        assert!(snap.pending_permissions.is_empty());
        assert_eq!(snap.plan.len(), 1);
        assert_eq!(snap.usage.output_tokens, Some(123));
    }
}
