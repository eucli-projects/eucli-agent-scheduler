//! ACP process driver implementing [`crate::driver::AgentDriver`].

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::v1::schema::{
    CancelNotification, ContentBlock, Implementation, InitializeRequest, InitializeResponse,
    NewSessionRequest, PermissionOption as AcpPermissionOption, PermissionOptionKind,
    PromptRequest, RequestPermissionOutcome, RequestPermissionRequest, RequestPermissionResponse,
    SelectedPermissionOutcome, SessionId, SessionNotification, SetSessionConfigOptionRequest,
    SetSessionModeRequest, TextContent, ToolKind,
};
use agent_client_protocol::v1::{ConnectionTo, Responder};
use agent_client_protocol::{
    AcpAgent, AcpAgentConfig, Agent, Client, JsonRpcMessage, JsonRpcRequest, JsonRpcResponse,
    LineDirection, UntypedMessage,
};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio::time::Instant;

use crate::acp_map::{self, ConfigOption, OUTPUT_LIMIT};
use crate::driver::{AgentDriver, DriverCommand, DriverError, DriverLaunchConfig, DriverSignal};
use crate::event::{
    EventBody, PendingPermissionInfo, PermissionOption, PermissionPolicy, StopReason, now_rfc3339,
};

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

type PromptFuture =
    Pin<Box<dyn Future<Output = std::result::Result<Value, agent_client_protocol::Error>> + Send>>;

const STDERR_TAIL_LINES: usize = 20;

/// Keeps the last 20 lines written by the child process to stderr.
#[derive(Clone, Default)]
struct StderrTail(Arc<Mutex<VecDeque<String>>>);

impl StderrTail {
    fn push(&self, line: &str) {
        if let Ok(mut lines) = self.0.lock() {
            if lines.len() == STDERR_TAIL_LINES {
                lines.pop_front();
            }
            lines.push_back(line.to_string());
        }
    }

    fn text(&self) -> String {
        self.0
            .lock()
            .map(|lines| lines.iter().cloned().collect::<Vec<_>>().join("\n"))
            .unwrap_or_default()
    }
}

/// Process-backed ACP [`AgentDriver`].
#[derive(Debug, Default, Clone, Copy)]
pub struct AcpDriver;

impl AgentDriver for AcpDriver {
    fn spawn(
        &self,
        cfg: DriverLaunchConfig,
        commands: mpsc::UnboundedReceiver<DriverCommand>,
        signals: mpsc::UnboundedSender<DriverSignal>,
    ) -> Pin<Box<dyn Future<Output = Result<(), DriverError>> + Send>> {
        Box::pin(run_driver(cfg, commands, signals))
    }
}

async fn run_driver(
    cfg: DriverLaunchConfig,
    commands: mpsc::UnboundedReceiver<DriverCommand>,
    signals: mpsc::UnboundedSender<DriverSignal>,
) -> Result<(), DriverError> {
    let program = cfg
        .agent_spec
        .program()
        .ok_or_else(|| DriverError::SpawnFailed("agent command is empty".to_string()))?
        .to_string();
    let resolved_program = cfg
        .agent_spec
        .probe()
        .resolved_path
        .unwrap_or_else(|| std::path::PathBuf::from(&program));

    let env = cfg
        .agent_spec
        .env
        .iter()
        .chain(&cfg.env)
        .map(|(k, v)| (k.clone(), v.clone()));

    let stderr = StderrTail::default();
    let tail = stderr.clone();
    let agent = AcpAgent::new(
        AcpAgentConfig::new(&resolved_program)
            .args(cfg.agent_spec.args().to_vec())
            .envs(env),
    )
    .with_debug(move |line, direction| {
        if matches!(direction, LineDirection::Stderr) {
            tail.push(line);
        }
    });

    let (notify_tx, notify_rx) = mpsc::unbounded_channel::<Value>();
    let (permission_tx, permission_rx) = mpsc::unbounded_channel::<(
        RequestPermissionRequest,
        Responder<RequestPermissionResponse>,
    )>();

    let closed_by_command = Arc::new(AtomicBool::new(false));
    let driver_error: Arc<Mutex<Option<DriverError>>> = Arc::default();
    let own_error = driver_error.clone();

    let driver = DriverInner {
        cfg,
        commands,
        signals: signals.clone(),
        notify_rx,
        permission_rx,
        closed_by_command: closed_by_command.clone(),
    };

    let result = Client
        .v1()
        .on_receive_notification(
            async move |notification: SessionNotification, _cx| {
                if let Ok(value) = serde_json::to_value(&notification) {
                    let _ = notify_tx.send(value);
                }
                Ok(())
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .on_receive_request(
            async move |request: RequestPermissionRequest, responder, _cx| {
                // Hand off immediately so the JSON-RPC dispatch loop stays unblocked.
                let _ = permission_tx.send((request, responder));
                Ok(())
            },
            agent_client_protocol::on_receive_request!(),
        )
        .connect_with(agent, async move |cx: ConnectionTo<Agent>| {
            driver.drive(cx).await.map_err(|error| {
                let text = error.to_string();
                if let Ok(mut slot) = own_error.lock() {
                    *slot = Some(error);
                }
                agent_client_protocol::Error::internal_error().data(text)
            })
        })
        .await;

    if closed_by_command.load(Ordering::SeqCst) {
        let _ = signals.send(DriverSignal::Exited {
            reason: "closed".to_string(),
            is_error: false,
        });
        return Ok(());
    }

    if let Some(err) = driver_error.lock().ok().and_then(|mut slot| slot.take()) {
        let _ = signals.send(DriverSignal::Exited {
            reason: err.to_string(),
            is_error: true,
        });
        return Err(err);
    }

    match result {
        Ok(()) => {
            let _ = signals.send(DriverSignal::Exited {
                reason: "agent exited".to_string(),
                is_error: false,
            });
            Ok(())
        }
        Err(error) => {
            let detail = describe_acp_error(&error);
            let tail_text = stderr.text();
            let reason = if tail_text.is_empty() || detail.contains(tail_text.trim()) {
                format!("{}: {detail}", resolved_program.display())
            } else {
                format!("{}: {detail}\n{tail_text}", resolved_program.display())
            };
            let _ = signals.send(DriverSignal::Exited {
                reason: reason.clone(),
                is_error: true,
            });
            Err(DriverError::Protocol(reason))
        }
    }
}

fn describe_acp_error(error: &agent_client_protocol::Error) -> String {
    match serde_json::to_value(error).ok().and_then(|value| {
        value
            .get("data")
            .and_then(Value::as_str)
            .map(str::to_string)
    }) {
        Some(data) => data,
        None => error.to_string(),
    }
}

fn json_of(value: &impl serde::Serialize) -> Value {
    serde_json::to_value(value).unwrap_or(Value::Null)
}

fn map_acp_err(error: agent_client_protocol::Error) -> DriverError {
    DriverError::Protocol(describe_acp_error(&error))
}

struct PendingPermission {
    responder: Responder<RequestPermissionResponse>,
    options: Vec<PermissionOption>,
    raw_options: Vec<AcpPermissionOption>,
    turn: Option<u64>,
    deadline: Option<Instant>,
}

struct ActiveTurn {
    id: u64,
    reply: String,
    last_chunk: String,
    ran_tools: bool,
    terminal: HashMap<String, (String, usize)>,
    future: PromptFuture,
}

struct DriverInner {
    cfg: DriverLaunchConfig,
    commands: mpsc::UnboundedReceiver<DriverCommand>,
    signals: mpsc::UnboundedSender<DriverSignal>,
    notify_rx: mpsc::UnboundedReceiver<Value>,
    permission_rx: mpsc::UnboundedReceiver<(
        RequestPermissionRequest,
        Responder<RequestPermissionResponse>,
    )>,
    closed_by_command: Arc<AtomicBool>,
}

impl DriverInner {
    fn emit_event(&self, turn: Option<u64>, body: EventBody, raw: Option<Value>) {
        let _ = self.signals.send(DriverSignal::Event { turn, body, raw });
    }

    fn emit_notice(&self, turn: Option<u64>, text: impl Into<String>) {
        self.emit_event(turn, EventBody::SessionNotice { text: text.into() }, None);
    }

    async fn drive(mut self, cx: ConnectionTo<Agent>) -> Result<(), DriverError> {
        let init: InitializeResponse = cx
            .send_request(InitializeRequest::new(ProtocolVersion::V1).client_info(
                Implementation::new("eucli-agent-scheduler", env!("CARGO_PKG_VERSION")),
            ))
            .block_task()
            .await
            .map_err(map_acp_err)?;

        let new_session = cx
            .send_request(NewSessionRequest::new(self.cfg.cwd.clone()))
            .block_task()
            .await
            .map_err(map_acp_err)?;

        let agent_session_id_str = new_session.session_id.to_string();
        let session_id = SessionId::new(agent_session_id_str.clone());
        let new_session_raw = json_of(&new_session);
        let mut options = acp_map::config_options(&new_session_raw);
        let adapter = init
            .agent_info
            .as_ref()
            .map(|info| format!("{} {}", info.name, info.version));

        self.emit_event(
            None,
            EventBody::SessionStarted {
                agent: self.cfg.agent_spec.id.clone(),
                cwd: self.cfg.cwd.display().to_string(),
                agent_session_id: Some(agent_session_id_str.clone()),
                adapter: adapter.clone(),
                pid: None,
            },
            Some(new_session_raw),
        );

        self.apply_config(&cx, &session_id, &mut options).await?;

        let _ = self.signals.send(DriverSignal::Ready {
            agent_session_id: Some(agent_session_id_str),
            pid: None,
            adapter,
        });

        let mut turn: Option<ActiveTurn> = None;
        let mut queued: VecDeque<(u64, String)> = VecDeque::new();
        let mut pending: BTreeMap<String, PendingPermission> = BTreeMap::new();
        let mut next_request: u64 = 0;
        let mut notify_closed = false;
        let mut perm_closed = false;

        loop {
            if turn.is_none() {
                if notify_closed {
                    self.cancel_all_pending(&mut pending, "closed");
                    return Ok(());
                }
                if let Some((id, text)) = queued.pop_front() {
                    turn = Some(self.begin_turn(&cx, &session_id, id, text));
                }
            }

            let next_deadline = pending.values().filter_map(|p| p.deadline).min();

            tokio::select! {
                biased;
                maybe_notif = self.notify_rx.recv(), if !notify_closed => {
                    match maybe_notif {
                        Some(notification) => {
                            self.on_notification(&notification, turn.as_mut(), &mut options);
                        }
                        None => {
                            notify_closed = true;
                        }
                    }
                }
                command = self.commands.recv() => {
                    match command {
                        None => {
                            self.cancel_all_pending(&mut pending, "close");
                            return Ok(());
                        }
                        Some(DriverCommand::Close) => {
                            self.cancel_all_pending(&mut pending, "close");
                            self.closed_by_command.store(true, Ordering::SeqCst);
                            return Ok(());
                        }
                        Some(DriverCommand::Prompt { turn: id, text }) => {
                            queued.push_back((id, text));
                        }
                        Some(DriverCommand::Cancel) => {
                            if turn.is_some() {
                                let _ = cx.send_notification(CancelNotification::new(session_id.clone()));
                                self.cancel_all_pending(&mut pending, "cancel");
                            }
                        }
                        Some(DriverCommand::AnswerPermission { request_id, decision, reply }) => {
                            let res = self.answer_permission(&mut pending, request_id, decision);
                            let _ = reply.send(res);
                        }
                    }
                }
                maybe_perm = self.permission_rx.recv(), if !perm_closed => {
                    match maybe_perm {
                        Some((request, responder)) => {
                            next_request += 1;
                            let id = format!("p{next_request}");
                            let turn_id = turn.as_ref().map(|t| t.id);
                            if let Some(open) = self.handle_permission(id.clone(), turn_id, request, responder) {
                                pending.insert(id, open);
                            }
                        }
                        None => {
                            perm_closed = true;
                        }
                    }
                }
                done = async {
                    (&mut turn.as_mut()
                        .expect("guarded by turn.is_some()")
                        .future)
                        .await
                }, if turn.is_some() => {
                    let mut finished = turn.take().expect("guarded by turn.is_some()");
                    while let Ok(notification) = self.notify_rx.try_recv() {
                        self.on_notification(&notification, Some(&mut finished), &mut options);
                    }
                    self.cancel_turn_pending(&mut pending, finished.id, "turn_ended");
                    self.end_turn(finished, done);
                }
                _ = async {
                    if let Some(deadline) = next_deadline {
                        tokio::time::sleep_until(deadline).await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                }, if next_deadline.is_some() => {
                    self.expire_pending(&mut pending);
                }
            }
        }
    }

    async fn apply_config(
        &self,
        cx: &ConnectionTo<Agent>,
        session: &SessionId,
        options: &mut Vec<ConfigOption>,
    ) -> Result<(), DriverError> {
        let spec = &self.cfg.agent_spec;

        if let Some(model) = &self.cfg.model {
            match acp_map::find_option(options, spec.options.model.as_deref(), "model")
                .map(|o| o.id.clone())
            {
                Some(id) => {
                    self.set_option(cx, session, options, &id, model).await?;
                    self.emit_event(
                        None,
                        EventBody::ConfigChanged {
                            option: id,
                            value: model.clone(),
                        },
                        None,
                    );
                }
                None => {
                    self.emit_notice(
                        None,
                        format!(
                            "{} offers no model option; model {model} is not applied",
                            spec.id
                        ),
                    );
                }
            }
        }

        if let Some(effort) = &self.cfg.effort {
            let option_id =
                acp_map::find_option(options, spec.options.effort.as_deref(), "thought_level")
                    .map(|o| o.id.clone());
            match (option_id, spec.effort_value(effort)) {
                (Some(id), Some(value)) => {
                    let value = value.to_string();
                    match self.set_option(cx, session, options, &id, &value).await {
                        Ok(()) => self.emit_event(
                            None,
                            EventBody::ConfigChanged { option: id, value },
                            None,
                        ),
                        Err(err) => {
                            self.emit_notice(None, format!("effort {effort} not applied: {err}"));
                        }
                    }
                }
                _ => {
                    self.emit_notice(
                        None,
                        format!(
                            "{} offers no effort setting; effort {effort} is not applied",
                            spec.id
                        ),
                    );
                }
            }
        }

        if let Some(mode) = &self.cfg.mode {
            let option_id = acp_map::find_option(options, spec.options.mode.as_deref(), "mode")
                .map(|o| o.id.clone());
            let mapped = spec.mode_value(mode).map(str::to_string);
            match (option_id, mapped) {
                (Some(id), Some(value)) => {
                    match self.set_option(cx, session, options, &id, &value).await {
                        Ok(()) => self.emit_event(
                            None,
                            EventBody::ConfigChanged { option: id, value },
                            None,
                        ),
                        Err(err) => {
                            self.emit_notice(
                                None,
                                format!("mode {mode} ({value}) not applied: {err}"),
                            );
                        }
                    }
                }
                (Some(_), None) => {
                    self.emit_notice(
                        None,
                        format!(
                            "{} has no mapping for mode {mode}; mode is not applied",
                            spec.id
                        ),
                    );
                }
                (None, _) => {
                    self.emit_notice(
                        None,
                        format!(
                            "{} offers no mode option; mode {mode} is not applied",
                            spec.id
                        ),
                    );
                }
            }
        }

        Ok(())
    }

    async fn set_option(
        &self,
        cx: &ConnectionTo<Agent>,
        session: &SessionId,
        options: &mut Vec<ConfigOption>,
        id: &str,
        value: &str,
    ) -> Result<(), DriverError> {
        let names = || {
            options
                .iter()
                .map(|o| o.id.clone())
                .collect::<Vec<_>>()
                .join(", ")
        };
        let option = options.iter().find(|o| o.id == id).ok_or_else(|| {
            DriverError::InvalidState(format!(
                "{} has no option {id}; options: {}",
                self.cfg.agent_spec.id,
                names()
            ))
        })?;
        if !option.allows(value) {
            let allowed = if option.is_boolean() {
                "true, false".to_string()
            } else {
                option.values.join(", ")
            };
            return Err(DriverError::InvalidState(format!(
                "{value} is not a valid value for {} option {id}; allowed: {allowed}",
                self.cfg.agent_spec.id
            )));
        }

        if option.legacy_mode {
            cx.send_request(SetSessionModeRequest::new(
                session.clone(),
                value.to_string(),
            ))
            .block_task()
            .await
            .map_err(map_acp_err)?;
            if let Some(mode) = options.iter_mut().find(|o| o.id == id) {
                mode.current = value.to_string();
            }
            return Ok(());
        }

        let request = if option.is_boolean() {
            SetSessionConfigOptionRequest::new(session.clone(), id.to_string(), value == "true")
        } else {
            SetSessionConfigOptionRequest::new(session.clone(), id.to_string(), value)
        };
        let response = cx
            .send_request(request)
            .block_task()
            .await
            .map_err(map_acp_err)?;

        let legacy: Vec<ConfigOption> = options.iter().filter(|o| o.legacy_mode).cloned().collect();
        let resp_json = json_of(&response);
        *options = acp_map::config_options(&json!({
            "configOptions": resp_json.get("configOptions").cloned().unwrap_or(Value::Null)
        }));
        if !options.iter().any(|o| o.id == "mode") {
            options.extend(legacy);
        }
        Ok(())
    }

    fn on_notification(
        &self,
        notification: &Value,
        mut turn: Option<&mut ActiveTurn>,
        options: &mut Vec<ConfigOption>,
    ) {
        let turn_id = turn.as_ref().map(|t| t.id);
        let update = notification.get("update").cloned().unwrap_or(Value::Null);

        if let (Some(current), Some(chunk)) =
            (turn.as_deref_mut(), acp_map::terminal_output(&update))
        {
            let id = update
                .get("toolCallId")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let (text, dropped) = current.terminal.entry(id).or_default();
            let mut room = OUTPUT_LIMIT.saturating_sub(text.len()).min(chunk.len());
            while !chunk.is_char_boundary(room) {
                room -= 1;
            }
            text.push_str(&chunk[..room]);
            *dropped += chunk.len() - room;
        }

        for mut body in acp_map::map_update(&update) {
            if let Some(current) = turn.as_deref_mut() {
                match &mut body {
                    EventBody::MessageDelta { text } => {
                        current.reply.push_str(text);
                        current.last_chunk.clone_from(text);
                    }
                    EventBody::ToolStarted { .. } => current.ran_tools = true,
                    EventBody::ToolFinished { id, output, .. } => {
                        if let Some((text, dropped)) = current.terminal.remove(id.as_str())
                            && output.is_none()
                            && !text.trim().is_empty()
                        {
                            *output = Some(acp_map::cap_output(&text, dropped));
                        }
                    }
                    _ => {}
                }
            }
            self.emit_event(turn_id, body, Some(notification.clone()));
        }

        if update.get("sessionUpdate").and_then(Value::as_str) == Some("config_option_update") {
            let legacy: Vec<ConfigOption> =
                options.iter().filter(|o| o.legacy_mode).cloned().collect();
            *options = acp_map::config_options(&update);
            if !options.iter().any(|o| o.id == "mode") {
                options.extend(legacy);
            }
        }
    }

    fn begin_turn(
        &self,
        cx: &ConnectionTo<Agent>,
        session: &SessionId,
        id: u64,
        text: String,
    ) -> ActiveTurn {
        self.emit_event(
            Some(id),
            EventBody::TurnStarted {
                prompt: text.clone(),
            },
            None,
        );
        let cx = cx.clone();
        let request = RawPromptRequest(PromptRequest::new(
            session.clone(),
            vec![ContentBlock::Text(TextContent::new(text))],
        ));
        let future: PromptFuture = Box::pin(async move {
            cx.send_request(request)
                .block_task()
                .await
                .map(|resp| resp.0)
        });
        ActiveTurn {
            id,
            reply: String::new(),
            last_chunk: String::new(),
            ran_tools: false,
            terminal: HashMap::new(),
            future,
        }
    }

    fn end_turn(
        &self,
        turn: ActiveTurn,
        done: std::result::Result<Value, agent_client_protocol::Error>,
    ) {
        let id = Some(turn.id);
        if !turn.reply.is_empty() {
            self.emit_event(
                id,
                EventBody::Message {
                    text: turn.reply.clone(),
                },
                None,
            );
        }

        match done {
            Err(error) => {
                let raw = serde_json::to_value(&error).ok();
                let (message, retryable) = match &raw {
                    Some(raw) => acp_map::failure_from_acp_error(raw),
                    None => (describe_acp_error(&error), false),
                };
                self.emit_event(
                    id,
                    EventBody::TurnFailed {
                        error: message,
                        retryable,
                    },
                    raw,
                );
            }
            Ok(raw) => {
                let stop_reason = acp_map::map_stop_reason(&raw);
                match acp_map::failure_in_reply(&turn.reply, &turn.last_chunk, turn.ran_tools) {
                    Some(error) if stop_reason != StopReason::Cancelled => {
                        self.emit_event(
                            id,
                            EventBody::TurnFailed {
                                error,
                                retryable: false,
                            },
                            Some(raw),
                        );
                    }
                    _ => {
                        self.emit_event(
                            id,
                            EventBody::TurnFinished {
                                stop_reason,
                                usage: acp_map::prompt_usage(&raw),
                            },
                            Some(raw),
                        );
                    }
                }
            }
        }

        let _ = self
            .signals
            .send(DriverSignal::TurnCompleted { turn: turn.id });
    }

    fn handle_permission(
        &self,
        request_id: String,
        turn: Option<u64>,
        request: RequestPermissionRequest,
        responder: Responder<RequestPermissionResponse>,
    ) -> Option<PendingPermission> {
        let options: Vec<PermissionOption> = request
            .options
            .iter()
            .map(|o| PermissionOption {
                id: o.option_id.to_string(),
                name: o.name.clone(),
                kind: serde_json::to_value(o.kind)
                    .ok()
                    .and_then(|v| v.as_str().map(str::to_string))
                    .unwrap_or_default(),
            })
            .collect();
        let title = request
            .tool_call
            .fields
            .title
            .clone()
            .unwrap_or_else(|| "tool call".to_string());
        let tool_call_id = Some(request.tool_call.tool_call_id.to_string());
        let kind = request
            .tool_call
            .fields
            .kind
            .as_ref()
            .and_then(|k| serde_json::to_value(k).ok())
            .and_then(|v| v.as_str().map(str::to_string));
        let raw_input = request.tool_call.fields.raw_input.clone();
        let raw = serde_json::to_value(&request).ok();

        self.emit_event(
            turn,
            EventBody::PermissionRequested {
                request_id: request_id.clone(),
                title: title.clone(),
                tool_call_id: tool_call_id.clone(),
                kind: kind.clone(),
                raw_input: raw_input.clone(),
                options: options.clone(),
            },
            raw,
        );

        let is_read = matches!(
            request.tool_call.fields.kind,
            Some(ToolKind::Read | ToolKind::Search | ToolKind::Think | ToolKind::Fetch)
        );
        let policy = self.cfg.permission_policy;
        let (allow, by) = match policy {
            PermissionPolicy::Manual => {
                let deadline = (self.cfg.permission_timeout_secs > 0).then(|| {
                    Instant::now() + Duration::from_secs(self.cfg.permission_timeout_secs)
                });
                let _ = self
                    .signals
                    .send(DriverSignal::PermissionPending(PendingPermissionInfo {
                        request_id,
                        title,
                        tool_call_id,
                        kind,
                        raw_input,
                        options: options.clone(),
                        created_at: Some(now_rfc3339()),
                    }));
                return Some(PendingPermission {
                    responder,
                    options,
                    raw_options: request.options,
                    turn,
                    deadline,
                });
            }
            PermissionPolicy::AutoApprove => (true, "policy:auto_approve".to_string()),
            PermissionPolicy::AutoApproveReads => {
                (is_read, "policy:auto_approve_reads".to_string())
            }
            PermissionPolicy::AutoDeny => (false, "policy:auto_deny".to_string()),
        };

        let chosen = pick_permission_option(&self.cfg.agent_spec.reject, &request.options, allow);
        let outcome = match &chosen {
            Some(option_id) => RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(
                option_id.clone(),
            )),
            None => RequestPermissionOutcome::Cancelled,
        };
        let _ = responder.respond(RequestPermissionResponse::new(outcome));
        self.emit_event(
            turn,
            EventBody::PermissionAnswered {
                request_id,
                option_id: chosen,
                allow,
                by,
            },
            None,
        );
        None
    }

    fn answer_permission(
        &self,
        pending: &mut BTreeMap<String, PendingPermission>,
        request_id: String,
        decision: crate::driver::PermissionDecision,
    ) -> Result<(), DriverError> {
        let Some(open) = pending.remove(&request_id) else {
            return Err(DriverError::PermissionNotFound(request_id));
        };

        let chosen = if let Some(option_id) = decision.option_id {
            if !open.options.iter().any(|o| o.id == option_id) {
                let valid = open
                    .options
                    .iter()
                    .map(|o| o.id.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                pending.insert(request_id.clone(), open);
                return Err(DriverError::InvalidState(format!(
                    "option '{option_id}' is not valid for permission '{request_id}'; options: {valid}"
                )));
            }
            Some(option_id)
        } else {
            pick_permission_option(
                &self.cfg.agent_spec.reject,
                &open.raw_options,
                decision.allow,
            )
        };

        let outcome = match &chosen {
            Some(option_id) => RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(
                option_id.clone(),
            )),
            None => RequestPermissionOutcome::Cancelled,
        };

        open.responder
            .respond(RequestPermissionResponse::new(outcome))
            .map_err(map_acp_err)?;

        self.emit_event(
            open.turn,
            EventBody::PermissionAnswered {
                request_id: request_id.clone(),
                option_id: chosen,
                allow: decision.allow,
                by: "caller".to_string(),
            },
            None,
        );
        let _ = self
            .signals
            .send(DriverSignal::PermissionResolved { request_id });
        Ok(())
    }

    fn expire_pending(&self, pending: &mut BTreeMap<String, PendingPermission>) {
        let now = Instant::now();
        let expired_ids: Vec<String> = pending
            .iter()
            .filter(|(_, open)| open.deadline.is_some_and(|d| d <= now))
            .map(|(id, _)| id.clone())
            .collect();

        for request_id in expired_ids {
            if let Some(open) = pending.remove(&request_id) {
                let chosen =
                    pick_permission_option(&self.cfg.agent_spec.reject, &open.raw_options, false);
                let outcome = match &chosen {
                    Some(option_id) => RequestPermissionOutcome::Selected(
                        SelectedPermissionOutcome::new(option_id.clone()),
                    ),
                    None => RequestPermissionOutcome::Cancelled,
                };
                let _ = open
                    .responder
                    .respond(RequestPermissionResponse::new(outcome));
                self.emit_event(
                    open.turn,
                    EventBody::PermissionAnswered {
                        request_id: request_id.clone(),
                        option_id: chosen,
                        allow: false,
                        by: "timeout".to_string(),
                    },
                    None,
                );
                let _ = self
                    .signals
                    .send(DriverSignal::PermissionResolved { request_id });
            }
        }
    }

    fn cancel_all_pending(&self, pending: &mut BTreeMap<String, PendingPermission>, by: &str) {
        for (request_id, open) in std::mem::take(pending) {
            let _ = open.responder.respond(RequestPermissionResponse::new(
                RequestPermissionOutcome::Cancelled,
            ));
            self.emit_event(
                open.turn,
                EventBody::PermissionAnswered {
                    request_id: request_id.clone(),
                    option_id: None,
                    allow: false,
                    by: by.to_string(),
                },
                None,
            );
            let _ = self
                .signals
                .send(DriverSignal::PermissionResolved { request_id });
        }
    }

    fn cancel_turn_pending(
        &self,
        pending: &mut BTreeMap<String, PendingPermission>,
        turn_id: u64,
        by: &str,
    ) {
        let matching: Vec<String> = pending
            .iter()
            .filter(|(_, open)| open.turn == Some(turn_id))
            .map(|(id, _)| id.clone())
            .collect();
        for request_id in matching {
            if let Some(open) = pending.remove(&request_id) {
                let _ = open.responder.respond(RequestPermissionResponse::new(
                    RequestPermissionOutcome::Cancelled,
                ));
                self.emit_event(
                    open.turn,
                    EventBody::PermissionAnswered {
                        request_id: request_id.clone(),
                        option_id: None,
                        allow: false,
                        by: by.to_string(),
                    },
                    None,
                );
                let _ = self
                    .signals
                    .send(DriverSignal::PermissionResolved { request_id });
            }
        }
    }
}

fn pick_permission_option(
    preferred_reject: &[String],
    options: &[AcpPermissionOption],
    allow: bool,
) -> Option<String> {
    let kinds: &[PermissionOptionKind] = if allow {
        &[
            PermissionOptionKind::AllowOnce,
            PermissionOptionKind::AllowAlways,
        ]
    } else {
        &[
            PermissionOptionKind::RejectOnce,
            PermissionOptionKind::RejectAlways,
        ]
    };
    let preferred = if allow {
        None
    } else {
        preferred_reject.iter().find_map(|id| {
            options
                .iter()
                .find(|o| kinds.contains(&o.kind) && o.option_id.0.as_ref() == id)
        })
    };
    preferred
        .or_else(|| {
            kinds
                .iter()
                .find_map(|kind| options.iter().find(|o| o.kind == *kind))
        })
        .map(|o| o.option_id.to_string())
}
