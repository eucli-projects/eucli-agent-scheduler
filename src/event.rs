use std::collections::{BTreeMap, HashMap};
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
    WaitingInput,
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
            Self::WaitingInput => "waiting_input",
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
            "waiting_input" => Ok(Self::WaitingInput),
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
        self.input_tokens = other.input_tokens.or(self.input_tokens);
        self.output_tokens = other.output_tokens.or(self.output_tokens);
        self.cached_input_tokens = other.cached_input_tokens.or(self.cached_input_tokens);
        self.total_tokens = other.total_tokens.or(self.total_tokens);
        self.context_used = other.context_used.or(self.context_used);
        self.context_size = other.context_size.or(self.context_size);
        self.cost_usd = other.cost_usd.or(self.cost_usd);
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PromptInputBlock {
    Text {
        text: String,
    },
    Image {
        mime_type: String,
        data_base64: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        filename: Option<String>,
    },
    ImageAttachment {
        attachment_id: String,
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
#[serde(tag = "type", rename_all = "snake_case")]
pub enum StoredContentBlock {
    Text {
        text: String,
    },
    Image {
        attachment_id: String,
        mime_type: String,
        size_bytes: usize,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OptionCategory {
    Model,
    Effort,
    Mode,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OptionType {
    Select,
    Boolean,
    String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OptionChoice {
    pub value: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OptionDescriptor {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub category: OptionCategory,
    pub option_type: OptionType,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub choices: Vec<OptionChoice>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_value: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_value: Option<Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ElicitationFieldKind {
    Text,
    Select,
    MultiSelect,
    Boolean,
    Number,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ElicitationFieldOption {
    pub value: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ElicitationField {
    pub id: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub kind: ElicitationFieldKind,
    #[serde(default)]
    pub required: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_value: Option<Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<ElicitationFieldOption>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PendingElicitationInfo {
    pub request_id: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default)]
    pub fields: Vec<ElicitationField>,
    pub requested_at: String,
    pub expires_at: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ElicitationStatus {
    Submitted,
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ElicitationSubmission {
    pub status: ElicitationStatus,
    #[serde(default)]
    pub answers: BTreeMap<String, Value>,
}

impl PendingElicitationInfo {
    /// Validates a caller's elicitation response against this form schema.
    pub fn validate_submission(&self, sub: &ElicitationSubmission) -> Result<(), String> {
        if sub.status == ElicitationStatus::Cancelled {
            return Ok(());
        }

        let declared: HashMap<&str, &ElicitationField> = self
            .fields
            .iter()
            .map(|field| (field.id.as_str(), field))
            .collect();

        for key in sub.answers.keys() {
            if !declared.contains_key(key.as_str()) {
                return Err(format!("unknown elicitation field '{key}'"));
            }
        }

        for field in &self.fields {
            let value = match sub.answers.get(&field.id) {
                None | Some(Value::Null) => {
                    if field.required {
                        return Err(format!("missing required elicitation field '{}'", field.id));
                    }
                    continue;
                }
                Some(v) => v,
            };

            validate_field_value(field, value)?;
        }

        Ok(())
    }
}

fn validate_field_value(field: &ElicitationField, value: &Value) -> Result<(), String> {
    let id = &field.id;
    let has_option = |choice: &str| {
        field.options.is_empty() || field.options.iter().any(|opt| opt.value == choice)
    };
    match field.kind {
        ElicitationFieldKind::Text => {
            if !value.is_string() {
                return Err(format!("field '{id}' expects a string"));
            }
        }
        ElicitationFieldKind::Select => {
            let choice = value
                .as_str()
                .ok_or_else(|| format!("field '{id}' expects a string selection"))?;
            if !has_option(choice) {
                return Err(format!("field '{id}' has undeclared option '{choice}'"));
            }
        }
        ElicitationFieldKind::MultiSelect => {
            let items = value
                .as_array()
                .ok_or_else(|| format!("field '{id}' expects a string array"))?;
            for item in items {
                let choice = item
                    .as_str()
                    .ok_or_else(|| format!("field '{id}' expects string array entries"))?;
                if !has_option(choice) {
                    return Err(format!("field '{id}' has undeclared option '{choice}'"));
                }
            }
        }
        ElicitationFieldKind::Boolean => {
            if !value.is_boolean() {
                return Err(format!("field '{id}' expects a boolean"));
            }
        }
        ElicitationFieldKind::Number => {
            if !value.is_number() {
                return Err(format!("field '{id}' expects a number"));
            }
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SteerOutcome {
    Injected,
    Queued,
    Rejected,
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
        #[serde(alias = "agent")]
        plugin_id: String,
        cwd: String,
        #[serde(
            alias = "agent_session_id",
            default,
            skip_serializing_if = "Option::is_none"
        )]
        external_session_id: Option<String>,
        #[serde(alias = "adapter", default, skip_serializing_if = "Option::is_none")]
        plugin_version: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pid: Option<u32>,
    },
    #[serde(rename = "session.resumed")]
    SessionResumed {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        external_session_id: Option<String>,
        resumed_from_seq: u64,
    },
    #[serde(rename = "prompt.received")]
    PromptReceived {
        text: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        blocks: Vec<StoredContentBlock>,
    },
    #[serde(rename = "turn.started")]
    TurnStarted {
        prompt: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        blocks: Vec<StoredContentBlock>,
    },
    #[serde(rename = "steer.submitted")]
    SteerSubmitted {
        text: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        blocks: Vec<StoredContentBlock>,
    },
    #[serde(rename = "steer.applied")]
    SteerApplied {
        outcome: SteerOutcome,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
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
    #[serde(rename = "elicitation.pending")]
    ElicitationPending {
        request_id: String,
        title: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        description: Option<String>,
        #[serde(default)]
        fields: Vec<ElicitationField>,
        expires_at: String,
    },
    #[serde(rename = "elicitation.resolved")]
    ElicitationResolved {
        request_id: String,
        status: ElicitationStatus,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    #[serde(rename = "usage")]
    Usage(Usage),
    #[serde(rename = "config.changed")]
    ConfigChanged { option: String, value: String },
    #[serde(rename = "options.updated")]
    OptionsUpdated {
        #[serde(default)]
        options: Vec<OptionDescriptor>,
    },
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
            Self::SessionResumed { .. } => "session.resumed",
            Self::PromptReceived { .. } => "prompt.received",
            Self::TurnStarted { .. } => "turn.started",
            Self::SteerSubmitted { .. } => "steer.submitted",
            Self::SteerApplied { .. } => "steer.applied",
            Self::MessageDelta { .. } => "message.delta",
            Self::ThoughtDelta { .. } => "thought.delta",
            Self::Message { .. } => "message",
            Self::ToolStarted { .. } => "tool.started",
            Self::ToolUpdated { .. } => "tool.updated",
            Self::ToolFinished { .. } => "tool.finished",
            Self::Plan { .. } => "plan",
            Self::PermissionRequested { .. } => "permission.requested",
            Self::PermissionAnswered { .. } => "permission.answered",
            Self::ElicitationPending { .. } => "elicitation.pending",
            Self::ElicitationResolved { .. } => "elicitation.resolved",
            Self::Usage(_) => "usage",
            Self::ConfigChanged { .. } => "config.changed",
            Self::OptionsUpdated { .. } => "options.updated",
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_elicitation: Option<PendingElicitationInfo>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<OptionDescriptor>,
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
            pending_elicitation: None,
            options: Vec::new(),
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
                self.pending_elicitation = None;
            }
            EventBody::SessionResumed { .. } => {
                self.state = SessionState::Idle;
                self.last_error = None;
                self.clear_transient_turn_state();
                self.saw_delta_in_turn = false;
            }
            EventBody::PromptReceived { .. }
            | EventBody::SteerSubmitted { .. }
            | EventBody::SteerApplied { .. }
            | EventBody::ThoughtDelta { .. }
            | EventBody::ConfigChanged { .. }
            | EventBody::SessionNotice { .. } => {}
            EventBody::TurnStarted { .. } => {
                self.state = SessionState::Running;
                self.last_error = None;
                self.saw_delta_in_turn = false;
            }
            EventBody::MessageDelta { text } => {
                self.saw_delta_in_turn = true;
                self.append_assistant_text(text);
            }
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
            } => self.upsert_active_tool(id, Some(title), kind, input, locations),
            EventBody::ToolUpdated {
                id,
                title,
                kind,
                input,
                locations,
            } => self.upsert_active_tool(id, title.as_deref(), kind, input, locations),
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
                    self.state = if self.pending_elicitation.is_some() {
                        SessionState::WaitingInput
                    } else {
                        SessionState::Running
                    };
                }
            }
            EventBody::ElicitationPending {
                request_id,
                title,
                description,
                fields,
                expires_at,
            } => {
                self.pending_elicitation = Some(PendingElicitationInfo {
                    request_id: request_id.clone(),
                    title: title.clone(),
                    description: description.clone(),
                    fields: fields.clone(),
                    requested_at: ev.ts.clone(),
                    expires_at: expires_at.clone(),
                });
                self.state = SessionState::WaitingInput;
            }
            EventBody::ElicitationResolved { request_id, .. } => {
                if self
                    .pending_elicitation
                    .as_ref()
                    .is_some_and(|e| e.request_id == *request_id)
                {
                    self.pending_elicitation = None;
                }
                if self.pending_elicitation.is_none() && self.state == SessionState::WaitingInput {
                    self.state = if !self.pending_permissions.is_empty() {
                        SessionState::WaitingPermission
                    } else {
                        SessionState::Running
                    };
                }
            }
            EventBody::OptionsUpdated { options } => {
                self.options = options.clone();
            }
            EventBody::Usage(usage) => {
                self.usage.merge(usage);
            }
            EventBody::TurnFinished { usage, .. } => {
                if !usage.is_empty() {
                    self.usage.merge(usage);
                }
                self.clear_transient_turn_state();
                self.state = SessionState::Idle;
                self.saw_delta_in_turn = false;
            }
            EventBody::TurnFailed { error, .. } => {
                self.last_error = Some(error.clone());
                self.clear_transient_turn_state();
                self.state = SessionState::Idle;
                self.saw_delta_in_turn = false;
            }
            EventBody::SessionStopped { .. } => {
                self.clear_transient_turn_state();
                self.state = SessionState::Stopped;
            }
            EventBody::SessionError { error } => {
                self.last_error = Some(error.clone());
                self.clear_transient_turn_state();
                self.state = SessionState::Error;
            }
        }
    }

    fn upsert_active_tool(
        &mut self,
        id: &str,
        title: Option<&str>,
        kind: &Option<String>,
        input: &Option<Value>,
        locations: &[String],
    ) {
        if let Some(existing) = self.active_tools.iter_mut().find(|t| t.id == id) {
            if let Some(t) = title {
                existing.title = t.to_string();
            }
            existing.kind = kind.clone().or_else(|| existing.kind.take());
            existing.input = input.clone().or_else(|| existing.input.take());
            if !locations.is_empty() {
                existing.locations = locations.to_vec();
            }
            existing.status = Some("running".to_string());
        } else {
            self.active_tools.push(ActiveTool {
                id: id.to_string(),
                title: title.unwrap_or_default().to_string(),
                kind: kind.clone(),
                input: input.clone(),
                locations: locations.to_vec(),
                status: Some("running".to_string()),
            });
        }
    }

    fn clear_transient_turn_state(&mut self) {
        self.active_tools.clear();
        self.pending_permissions.clear();
        self.pending_elicitation = None;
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
#[path = "event_tests.rs"]
mod tests;
