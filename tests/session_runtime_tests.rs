use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::StreamExt;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::{Notify, mpsc};

use eucli_agent_scheduler::driver::{
    AgentDriver, DriverCommand, DriverContentBlock, DriverError, DriverLaunchConfig, DriverSignal,
    PermissionDecision,
};
use eucli_agent_scheduler::event::{
    ElicitationStatus, ElicitationSubmission, Event, EventBody, OptionDescriptor,
    PendingElicitationInfo, PendingPermissionInfo, PermissionPolicy, SessionState, SteerOutcome,
    StopReason, StoredContentBlock, Usage,
};
use eucli_agent_scheduler::session::{
    PromptEnqueueResult, SessionDetail, SessionError, SessionHandle, SteerResult,
    load_detail_from_store, replay_events_subscription, summarize_blocks_text,
};
use eucli_agent_scheduler::store::{NewSessionRecord, SessionRecord, Store};

type SigTx = mpsc::UnboundedSender<DriverSignal>;

#[derive(Debug, Clone)]
enum SteerBehavior {
    Inject,
    Reject(String),
    Unsupported(String),
}

#[derive(Debug, Clone)]
enum PromptWait {
    Permission(String),
    Elicitation(String),
}

#[derive(Debug, Clone)]
enum MockMode {
    Normal {
        chunks_per_turn: usize,
        chunk_delay_ms: u64,
        steer_behavior: SteerBehavior,
    },
    Interactive(Vec<PromptWait>),
    FailOnSpawn(String),
}

#[derive(Debug, Default)]
struct MockDriverState {
    executed_prompts: HashMap<String, Vec<(u64, Vec<DriverContentBlock>)>>,
    received_steers: Vec<(String, u64, Vec<DriverContentBlock>)>,
    answered_permissions: Vec<(String, String, PermissionDecision)>,
    answered_elicitations: Vec<(String, String, ElicitationSubmission)>,
    cancelled_sessions: Vec<String>,
    closed_sessions: Vec<String>,
    launch_configs: Vec<DriverLaunchConfig>,
}

#[derive(Clone)]
struct MockAgentDriver {
    mode: MockMode,
    state: Arc<Mutex<MockDriverState>>,
    ready_gate: Option<Arc<Notify>>,
    turn_hold_gate: Option<Arc<Notify>>,
    turn_started_notify: Option<Arc<Notify>>,
    ready_options: Vec<OptionDescriptor>,
}

impl MockAgentDriver {
    fn normal(chunks_per_turn: usize, chunk_delay_ms: u64) -> Self {
        Self::new(MockMode::Normal {
            chunks_per_turn,
            chunk_delay_ms,
            steer_behavior: SteerBehavior::Inject,
        })
    }

    fn interactive(waits: Vec<PromptWait>) -> Arc<Self> {
        Arc::new(Self::new(MockMode::Interactive(waits)))
    }

    fn new(mode: MockMode) -> Self {
        Self {
            mode,
            state: Arc::new(Mutex::new(MockDriverState::default())),
            ready_gate: None,
            turn_hold_gate: None,
            turn_started_notify: None,
            ready_options: Vec::new(),
        }
    }

    fn with_ready_gate(mut self, gate: Arc<Notify>) -> Self {
        self.ready_gate = Some(gate);
        self
    }

    fn with_turn_hold_gate(mut self, started: Arc<Notify>, release: Arc<Notify>) -> Self {
        self.turn_started_notify = Some(started);
        self.turn_hold_gate = Some(release);
        self
    }

    fn with_ready_options(mut self, options: Vec<OptionDescriptor>) -> Self {
        self.ready_options = options;
        self
    }

    fn executed_prompts(&self, session_id: &str) -> Vec<(u64, Vec<DriverContentBlock>)> {
        self.state()
            .executed_prompts
            .get(session_id)
            .cloned()
            .unwrap_or_default()
    }

    fn state(&self) -> std::sync::MutexGuard<'_, MockDriverState> {
        self.state.lock().unwrap()
    }
}

enum MidTurnControl {
    Continue,
    Cancelled,
    Closed,
}

fn emit_ev(signals: &SigTx, turn: u64, body: EventBody) {
    let _ = signals.send(DriverSignal::Event {
        turn: Some(turn),
        body,
        raw: None,
    });
}

fn emit_turn_complete(signals: &SigTx, turn: u64, stop_reason: StopReason, usage: Usage) {
    emit_ev(
        signals,
        turn,
        EventBody::TurnFinished { stop_reason, usage },
    );
    let _ = signals.send(DriverSignal::TurnCompleted { turn });
}

fn emit_message_and_finish(signals: &SigTx, turn: u64, text: String) {
    emit_ev(signals, turn, EventBody::Message { text });
    emit_turn_complete(signals, turn, StopReason::EndTurn, Usage::default());
}

fn emit_elicit_resolved(
    signals: &SigTx,
    turn: u64,
    request_id: String,
    status: ElicitationStatus,
    reason: Option<String>,
) {
    let _ = signals.send(DriverSignal::ElicitationResolved {
        request_id: request_id.clone(),
    });
    emit_ev(
        signals,
        turn,
        EventBody::ElicitationResolved {
            request_id,
            status,
            reason,
        },
    );
}

fn handle_mid_turn_cmd(
    cmd: DriverCommand,
    sid: &str,
    turn: u64,
    steer_behavior: &SteerBehavior,
    state: &Arc<Mutex<MockDriverState>>,
    signals: &SigTx,
) -> MidTurnControl {
    match cmd {
        DriverCommand::Steer {
            turn: st,
            blocks,
            reply,
        } => {
            state
                .lock()
                .unwrap()
                .received_steers
                .push((sid.into(), st, blocks));
            match steer_behavior {
                SteerBehavior::Inject => {
                    let _ = reply.send(Ok((SteerOutcome::Injected, None)));
                    emit_ev(
                        signals,
                        turn,
                        EventBody::MessageDelta {
                            text: "[steered] ".into(),
                        },
                    );
                }
                SteerBehavior::Reject(reason) => {
                    let _ = reply.send(Ok((SteerOutcome::Rejected, Some(reason.clone()))));
                }
                SteerBehavior::Unsupported(message) => {
                    let _ = reply.send(Err(DriverError::UnsupportedCapability(message.clone())));
                }
            }
            MidTurnControl::Continue
        }
        DriverCommand::Cancel => {
            state.lock().unwrap().cancelled_sessions.push(sid.into());
            MidTurnControl::Cancelled
        }
        DriverCommand::Close => {
            state.lock().unwrap().closed_sessions.push(sid.into());
            let _ = signals.send(DriverSignal::Exited {
                reason: "closed during turn".into(),
                is_error: false,
            });
            MidTurnControl::Closed
        }
        DriverCommand::AnswerPermission {
            request_id, reply, ..
        } => {
            let _ = reply.send(Err(DriverError::PermissionNotFound(request_id)));
            MidTurnControl::Continue
        }
        DriverCommand::AnswerElicitation {
            request_id, reply, ..
        } => {
            let _ = reply.send(Err(DriverError::ElicitationNotFound(request_id)));
            MidTurnControl::Continue
        }
        DriverCommand::UpdateSession { options, reply, .. } => {
            let _ = reply.send(Ok((options, Vec::new())));
            MidTurnControl::Continue
        }
        DriverCommand::Prompt { .. } => MidTurnControl::Continue,
    }
}

fn sample_option_descriptors() -> Vec<OptionDescriptor> {
    serde_json::from_str(
        r#"[{"id":"model","name":"Model","description":"Target model","category":"model","option_type":"select","choices":[{"value":"mock-pro","label":"Mock Pro"},{"value":"mock-fast","label":"Mock Fast"}],"default_value":"mock-pro","current_value":"mock-pro"}]"#,
    )
    .unwrap()
}

fn sample_permission_info(request_id: &str) -> PendingPermissionInfo {
    let mut info: PendingPermissionInfo = serde_json::from_str(
        r#"{"request_id":"","title":"Execute bash command","tool_call_id":"tool-1","kind":"execute","raw_input":{"cmd":"ls"},"options":[{"id":"allow_once","name":"Allow once","kind":"allow_once"},{"id":"reject_once","name":"Reject","kind":"reject_once"}]}"#,
    )
    .unwrap();
    info.request_id = request_id.into();
    info
}

fn sample_elicitation_info(request_id: &str) -> PendingElicitationInfo {
    let mut info: PendingElicitationInfo = serde_json::from_str(
        r#"{"request_id":"","title":"Deployment configuration","description":"Provide deployment parameters","fields":[{"id":"project_name","label":"Project Name","kind":"text","required":true},{"id":"env","label":"Environment","kind":"select","required":true,"default_value":"staging","options":[{"value":"staging","label":"Staging"},{"value":"prod","label":"Production"}]},{"id":"confirm","label":"Confirm","kind":"boolean","required":false,"default_value":false}],"requested_at":"2026-12-27T08:00:00.000Z","expires_at":"2026-12-27T08:05:00.000Z"}"#,
    )
    .unwrap();
    info.request_id = request_id.into();
    info
}

fn emit_permission_request(signals: &SigTx, turn: u64, id: &str) {
    let info = sample_permission_info(id);
    emit_ev(
        signals,
        turn,
        EventBody::PermissionRequested {
            request_id: info.request_id.clone(),
            title: info.title.clone(),
            tool_call_id: info.tool_call_id.clone(),
            kind: info.kind.clone(),
            raw_input: info.raw_input.clone(),
            options: info.options.clone(),
        },
    );
    let _ = signals.send(DriverSignal::PermissionPending(info));
}

impl AgentDriver for MockAgentDriver {
    fn spawn(
        &self,
        cfg: DriverLaunchConfig,
        mut commands: mpsc::UnboundedReceiver<DriverCommand>,
        signals: mpsc::UnboundedSender<DriverSignal>,
    ) -> Pin<Box<dyn Future<Output = Result<(), DriverError>> + Send>> {
        let Self {
            mode,
            state,
            ready_gate,
            turn_hold_gate,
            turn_started_notify,
            ready_options,
        } = self.clone();

        Box::pin(async move {
            state.lock().unwrap().launch_configs.push(cfg.clone());
            if let MockMode::FailOnSpawn(msg) = &mode {
                return Err(DriverError::Protocol(msg.clone()));
            }
            if let Some(gate) = ready_gate {
                gate.notified().await;
            }

            let ext_id = cfg
                .external_session_id
                .clone()
                .unwrap_or_else(|| format!("ext-{}", cfg.session_id));
            let _ = signals.send(DriverSignal::Ready {
                external_session_id: Some(ext_id),
                pid: Some(4242),
                plugin_version: Some("0.2.0".into()),
                options: ready_options,
            });

            let mut pending_perm: Option<(String, u64)> = None;
            let mut pending_elicit: Option<(String, u64)> = None;

            while let Some(cmd) = commands.recv().await {
                match cmd {
                    DriverCommand::Prompt { turn, blocks } => {
                        state
                            .lock()
                            .unwrap()
                            .executed_prompts
                            .entry(cfg.session_id.clone())
                            .or_default()
                            .push((turn, blocks));

                        match &mode {
                            MockMode::Normal {
                                chunks_per_turn,
                                chunk_delay_ms,
                                steer_behavior,
                            } => {
                                if let Some(notify) = &turn_started_notify {
                                    notify.notify_one();
                                }
                                let mut cancelled = false;
                                if let Some(hold) = &turn_hold_gate {
                                    let notified = hold.notified();
                                    tokio::pin!(notified);
                                    loop {
                                        tokio::select! {
                                            () = &mut notified => break,
                                            maybe_cmd = commands.recv() => {
                                                let Some(c) = maybe_cmd else { return Ok(()); };
                                                match handle_mid_turn_cmd(c, &cfg.session_id, turn, steer_behavior, &state, &signals) {
                                                    MidTurnControl::Continue => {}
                                                    MidTurnControl::Cancelled => { cancelled = true; break; }
                                                    MidTurnControl::Closed => return Ok(()),
                                                }
                                            }
                                        }
                                    }
                                }
                                if !cancelled {
                                    for i in 0..*chunks_per_turn {
                                        if *chunk_delay_ms > 0 {
                                            tokio::time::sleep(Duration::from_millis(
                                                *chunk_delay_ms,
                                            ))
                                            .await;
                                        }
                                        while let Ok(c) = commands.try_recv() {
                                            match handle_mid_turn_cmd(
                                                c,
                                                &cfg.session_id,
                                                turn,
                                                steer_behavior,
                                                &state,
                                                &signals,
                                            ) {
                                                MidTurnControl::Continue => {}
                                                MidTurnControl::Cancelled => cancelled = true,
                                                MidTurnControl::Closed => return Ok(()),
                                            }
                                        }
                                        if cancelled {
                                            break;
                                        }
                                        let text = format!("chunk-{i} ");
                                        emit_ev(&signals, turn, EventBody::MessageDelta { text });
                                    }
                                }
                                let reason = if cancelled {
                                    StopReason::Cancelled
                                } else {
                                    StopReason::EndTurn
                                };
                                let usage = Usage {
                                    input_tokens: Some(10),
                                    output_tokens: Some(5),
                                    ..Usage::default()
                                };
                                emit_turn_complete(&signals, turn, reason, usage);
                            }
                            MockMode::Interactive(waits) => {
                                for wait in waits {
                                    match wait {
                                        PromptWait::Permission(id) => {
                                            pending_perm = Some((id.clone(), turn));
                                            emit_permission_request(&signals, turn, id);
                                        }
                                        PromptWait::Elicitation(id) => {
                                            pending_elicit = Some((id.clone(), turn));
                                            let info = sample_elicitation_info(id);
                                            let _ = signals
                                                .send(DriverSignal::ElicitationPending(info));
                                        }
                                    }
                                }
                            }
                            MockMode::FailOnSpawn(_) => unreachable!(),
                        }
                    }
                    DriverCommand::Steer { reply, .. } => {
                        let _ = reply.send(Err(DriverError::InvalidState("no active turn".into())));
                    }
                    DriverCommand::AnswerPermission {
                        request_id,
                        decision,
                        reply,
                    } => {
                        let Some((_, turn)) = pending_perm.take_if(|(id, _)| id == &request_id)
                        else {
                            let _ = reply.send(Err(DriverError::PermissionNotFound(request_id)));
                            continue;
                        };
                        state.lock().unwrap().answered_permissions.push((
                            cfg.session_id.clone(),
                            request_id.clone(),
                            decision.clone(),
                        ));
                        let _ = reply.send(Ok(()));
                        let _ = signals.send(DriverSignal::PermissionResolved {
                            request_id: request_id.clone(),
                        });
                        emit_ev(
                            &signals,
                            turn,
                            EventBody::PermissionAnswered {
                                request_id,
                                option_id: decision.option_id,
                                allow: decision.allow,
                                by: "caller".into(),
                            },
                        );
                        if pending_elicit.is_none() {
                            emit_message_and_finish(
                                &signals,
                                turn,
                                "permission granted result".into(),
                            );
                        }
                    }
                    DriverCommand::AnswerElicitation {
                        request_id,
                        submission,
                        reply,
                    } => {
                        let Some((_, turn)) = pending_elicit.take_if(|(id, _)| id == &request_id)
                        else {
                            let _ = reply.send(Err(DriverError::ElicitationNotFound(request_id)));
                            continue;
                        };
                        state.lock().unwrap().answered_elicitations.push((
                            cfg.session_id.clone(),
                            request_id.clone(),
                            submission.clone(),
                        ));
                        let _ = reply.send(Ok(()));
                        emit_elicit_resolved(&signals, turn, request_id, submission.status, None);
                        if pending_perm.is_none() {
                            let summary = match submission.status {
                                ElicitationStatus::Submitted => format!(
                                    "form submitted: {}",
                                    submission
                                        .answers
                                        .get("project_name")
                                        .and_then(|v| v.as_str())
                                        .unwrap_or("none")
                                ),
                                ElicitationStatus::Cancelled => "form cancelled".into(),
                            };
                            emit_message_and_finish(&signals, turn, summary);
                        }
                    }
                    DriverCommand::UpdateSession { options, reply, .. } => {
                        let _ = reply.send(Ok((options, Vec::new())));
                    }
                    DriverCommand::Cancel => {
                        state
                            .lock()
                            .unwrap()
                            .cancelled_sessions
                            .push(cfg.session_id.clone());
                        if let Some((req_id, turn)) = pending_elicit.take() {
                            emit_elicit_resolved(
                                &signals,
                                turn,
                                req_id,
                                ElicitationStatus::Cancelled,
                                Some("turn cancelled".into()),
                            );
                            emit_turn_complete(
                                &signals,
                                turn,
                                StopReason::Cancelled,
                                Usage::default(),
                            );
                        }
                    }
                    DriverCommand::Close => {
                        state
                            .lock()
                            .unwrap()
                            .closed_sessions
                            .push(cfg.session_id.clone());
                        let _ = signals.send(DriverSignal::Exited {
                            reason: "closed by command".into(),
                            is_error: false,
                        });
                        break;
                    }
                }
            }
            Ok(())
        })
    }
}

fn open_test_store() -> (TempDir, Store) {
    let tmp = TempDir::new().unwrap();
    let store = Store::open(tmp.path().join("scheduler.db")).unwrap();
    (tmp, store)
}

fn all_events(store: &Store, id: &str) -> Vec<Event> {
    store.list_events(id, 0, usize::MAX, false).unwrap()
}

fn has_event(store: &Store, id: &str, pred: impl Fn(&EventBody) -> bool) -> bool {
    all_events(store, id).iter().any(|e| pred(&e.body))
}

fn insert_session(store: &Store, id: &str, cwd: &Path, idle_ttl_secs: u64) -> SessionRecord {
    store
        .insert_session(&NewSessionRecord {
            id: id.into(),
            plugin_id: "mock-plugin".into(),
            cwd: cwd.to_string_lossy().into_owned(),
            state: SessionState::Starting,
            options: BTreeMap::from([("model".into(), json!("mock-pro"))]),
            permission_policy: PermissionPolicy::Manual,
            idle_ttl_secs,
            owner_key_id: None,
        })
        .unwrap()
}

fn make_launch_cfg(id: &str, cwd: &Path, resume: bool, ext: Option<String>) -> DriverLaunchConfig {
    DriverLaunchConfig {
        session_id: id.into(),
        plugin_id: "mock-plugin".into(),
        cwd: cwd.to_path_buf(),
        resume,
        external_session_id: ext,
        options: BTreeMap::from([("model".into(), json!("mock-pro"))]),
        permission_policy: PermissionPolicy::Manual,
        permission_timeout_secs: 30,
        elicitation_timeout_secs: 30,
        env: BTreeMap::new(),
    }
}

fn spawn_fresh(
    store: &Store,
    id: &str,
    cwd: &Path,
    idle_ttl: u64,
    driver: Arc<MockAgentDriver>,
) -> SessionHandle {
    let rec = insert_session(store, id, cwd, idle_ttl);
    let cfg = make_launch_cfg(id, cwd, false, None);
    SessionHandle::spawn(rec, cfg, store.clone(), driver, idle_ttl)
}

async fn spawn_idle(
    store: &Store,
    id: &str,
    cwd: &Path,
    idle_ttl: u64,
    driver: Arc<MockAgentDriver>,
) -> SessionHandle {
    let handle = spawn_fresh(store, id, cwd, idle_ttl, driver);
    wait_handle_state(&handle, SessionState::Idle).await;
    handle
}

fn spawn_resumed(
    store: &Store,
    record: &SessionRecord,
    cwd: &Path,
    driver: Arc<MockAgentDriver>,
) -> SessionHandle {
    let cfg = make_launch_cfg(&record.id, cwd, true, record.external_session_id.clone());
    SessionHandle::spawn(record.clone(), cfg, store.clone(), driver, 60)
}

fn held_driver(steer_behavior: SteerBehavior) -> (Arc<MockAgentDriver>, Arc<Notify>, Arc<Notify>) {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let driver = Arc::new(
        MockAgentDriver::new(MockMode::Normal {
            chunks_per_turn: 1,
            chunk_delay_ms: 0,
            steer_behavior,
        })
        .with_turn_hold_gate(Arc::clone(&started), Arc::clone(&release)),
    );
    (driver, started, release)
}

fn text_blocks(text: &str) -> (Vec<StoredContentBlock>, Vec<DriverContentBlock>) {
    (
        vec![StoredContentBlock::Text { text: text.into() }],
        vec![DriverContentBlock::Text { text: text.into() }],
    )
}

async fn send_text(
    handle: &SessionHandle,
    text: &str,
    allow_queue: bool,
) -> Result<PromptEnqueueResult, SessionError> {
    let (sb, db) = text_blocks(text);
    handle.prompt(sb, db, allow_queue).await
}

async fn steer_text(handle: &SessionHandle, text: &str) -> Result<SteerResult, SessionError> {
    let (sb, db) = text_blocks(text);
    handle.steer(sb, db).await
}

fn allow_decision() -> PermissionDecision {
    PermissionDecision {
        option_id: Some("allow_once".into()),
        allow: true,
        reason: Some("approved".into()),
    }
}

fn submit_answers(pairs: &[(&str, Value)]) -> ElicitationSubmission {
    ElicitationSubmission {
        status: ElicitationStatus::Submitted,
        answers: pairs
            .iter()
            .map(|(k, v)| ((*k).into(), v.clone()))
            .collect(),
    }
}

fn cancel_submission() -> ElicitationSubmission {
    ElicitationSubmission {
        status: ElicitationStatus::Cancelled,
        answers: BTreeMap::new(),
    }
}

async fn wait_handle_state(handle: &SessionHandle, target: SessionState) -> SessionDetail {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let detail = handle.detail().await.unwrap();
        if detail.record.state == target {
            return detail;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for '{}' to reach {:?}, current: {:?}",
            handle.id(),
            target,
            detail.record.state
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn run_held_steer_case(
    store: &Store,
    id: &str,
    cwd: &Path,
    behavior: SteerBehavior,
    steer_msg: &str,
) -> Result<SteerResult, SessionError> {
    let (driver, started, release) = held_driver(behavior);
    let handle = spawn_idle(store, id, cwd, 60, driver).await;
    send_text(&handle, "active turn", false).await.unwrap();
    started.notified().await;
    let res = steer_text(&handle, steer_msg).await;
    release.notify_one();
    wait_handle_state(&handle, SessionState::Idle).await;
    handle.stop("done").await.unwrap();
    res
}

fn is_invalid_input<T>(res: Result<T, SessionError>) -> bool {
    matches!(res, Err(SessionError::InvalidInput(_)))
}

fn is_invalid_state<T>(res: Result<T, SessionError>) -> bool {
    matches!(res, Err(SessionError::InvalidState(_)))
}

fn is_busy<T>(res: Result<T, SessionError>) -> bool {
    matches!(res, Err(SessionError::Busy(_)))
}

async fn drain_subscription(
    mut sub: eucli_agent_scheduler::session::SessionSubscription,
) -> Vec<Event> {
    let mut out = Vec::new();
    while let Some(item) = sub.next().await {
        out.push(item.unwrap());
    }
    out
}

#[test]
fn summarize_blocks_text_formats_text_images_and_resources() {
    assert_eq!(summarize_blocks_text(&[]), "");
    assert_eq!(
        summarize_blocks_text(&text_blocks("plain prompt").0),
        "plain prompt"
    );
    let mixed_blocks: Vec<StoredContentBlock> = serde_json::from_value(json!([
        { "type": "text", "text": "inspect this screenshot" },
        { "type": "image", "attachment_id": "0123456789abcdef".repeat(4), "mime_type": "image/png", "size_bytes": 2048, "filename": "ui.png" },
        { "type": "image", "attachment_id": "fedcba9876543210".repeat(4), "mime_type": "image/webp", "size_bytes": 512 },
        { "type": "resource", "uri": "file:///workspace/README.md", "mime_type": "text/markdown", "text": "# Readme" }
    ]))
    .unwrap();
    let mixed = summarize_blocks_text(&mixed_blocks);
    for needle in [
        "inspect this screenshot",
        "[image:",
        "ui.png",
        "image/webp",
        "[resource: file:///workspace/README.md",
    ] {
        assert!(mixed.contains(needle), "missing {needle} in {mixed}");
    }
}

#[tokio::test]
async fn fresh_session_ready_options_and_multimodal_prompt_persist_blocks() {
    let (tmp, store) = open_test_store();
    let driver =
        Arc::new(MockAgentDriver::normal(3, 5).with_ready_options(sample_option_descriptors()));
    let handle = spawn_fresh(&store, "s-mm", tmp.path(), 60, driver.clone());

    let ready = wait_handle_state(&handle, SessionState::Idle).await;
    assert_eq!(ready.record.pid, Some(4242));
    assert_eq!(
        ready.record.external_session_id.as_deref(),
        Some("ext-s-mm")
    );
    assert_eq!(ready.snapshot.options.len(), 1);
    assert_eq!(ready.snapshot.options[0].id, "model");
    assert!(is_invalid_input(handle.prompt(vec![], vec![], false).await));

    let stored_blocks: Vec<StoredContentBlock> = serde_json::from_value(json!([
        { "type": "text", "text": "analyze crash" },
        { "type": "image", "attachment_id": "a".repeat(64), "mime_type": "image/png", "size_bytes": 4, "filename": "crash.png" },
        { "type": "resource", "uri": "file:///logs/app.log", "mime_type": "text/plain", "text": "panic at line 12" }
    ]))
    .unwrap();
    let driver_blocks: Vec<DriverContentBlock> = serde_json::from_value(json!([
        { "type": "text", "text": "analyze crash" },
        { "type": "image", "mime_type": "image/png", "data_base64": "AQIDBA==", "filename": "crash.png" },
        { "type": "resource", "uri": "file:///logs/app.log", "mime_type": "text/plain", "text": "panic at line 12" }
    ]))
    .unwrap();

    let res = handle
        .prompt(stored_blocks.clone(), driver_blocks.clone(), false)
        .await
        .unwrap();
    assert_eq!((res.turn, res.queued, res.position), (1, false, 0));

    let after = wait_handle_state(&handle, SessionState::Idle).await;
    assert_eq!(after.record.current_turn, Some(1));
    assert_eq!(
        after.snapshot.assistant_text_preview,
        "chunk-0 chunk-1 chunk-2 "
    );
    assert_eq!(
        (
            after.snapshot.usage.input_tokens,
            after.snapshot.usage.output_tokens
        ),
        (Some(10), Some(5))
    );
    assert_eq!(driver.executed_prompts("s-mm"), vec![(1, driver_blocks)]);

    assert!(has_event(&store, "s-mm", |b| matches!(
        b,
        EventBody::SessionStarted { plugin_id, external_session_id, plugin_version, pid, .. }
            if plugin_id == "mock-plugin"
                && external_session_id.as_deref() == Some("ext-s-mm")
                && plugin_version.as_deref() == Some("0.2.0")
                && *pid == Some(4242)
    )));
    assert!(has_event(&store, "s-mm", |b| matches!(
        b,
        EventBody::OptionsUpdated { options } if options.len() == 1 && options[0].id == "model"
    )));
    assert!(has_event(&store, "s-mm", |b| matches!(
        b,
        EventBody::PromptReceived { text, blocks }
            if text.contains("analyze crash") && text.contains("[image:") && blocks == &stored_blocks
    )));
    assert!(has_event(&store, "s-mm", |b| matches!(
        b,
        EventBody::TurnStarted { prompt, blocks }
            if prompt.contains("analyze crash") && prompt.contains("[resource:") && blocks == &stored_blocks
    )));

    handle.stop("test complete").await.unwrap();
    assert!(handle.is_finished());
}

#[tokio::test]
async fn queues_multimodal_prompts_in_order_and_rejects_when_allow_queue_is_false() {
    let (tmp, store) = open_test_store();
    let ready_gate = Arc::new(Notify::new());
    let driver = Arc::new(MockAgentDriver::normal(3, 20).with_ready_gate(Arc::clone(&ready_gate)));
    let handle = spawn_fresh(&store, "s-queue", tmp.path(), 60, driver.clone());

    assert!(is_busy(send_text(&handle, "too early", false).await));
    let q0 = send_text(&handle, "prompt-0", true).await.unwrap();
    assert_eq!((q0.turn, q0.queued, q0.position), (1, true, 1));

    ready_gate.notify_one();
    wait_handle_state(&handle, SessionState::Running).await;

    assert!(is_busy(send_text(&handle, "reject-me", false).await));
    let q1 = send_text(&handle, "prompt-1", true).await.unwrap();
    let q2 = send_text(&handle, "prompt-2", true).await.unwrap();
    assert_eq!((q1.turn, q1.queued, q1.position), (2, true, 1));
    assert_eq!((q2.turn, q2.queued, q2.position), (3, true, 2));
    assert_eq!(handle.detail().await.unwrap().queued_prompts, 2);

    wait_handle_state(&handle, SessionState::Idle).await;
    assert_eq!(
        driver.executed_prompts("s-queue"),
        vec![
            (1, text_blocks("prompt-0").1),
            (2, text_blocks("prompt-1").1),
            (3, text_blocks("prompt-2").1),
        ]
    );
    handle.stop("done").await.unwrap();
}

#[tokio::test]
async fn subscribe_from_replays_history_and_recovers_from_lag_without_gaps_or_duplicates() {
    let (tmp, store) = open_test_store();
    let record = insert_session(&store, "lag-test", tmp.path(), 60);
    let driver = Arc::new(MockAgentDriver::normal(40, 0));
    let handle = SessionHandle::spawn_with_capacity(
        record,
        make_launch_cfg("lag-test", tmp.path(), false, None),
        store.clone(),
        driver,
        60,
        8,
    );
    wait_handle_state(&handle, SessionState::Idle).await;
    send_text(&handle, "first", false).await.unwrap();
    wait_handle_state(&handle, SessionState::Idle).await;

    let sub = handle.subscribe_from(2).await.unwrap();
    let sender = handle.clone();
    let burst_task = tokio::spawn(async move {
        for i in 2..=5 {
            send_text(&sender, &format!("burst-{i}"), true)
                .await
                .unwrap();
        }
        loop {
            let d = sender.detail().await.unwrap();
            if d.record.state == SessionState::Idle && d.queued_prompts == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        sender.stop("done").await.unwrap();
    });

    let received = drain_subscription(sub).await;
    burst_task.await.unwrap();

    let expected_seqs: Vec<u64> = store
        .list_events("lag-test", 2, usize::MAX, true)
        .unwrap()
        .iter()
        .map(|e| e.seq)
        .collect();
    let actual_seqs: Vec<u64> = received.iter().map(|e| e.seq).collect();
    assert_eq!(actual_seqs.first().copied(), Some(3));
    assert_eq!(actual_seqs, expected_seqs);
    assert!(matches!(
        received.last().unwrap().body,
        EventBody::SessionStopped { .. }
    ));
    for pair in actual_seqs.windows(2) {
        assert_eq!(pair[1], pair[0] + 1);
    }

    let replayed =
        drain_subscription(replay_events_subscription(&store, "lag-test", 0, None)).await;
    assert_eq!(replayed.len(), all_events(&store, "lag-test").len());
    let loaded = load_detail_from_store(&store, "lag-test").unwrap();
    assert_eq!(loaded.record.state, SessionState::Stopped);
    assert_eq!(loaded.snapshot.state, SessionState::Stopped);
}

#[tokio::test]
async fn steer_injected_rejected_unsupported_and_invalid_states() {
    let (tmp, store) = open_test_store();

    // 1) Injected + InvalidState when Starting / Idle / Stopped + InvalidInput on empty blocks.
    let ready_gate = Arc::new(Notify::new());
    let (base_driver, started1, release1) = held_driver(SteerBehavior::Inject);
    let driver1 = Arc::new(
        base_driver
            .as_ref()
            .clone()
            .with_ready_gate(Arc::clone(&ready_gate)),
    );
    let h1 = spawn_fresh(&store, "s-steer-ok", tmp.path(), 60, driver1.clone());

    assert!(is_invalid_state(steer_text(&h1, "starting").await));
    ready_gate.notify_one();
    wait_handle_state(&h1, SessionState::Idle).await;
    assert!(is_invalid_state(steer_text(&h1, "idle").await));

    send_text(&h1, "long task", false).await.unwrap();
    started1.notified().await;
    wait_handle_state(&h1, SessionState::Running).await;
    assert!(is_invalid_input(h1.steer(vec![], vec![]).await));

    let res1 = steer_text(&h1, "switch to plan B").await.unwrap();
    assert_eq!(
        (res1.turn, res1.outcome, res1.reason),
        (1, SteerOutcome::Injected, None)
    );
    assert_eq!(driver1.state().received_steers.len(), 1);
    release1.notify_one();
    let after1 = wait_handle_state(&h1, SessionState::Idle).await;
    assert!(after1.snapshot.assistant_text_preview.contains("[steered]"));
    assert!(has_event(&store, "s-steer-ok", |b| matches!(
        b,
        EventBody::SteerSubmitted { text, .. } if text == "switch to plan B"
    )));
    assert!(has_event(&store, "s-steer-ok", |b| matches!(
        b,
        EventBody::SteerApplied {
            outcome: SteerOutcome::Injected,
            reason: None
        }
    )));
    h1.stop("done").await.unwrap();
    assert!(is_invalid_state(steer_text(&h1, "after stop").await));

    // 2) Rejected with reason persists SteerSubmitted + SteerApplied(Rejected).
    let rej_res = run_held_steer_case(
        &store,
        "s-steer-rej",
        tmp.path(),
        SteerBehavior::Reject("turn finalizing".into()),
        "too late",
    )
    .await
    .unwrap();
    assert_eq!(
        (rej_res.outcome, rej_res.reason.as_deref()),
        (SteerOutcome::Rejected, Some("turn finalizing"))
    );
    assert!(has_event(&store, "s-steer-rej", |b| matches!(
        b,
        EventBody::SteerApplied { outcome: SteerOutcome::Rejected, reason: Some(r) } if r == "turn finalizing"
    )));

    // 3) UnsupportedCapability fails fast with NO fake steer events persisted.
    let unsup_res = run_held_steer_case(
        &store,
        "s-steer-unsup",
        tmp.path(),
        SteerBehavior::Unsupported("no steering".into()),
        "unsupported",
    )
    .await;
    assert!(matches!(
        unsup_res,
        Err(SessionError::UnsupportedCapability(_))
    ));
    assert!(
        !has_event(&store, "s-steer-unsup", |b| matches!(
            b,
            EventBody::SteerSubmitted { .. } | EventBody::SteerApplied { .. }
        )),
        "must not persist fake steer events on UnsupportedCapability"
    );
}

#[tokio::test]
async fn permission_approval_and_combined_elicitation_state_transitions() {
    let (tmp, store) = open_test_store();

    let driver = MockAgentDriver::interactive(vec![PromptWait::Permission("perm-1".into())]);
    let handle = spawn_idle(&store, "s-perm", tmp.path(), 60, driver.clone()).await;

    send_text(&handle, "run risky tool", false).await.unwrap();
    let waiting = wait_handle_state(&handle, SessionState::WaitingPermission).await;
    assert_eq!(waiting.snapshot.pending_permissions.len(), 1);
    assert_eq!(waiting.snapshot.pending_permissions[0].request_id, "perm-1");
    assert!(is_invalid_state(steer_text(&handle, "during perm").await));
    assert!(matches!(
        handle
            .answer_permission("perm-missing", allow_decision())
            .await,
        Err(SessionError::PermissionNotFound(_))
    ));

    handle
        .answer_permission("perm-1", allow_decision())
        .await
        .unwrap();
    let finished = wait_handle_state(&handle, SessionState::Idle).await;
    assert!(finished.snapshot.pending_permissions.is_empty());
    assert_eq!(
        finished.snapshot.assistant_text_preview,
        "permission granted result"
    );
    assert_eq!(driver.state().answered_permissions.len(), 1);
    handle.stop("done").await.unwrap();

    // Simultaneous permission + elicitation: resolving permission returns to WaitingInput.
    let driver_both = MockAgentDriver::interactive(vec![
        PromptWait::Elicitation("elicit-both".into()),
        PromptWait::Permission("perm-both".into()),
    ]);
    let h2 = spawn_idle(&store, "s-both", tmp.path(), 60, driver_both).await;
    send_text(&h2, "need both", false).await.unwrap();
    assert!(
        wait_handle_state(&h2, SessionState::WaitingPermission)
            .await
            .snapshot
            .pending_elicitation
            .is_some()
    );

    h2.answer_permission("perm-both", allow_decision())
        .await
        .unwrap();
    let still_waiting = wait_handle_state(&h2, SessionState::WaitingInput).await;
    assert!(still_waiting.snapshot.pending_permissions.is_empty());
    assert!(still_waiting.snapshot.pending_elicitation.is_some());

    h2.answer_elicitation("elicit-both".into(), cancel_submission())
        .await
        .unwrap();
    wait_handle_state(&h2, SessionState::Idle).await;
    h2.stop("done").await.unwrap();
}

#[tokio::test]
async fn elicitation_validation_submit_cancel_and_return_to_waiting_permission() {
    let (tmp, store) = open_test_store();
    let driver = MockAgentDriver::interactive(vec![PromptWait::Elicitation("elicit-1".into())]);
    let handle = spawn_idle(&store, "s-elicit", tmp.path(), 60, driver.clone()).await;

    send_text(&handle, "ask form", false).await.unwrap();
    let waiting = wait_handle_state(&handle, SessionState::WaitingInput).await;
    let pending = waiting.snapshot.pending_elicitation.as_ref().unwrap();
    assert_eq!(
        (pending.request_id.as_str(), pending.fields.len()),
        ("elicit-1", 3)
    );
    assert!(has_event(&store, "s-elicit", |b| matches!(
        b,
        EventBody::ElicitationPending { request_id, fields, .. }
            if request_id == "elicit-1" && fields.len() == 3
    )));

    assert!(is_invalid_state(steer_text(&handle, "during form").await));
    assert!(matches!(
        handle
            .answer_elicitation("wrong-id".into(), cancel_submission())
            .await,
        Err(SessionError::ElicitationNotFound(_))
    ));

    for bad in [
        submit_answers(&[("env", json!("prod"))]),
        submit_answers(&[("project_name", json!("eucli")), ("env", json!("bad"))]),
    ] {
        assert!(is_invalid_input(
            handle.answer_elicitation("elicit-1".into(), bad).await
        ));
    }
    assert!(driver.state().answered_elicitations.is_empty());

    let valid = submit_answers(&[
        ("project_name", json!("eucli")),
        ("env", json!("prod")),
        ("confirm", json!(true)),
    ]);
    handle
        .answer_elicitation("elicit-1".into(), valid)
        .await
        .unwrap();
    let after = wait_handle_state(&handle, SessionState::Idle).await;
    assert!(after.snapshot.pending_elicitation.is_none());
    assert!(
        after
            .snapshot
            .assistant_text_preview
            .contains("form submitted: eucli")
    );
    assert_eq!(driver.state().answered_elicitations.len(), 1);

    // Turn 2: Cancelled elicitation submission succeeds.
    send_text(&handle, "ask form cancel", false).await.unwrap();
    wait_handle_state(&handle, SessionState::WaitingInput).await;
    handle
        .answer_elicitation("elicit-1".into(), cancel_submission())
        .await
        .unwrap();
    assert!(
        wait_handle_state(&handle, SessionState::Idle)
            .await
            .snapshot
            .assistant_text_preview
            .contains("form cancelled")
    );

    // Turn 3: Session cancel() while WaitingInput cancels turn and clears queued prompts.
    send_text(&handle, "ask form abort", false).await.unwrap();
    wait_handle_state(&handle, SessionState::WaitingInput).await;
    send_text(&handle, "queued behind form", true)
        .await
        .unwrap();
    handle.cancel().await.unwrap();
    let after_abort = wait_handle_state(&handle, SessionState::Idle).await;
    assert!(after_abort.snapshot.pending_elicitation.is_none());
    assert_eq!(after_abort.queued_prompts, 0);
    assert_eq!(driver.executed_prompts("s-elicit").len(), 3);
    handle.stop("done").await.unwrap();

    // Elicitation resolved while permission still pending -> transitions back to WaitingPermission.
    let driver_pe = MockAgentDriver::interactive(vec![
        PromptWait::Permission("perm-pe".into()),
        PromptWait::Elicitation("elicit-pe".into()),
    ]);
    let h_pe = spawn_idle(&store, "s-pe", tmp.path(), 60, driver_pe).await;
    send_text(&h_pe, "perm then elicit", false).await.unwrap();
    wait_handle_state(&h_pe, SessionState::WaitingInput).await;
    h_pe.answer_elicitation("elicit-pe".into(), cancel_submission())
        .await
        .unwrap();
    let back_to_perm = wait_handle_state(&h_pe, SessionState::WaitingPermission).await;
    assert!(back_to_perm.snapshot.pending_elicitation.is_none());
    assert_eq!(back_to_perm.snapshot.pending_permissions.len(), 1);
    h_pe.stop("done").await.unwrap();
}

#[tokio::test]
async fn session_resume_hydrates_snapshot_emits_resumed_and_continues_seq_and_turn() {
    let (tmp, store) = open_test_store();
    let h1 = spawn_idle(
        &store,
        "s-resume",
        tmp.path(),
        60,
        Arc::new(MockAgentDriver::normal(2, 0)),
    )
    .await;
    assert_eq!(send_text(&h1, "first run", false).await.unwrap().turn, 1);
    wait_handle_state(&h1, SessionState::Idle).await;
    h1.stop("pause before resume").await.unwrap();

    let stopped = store.get_session("s-resume").unwrap().unwrap();
    assert_eq!(
        (stopped.state, stopped.resume_count),
        (SessionState::Stopped, 0)
    );
    let seq_before_resume = stopped.last_seq;

    let driver2 =
        Arc::new(MockAgentDriver::normal(2, 0).with_ready_options(sample_option_descriptors()));
    let h2 = spawn_resumed(&store, &stopped, tmp.path(), driver2.clone());

    let resumed = wait_handle_state(&h2, SessionState::Idle).await;
    assert_eq!(resumed.record.resume_count, 1);
    assert_eq!(
        resumed.record.external_session_id.as_deref(),
        Some("ext-s-resume")
    );
    assert_eq!(resumed.snapshot.assistant_text_preview, "chunk-0 chunk-1 ");
    assert_eq!(resumed.snapshot.usage.input_tokens, Some(10));
    assert_eq!(resumed.snapshot.options.len(), 1);
    assert!(driver2.state().launch_configs[0].resume);

    assert_eq!(send_text(&h2, "second run", false).await.unwrap().turn, 2);
    let after2 = wait_handle_state(&h2, SessionState::Idle).await;
    assert_eq!(after2.record.current_turn, Some(2));
    assert_eq!(
        after2.snapshot.assistant_text_preview,
        "chunk-0 chunk-1 chunk-0 chunk-1 "
    );
    h2.stop("resume complete").await.unwrap();

    let events = all_events(&store, "s-resume");
    let seqs: Vec<u64> = events.iter().map(|e| e.seq).collect();
    assert_eq!(seqs.first().copied(), Some(1));
    for pair in seqs.windows(2) {
        assert_eq!(pair[1], pair[0] + 1);
    }
    let resumed_ev = events
        .iter()
        .find(|e| matches!(e.body, EventBody::SessionResumed { .. }))
        .expect("SessionResumed event must be persisted");
    assert_eq!(resumed_ev.seq, seq_before_resume + 1);
    assert!(matches!(
        &resumed_ev.body,
        EventBody::SessionResumed { external_session_id, resumed_from_seq }
            if external_session_id.as_deref() == Some("ext-s-resume")
                && *resumed_from_seq == seq_before_resume
    ));

    // Verify next_turn = max(record.current_turn, snapshot_max_turn) + 1.
    store
        .append_event(
            "s-resume",
            Some(7),
            EventBody::SessionNotice {
                text: "turn-7".into(),
            },
            None,
        )
        .unwrap();
    let stale_rec = store.get_session("s-resume").unwrap().unwrap();
    let h3 = spawn_resumed(
        &store,
        &stale_rec,
        tmp.path(),
        Arc::new(MockAgentDriver::normal(2, 5)),
    );
    wait_handle_state(&h3, SessionState::Idle).await;
    assert_eq!(send_text(&h3, "turn 8", false).await.unwrap().turn, 8);
    wait_handle_state(&h3, SessionState::Idle).await;
    h3.stop("done").await.unwrap();
}

#[tokio::test]
async fn idle_ttl_expires_only_while_idle_and_never_kills_active_turns() {
    let (tmp, store) = open_test_store();

    let (driver_run, started, release) = held_driver(SteerBehavior::Inject);
    let h_run = spawn_idle(&store, "s-ttl-run", tmp.path(), 1, driver_run.clone()).await;
    send_text(&h_run, "slow turn", false).await.unwrap();
    started.notified().await;

    tokio::time::sleep(Duration::from_millis(1250)).await;
    assert_eq!(
        h_run.detail().await.unwrap().record.state,
        SessionState::Running
    );
    assert!(!h_run.is_finished());

    release.notify_one();
    wait_handle_state(&h_run, SessionState::Idle).await;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while h_run.detail().await.unwrap().record.state != SessionState::Stopped {
        assert!(tokio::time::Instant::now() < deadline, "idle TTL expired");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(
        driver_run
            .state()
            .closed_sessions
            .iter()
            .any(|s| s == "s-ttl-run")
    );
    assert!(has_event(&store, "s-ttl-run", |b| matches!(
        b,
        EventBody::SessionStopped { reason } if reason == "idle ttl expired"
    )));

    // WaitingInput > 1.2s with idle_ttl_secs = 1 must NOT be killed.
    let driver_elicit =
        MockAgentDriver::interactive(vec![PromptWait::Elicitation("elicit-ttl".into())]);
    let h_elicit = spawn_idle(&store, "s-ttl-input", tmp.path(), 1, driver_elicit).await;
    send_text(&h_elicit, "form wait", false).await.unwrap();
    wait_handle_state(&h_elicit, SessionState::WaitingInput).await;

    tokio::time::sleep(Duration::from_millis(1250)).await;
    assert_eq!(
        h_elicit.detail().await.unwrap().record.state,
        SessionState::WaitingInput
    );
    assert!(!h_elicit.is_finished());
    h_elicit.stop("done").await.unwrap();
}

#[tokio::test]
async fn cancel_clears_queued_prompts_and_notifies_driver() {
    let (tmp, store) = open_test_store();
    let driver = Arc::new(MockAgentDriver::normal(15, 20));
    let handle = spawn_idle(&store, "s-cancel", tmp.path(), 60, driver.clone()).await;

    send_text(&handle, "turn-1", false).await.unwrap();
    send_text(&handle, "turn-2-queued", true).await.unwrap();
    handle.cancel().await.unwrap();
    wait_handle_state(&handle, SessionState::Idle).await;

    assert!(
        driver
            .state()
            .cancelled_sessions
            .iter()
            .any(|s| s == "s-cancel")
    );
    assert_eq!(
        driver.executed_prompts("s-cancel"),
        vec![(1, text_blocks("turn-1").1)]
    );
    handle.stop("done").await.unwrap();
}

#[tokio::test]
async fn driver_spawn_error_and_stale_restart_recovery_preserve_history() {
    let (tmp, store) = open_test_store();

    let err_driver = Arc::new(MockAgentDriver::new(MockMode::FailOnSpawn(
        "plugin handshake failed".into(),
    )));
    let h_err = spawn_fresh(&store, "s-err", tmp.path(), 60, err_driver);
    h_err.wait_finished().await;
    let err_detail = load_detail_from_store(&store, "s-err").unwrap();
    assert_eq!(err_detail.record.state, SessionState::Error);
    assert!(
        err_detail
            .record
            .last_error
            .as_deref()
            .unwrap_or_default()
            .contains("plugin handshake failed")
    );

    let h_stale = spawn_idle(
        &store,
        "s-stale",
        tmp.path(),
        60,
        Arc::new(MockAgentDriver::normal(2, 5)),
    )
    .await;
    send_text(&h_stale, "before crash", false).await.unwrap();
    wait_handle_state(&h_stale, SessionState::Idle).await;

    assert_eq!(
        store
            .mark_stale_running_sessions_stopped("server restarted")
            .unwrap(),
        1
    );
    let detail = load_detail_from_store(&store, "s-stale").unwrap();
    assert_eq!(
        (detail.record.state, detail.record.pid),
        (SessionState::Stopped, None)
    );
    assert_eq!(detail.snapshot.assistant_text_preview, "chunk-0 chunk-1 ");
    assert!(has_event(&store, "s-stale", |b| matches!(
        b,
        EventBody::SessionStopped { reason } if reason == "server restarted"
    )));

    let replayed = drain_subscription(replay_events_subscription(&store, "s-stale", 0, None)).await;
    assert_eq!(replayed.len(), all_events(&store, "s-stale").len());
    h_stale.stop("cleanup").await.unwrap();
}
