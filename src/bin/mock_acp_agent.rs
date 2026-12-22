//! Deterministic offline ACP v1 mock agent binary for integration & E2E tests.
//!
//! Communicates over stdio using newline-delimited JSON-RPC 2.0 via `agent_client_protocol::Agent::v1()`.
//! All diagnostic logs go strictly to stderr so stdout remains clean JSON-RPC.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agent_client_protocol::v1::schema::{
    AgentCapabilities, CancelNotification, CloseSessionRequest, CloseSessionResponse, ContentBlock,
    ContentChunk, Implementation, InitializeRequest, InitializeResponse, NewSessionRequest,
    NewSessionResponse, PermissionOption, PermissionOptionKind, Plan, PlanEntry, PlanEntryPriority,
    PlanEntryStatus, PromptRequest, RequestPermissionOutcome, RequestPermissionRequest,
    SessionConfigOption, SessionConfigOptionCategory, SessionConfigSelectOption, SessionId,
    SessionNotification, SessionUpdate, SetSessionConfigOptionRequest,
    SetSessionConfigOptionResponse, SetSessionModeRequest, SetSessionModeResponse, TextContent,
    ToolCall, ToolCallContent, ToolCallLocation, ToolCallStatus, ToolCallUpdate,
    ToolCallUpdateFields, ToolKind,
};
use agent_client_protocol::v1::{ConnectionTo, Responder};
use agent_client_protocol::{
    Agent, Client, JsonRpcMessage, JsonRpcRequest, JsonRpcResponse, Stdio, UntypedMessage,
};
use serde_json::{Value, json};
use tokio::sync::Notify;

#[derive(Debug, Clone)]
struct RawPromptRequest(PromptRequest);

#[derive(Debug, Clone)]
struct RawPromptResponse(Value);

impl JsonRpcMessage for RawPromptRequest {
    fn matches_method(method: &str) -> bool {
        method == "session/prompt"
    }

    fn method(&self) -> &str {
        "session/prompt"
    }

    fn to_untyped_message(&self) -> Result<UntypedMessage, agent_client_protocol::Error> {
        UntypedMessage::new("session/prompt", &self.0)
    }

    fn parse_message(method: &str, params: &Value) -> Result<Self, agent_client_protocol::Error> {
        PromptRequest::parse_message(method, params).map(Self)
    }
}

impl JsonRpcRequest for RawPromptRequest {
    type Response = RawPromptResponse;
}

impl JsonRpcResponse for RawPromptResponse {
    fn into_json(self, _method: &str) -> Result<Value, agent_client_protocol::Error> {
        Ok(self.0)
    }

    fn from_json(_method: &str, value: Value) -> Result<Self, agent_client_protocol::Error> {
        Ok(Self(value))
    }
}

#[derive(Clone, Default)]
struct MockState {
    cancels: Arc<Mutex<HashMap<String, Arc<Notify>>>>,
    options: Arc<Mutex<Vec<SessionConfigOption>>>,
}

impl MockState {
    fn default_options() -> Vec<SessionConfigOption> {
        vec![
            SessionConfigOption::select(
                "model",
                "Model",
                "mock-model-1",
                vec![
                    SessionConfigSelectOption::new("mock-model-1", "Mock Model 1"),
                    SessionConfigSelectOption::new("mock-model-2", "Mock Model 2"),
                ],
            )
            .category(SessionConfigOptionCategory::Model),
            SessionConfigOption::select(
                "reasoning_effort",
                "Reasoning Effort",
                "medium",
                vec![
                    SessionConfigSelectOption::new("low", "Low"),
                    SessionConfigSelectOption::new("medium", "Medium"),
                    SessionConfigSelectOption::new("high", "High"),
                ],
            )
            .category(SessionConfigOptionCategory::ThoughtLevel),
            SessionConfigOption::select(
                "mode",
                "Mode",
                "workspace-write",
                vec![
                    SessionConfigSelectOption::new("read-only", "Read Only"),
                    SessionConfigSelectOption::new("workspace-write", "Workspace Write"),
                    SessionConfigSelectOption::new("agent-full-access", "Full Access"),
                ],
            )
            .category(SessionConfigOptionCategory::Mode),
        ]
    }

    fn reset_cancel(&self, session_id: &str) -> Arc<Notify> {
        let notify = Arc::new(Notify::new());
        if let Ok(mut map) = self.cancels.lock() {
            map.insert(session_id.to_string(), notify.clone());
        }
        notify
    }

    fn trigger_cancel(&self, session_id: &str) {
        if let Ok(map) = self.cancels.lock()
            && let Some(notify) = map.get(session_id)
        {
            notify.notify_waiters();
        }
    }
}

fn prompt_text(request: &PromptRequest) -> String {
    request
        .prompt
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text(text) => Some(text.text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn text_chunk(text: impl Into<String>) -> SessionUpdate {
    SessionUpdate::AgentMessageChunk(ContentChunk::new(ContentBlock::Text(TextContent::new(
        text.into(),
    ))))
}

fn thought_chunk(text: impl Into<String>) -> SessionUpdate {
    SessionUpdate::AgentThoughtChunk(ContentChunk::new(ContentBlock::Text(TextContent::new(
        text.into(),
    ))))
}

fn send_update(cx: &ConnectionTo<Client>, session_id: &SessionId, update: SessionUpdate) {
    if let Err(err) = cx.send_notification(SessionNotification::new(session_id.clone(), update)) {
        eprintln!("mock_acp_agent: failed to send session/update: {err}");
    }
}

async fn run_prompt(
    request: PromptRequest,
    responder: Responder<RawPromptResponse>,
    cx: ConnectionTo<Client>,
    cancel_notify: Arc<Notify>,
) {
    let session_id = request.session_id.clone();
    let text = prompt_text(&request);
    eprintln!(
        "mock_acp_agent: prompt received session={} len={}",
        session_id.0,
        text.len()
    );

    if text.contains("[crash]") {
        eprintln!("mock_acp_agent: simulated fatal crash triggered");
        std::process::exit(42);
    }

    if text.contains("[plan]") || text.contains("[tools]") {
        let plan = Plan::new(vec![
            PlanEntry::new(
                "Inspect repository",
                PlanEntryPriority::High,
                PlanEntryStatus::Completed,
            ),
            PlanEntry::new(
                "Summarize findings",
                PlanEntryPriority::Medium,
                PlanEntryStatus::InProgress,
            ),
        ]);
        send_update(&cx, &session_id, SessionUpdate::Plan(plan));
        send_update(
            &cx,
            &session_id,
            thought_chunk("Analyzing workspace files..."),
        );

        let tool_started = ToolCall::new("tool-1", "Read Cargo.toml")
            .kind(ToolKind::Read)
            .status(ToolCallStatus::Pending)
            .locations(vec![ToolCallLocation::new("Cargo.toml")])
            .raw_input(json!({ "path": "Cargo.toml" }));
        send_update(&cx, &session_id, SessionUpdate::ToolCall(tool_started));

        let tool_finished = ToolCallUpdate::new(
            "tool-1",
            ToolCallUpdateFields::new()
                .status(ToolCallStatus::Completed)
                .content(vec![ToolCallContent::from(ContentBlock::Text(
                    TextContent::new("package = eucli-agent-scheduler"),
                ))]),
        );
        send_update(
            &cx,
            &session_id,
            SessionUpdate::ToolCallUpdate(tool_finished),
        );

        send_update(&cx, &session_id, text_chunk("Inspected "));
        send_update(&cx, &session_id, text_chunk("Cargo.toml successfully."));

        if let Ok(usage_update) = serde_json::from_value::<SessionUpdate>(json!({
            "sessionUpdate": "usage_update",
            "used": 120,
            "size": 4096,
            "cost": { "amount": 0.01, "currency": "USD" }
        })) {
            send_update(&cx, &session_id, usage_update);
        }

        let _ = responder.respond(RawPromptResponse(json!({
            "stopReason": "end_turn",
            "usage": {
                "inputTokens": 15,
                "outputTokens": 25,
                "cachedReadTokens": 5,
                "totalTokens": 40
            }
        })));
        return;
    }

    if text.contains("[permission]") {
        let tool_started = ToolCall::new("perm-tool-1", "Write config.toml")
            .kind(ToolKind::Edit)
            .status(ToolCallStatus::Pending)
            .raw_input(json!({ "path": "config.toml" }));
        send_update(&cx, &session_id, SessionUpdate::ToolCall(tool_started));

        let perm_req = RequestPermissionRequest::new(
            session_id.clone(),
            ToolCallUpdate::new(
                "perm-tool-1",
                ToolCallUpdateFields::new()
                    .title("Write config.toml")
                    .kind(ToolKind::Edit)
                    .raw_input(json!({ "path": "config.toml" })),
            ),
            vec![
                PermissionOption::new("allow_once", "Allow once", PermissionOptionKind::AllowOnce),
                PermissionOption::new(
                    "reject_once",
                    "Reject once",
                    PermissionOptionKind::RejectOnce,
                ),
            ],
        );

        let allowed = match cx.send_request(perm_req).block_task().await {
            Ok(resp) => matches!(
                resp.outcome,
                RequestPermissionOutcome::Selected(sel)
                    if sel.option_id.0.as_ref().starts_with("allow")
            ),
            Err(err) => {
                eprintln!("mock_acp_agent: permission request failed: {err}");
                false
            }
        };

        if allowed {
            let done = ToolCallUpdate::new(
                "perm-tool-1",
                ToolCallUpdateFields::new()
                    .status(ToolCallStatus::Completed)
                    .raw_output(json!("written")),
            );
            send_update(&cx, &session_id, SessionUpdate::ToolCallUpdate(done));
            send_update(&cx, &session_id, text_chunk("Permission granted."));
        } else {
            let done = ToolCallUpdate::new(
                "perm-tool-1",
                ToolCallUpdateFields::new()
                    .status(ToolCallStatus::Failed)
                    .raw_output(json!("denied")),
            );
            send_update(&cx, &session_id, SessionUpdate::ToolCallUpdate(done));
            send_update(&cx, &session_id, text_chunk("Permission denied."));
        }

        let _ = responder.respond(RawPromptResponse(json!({ "stopReason": "end_turn" })));
        return;
    }

    if text.contains("[slow]") {
        for idx in 0..50 {
            tokio::select! {
                _ = cancel_notify.notified() => {
                    eprintln!("mock_acp_agent: slow prompt cancelled at step {idx}");
                    let _ = responder.respond(RawPromptResponse(json!({ "stopReason": "cancelled" })));
                    return;
                }
                _ = tokio::time::sleep(Duration::from_millis(100)) => {
                    send_update(&cx, &session_id, text_chunk(format!("chunk-{idx} ")));
                }
            }
        }
        let _ = responder.respond(RawPromptResponse(json!({ "stopReason": "end_turn" })));
        return;
    }

    send_update(&cx, &session_id, text_chunk("Echo: "));
    send_update(&cx, &session_id, text_chunk(&text));
    send_update(&cx, &session_id, text_chunk(" [done]"));

    let _ = responder.respond(RawPromptResponse(json!({
        "stopReason": "end_turn",
        "usage": {
            "inputTokens": 10,
            "outputTokens": 20,
            "totalTokens": 30
        }
    })));
}

#[tokio::main]
async fn main() -> agent_client_protocol::Result<()> {
    let state = MockState {
        cancels: Arc::new(Mutex::new(HashMap::new())),
        options: Arc::new(Mutex::new(MockState::default_options())),
    };

    let init_state = state.clone();
    let new_state = state.clone();
    let set_opt_state = state.clone();
    let prompt_state = state.clone();
    let cancel_state = state.clone();

    Agent
        .v1()
        .name("mock-acp-agent")
        .on_receive_request(
            async move |initialize: InitializeRequest, responder, _cx| {
                let _ = &init_state;
                responder.respond(
                    InitializeResponse::new(initialize.protocol_version)
                        .agent_info(Implementation::new("mock-acp-agent", "0.1.0"))
                        .agent_capabilities(AgentCapabilities::new()),
                )
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |_req: NewSessionRequest, responder, _cx| {
                let options = new_state
                    .options
                    .lock()
                    .map(|o| o.clone())
                    .unwrap_or_default();
                responder.respond(NewSessionResponse::new("mock-session-1").config_options(options))
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |req: SetSessionConfigOptionRequest, responder, _cx| {
                let updated = set_opt_state
                    .options
                    .lock()
                    .map(|o| o.clone())
                    .unwrap_or_default();
                let _ = req;
                responder.respond(SetSessionConfigOptionResponse::new(updated))
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |_req: SetSessionModeRequest, responder, _cx| {
                responder.respond(SetSessionModeResponse::new())
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |_req: CloseSessionRequest, responder, _cx| {
                responder.respond(CloseSessionResponse::new())
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: RawPromptRequest, responder, cx| {
                let request = request.0;
                let cancel_notify = prompt_state.reset_cancel(&request.session_id.0);
                // Spawn so the dispatch loop stays unblocked for CancelNotification and
                // RequestPermissionResponse.
                tokio::spawn(run_prompt(request, responder, cx, cancel_notify));
                Ok(())
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_notification(
            async move |cancel: CancelNotification, _cx| {
                eprintln!(
                    "mock_acp_agent: cancel notification session={}",
                    cancel.session_id.0
                );
                cancel_state.trigger_cancel(&cancel.session_id.0);
                Ok(())
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .connect_to(Stdio::new())
        .await
}
