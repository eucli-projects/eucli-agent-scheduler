use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::StreamExt;
use tempfile::TempDir;
use tokio::sync::{Notify, mpsc};

use eucli_agent_scheduler::agents::AgentRegistry;
use eucli_agent_scheduler::config::ServerConfig;
use eucli_agent_scheduler::driver::{
    AgentDriver, DriverCommand, DriverError, DriverLaunchConfig, DriverSignal, PermissionDecision,
};
use eucli_agent_scheduler::event::{
    Event, EventBody, PendingPermissionInfo, PermissionOption, PermissionPolicy, SessionState,
    StopReason, Usage,
};
use eucli_agent_scheduler::manager::{CreateSessionParams, ManagerError, SessionManager};
use eucli_agent_scheduler::session::SessionHandle;
use eucli_agent_scheduler::store::{NewSessionRecord, Store};

#[derive(Debug, Clone)]
enum FakeMode {
    Normal {
        ready_delay_ms: u64,
        chunks_per_turn: usize,
        chunk_delay_ms: u64,
    },
    RequirePermission {
        request_id: String,
    },
}

impl Default for FakeMode {
    fn default() -> Self {
        Self::Normal {
            ready_delay_ms: 0,
            chunks_per_turn: 2,
            chunk_delay_ms: 5,
        }
    }
}

#[derive(Debug, Default)]
struct FakeDriverState {
    executed_prompts: HashMap<String, Vec<(u64, String)>>,
    answered_permissions: Vec<(String, String, PermissionDecision)>,
    cancelled_sessions: Vec<String>,
    closed_sessions: Vec<String>,
}

#[derive(Clone)]
struct FakeAgentDriver {
    mode: FakeMode,
    state: Arc<Mutex<FakeDriverState>>,
    ready_gate: Option<Arc<Notify>>,
}

impl FakeAgentDriver {
    fn new(mode: FakeMode) -> Self {
        Self {
            mode,
            state: Arc::new(Mutex::new(FakeDriverState::default())),
            ready_gate: None,
        }
    }

    fn with_ready_gate(mut self, gate: Arc<Notify>) -> Self {
        self.ready_gate = Some(gate);
        self
    }

    fn executed_prompts(&self, session_id: &str) -> Vec<(u64, String)> {
        self.state
            .lock()
            .unwrap()
            .executed_prompts
            .get(session_id)
            .cloned()
            .unwrap_or_default()
    }

    fn closed_sessions(&self) -> Vec<String> {
        self.state.lock().unwrap().closed_sessions.clone()
    }

    fn cancelled_sessions(&self) -> Vec<String> {
        self.state.lock().unwrap().cancelled_sessions.clone()
    }

    fn answered_permissions(&self) -> Vec<(String, String, PermissionDecision)> {
        self.state.lock().unwrap().answered_permissions.clone()
    }
}

impl AgentDriver for FakeAgentDriver {
    fn spawn(
        &self,
        cfg: DriverLaunchConfig,
        mut commands: mpsc::UnboundedReceiver<DriverCommand>,
        signals: mpsc::UnboundedSender<DriverSignal>,
    ) -> Pin<Box<dyn Future<Output = Result<(), DriverError>> + Send>> {
        let mode = self.mode.clone();
        let state = Arc::clone(&self.state);
        let ready_gate = self.ready_gate.clone();

        Box::pin(async move {
            if let Some(gate) = ready_gate {
                gate.notified().await;
            }
            if let FakeMode::Normal { ready_delay_ms, .. } = &mode
                && *ready_delay_ms > 0
            {
                tokio::time::sleep(Duration::from_millis(*ready_delay_ms)).await;
            }

            let _ = signals.send(DriverSignal::Ready {
                agent_session_id: Some(format!("acp-{}", cfg.session_id)),
                pid: Some(4242),
                adapter: Some("fake-acp".to_string()),
            });

            let mut pending_perm: Option<(String, u64)> = None;

            while let Some(cmd) = commands.recv().await {
                match cmd {
                    DriverCommand::Prompt { turn, text } => {
                        state
                            .lock()
                            .unwrap()
                            .executed_prompts
                            .entry(cfg.session_id.clone())
                            .or_default()
                            .push((turn, text.clone()));

                        let _ = signals.send(DriverSignal::Event {
                            turn: Some(turn),
                            body: EventBody::TurnStarted {
                                prompt: text.clone(),
                            },
                            raw: None,
                        });

                        match &mode {
                            FakeMode::Normal {
                                chunks_per_turn,
                                chunk_delay_ms,
                                ..
                            } => {
                                let mut cancelled = false;
                                for i in 0..*chunks_per_turn {
                                    if *chunk_delay_ms > 0 {
                                        tokio::time::sleep(Duration::from_millis(*chunk_delay_ms))
                                            .await;
                                    }
                                    // Drain any Cancel or Close sent mid-turn.
                                    while let Ok(pending_cmd) = commands.try_recv() {
                                        match pending_cmd {
                                            DriverCommand::Cancel => {
                                                state
                                                    .lock()
                                                    .unwrap()
                                                    .cancelled_sessions
                                                    .push(cfg.session_id.clone());
                                                cancelled = true;
                                            }
                                            DriverCommand::Close => {
                                                state
                                                    .lock()
                                                    .unwrap()
                                                    .closed_sessions
                                                    .push(cfg.session_id.clone());
                                                let _ = signals.send(DriverSignal::Exited {
                                                    reason: "closed during turn".to_string(),
                                                    is_error: false,
                                                });
                                                return Ok(());
                                            }
                                            DriverCommand::AnswerPermission { reply, .. } => {
                                                let _ = reply.send(Err(
                                                    DriverError::PermissionNotFound(
                                                        "none".to_string(),
                                                    ),
                                                ));
                                            }
                                            DriverCommand::Prompt { .. } => {}
                                        }
                                    }
                                    if cancelled {
                                        break;
                                    }
                                    let _ = signals.send(DriverSignal::Event {
                                        turn: Some(turn),
                                        body: EventBody::MessageDelta {
                                            text: format!("chunk-{i} "),
                                        },
                                        raw: None,
                                    });
                                }

                                let stop_reason = if cancelled {
                                    StopReason::Cancelled
                                } else {
                                    StopReason::EndTurn
                                };
                                let _ = signals.send(DriverSignal::Event {
                                    turn: Some(turn),
                                    body: EventBody::TurnFinished {
                                        stop_reason,
                                        usage: Usage {
                                            input_tokens: Some(10),
                                            output_tokens: Some(5),
                                            ..Usage::default()
                                        },
                                    },
                                    raw: None,
                                });
                                let _ = signals.send(DriverSignal::TurnCompleted { turn });
                            }
                            FakeMode::RequirePermission { request_id } => {
                                let info = PendingPermissionInfo {
                                    request_id: request_id.clone(),
                                    title: "Execute bash command".to_string(),
                                    tool_call_id: Some("tool-1".to_string()),
                                    kind: Some("execute".to_string()),
                                    raw_input: Some(serde_json::json!({"cmd": "ls"})),
                                    options: vec![
                                        PermissionOption {
                                            id: "allow_once".to_string(),
                                            name: "Allow once".to_string(),
                                            kind: "allow_once".to_string(),
                                        },
                                        PermissionOption {
                                            id: "reject_once".to_string(),
                                            name: "Reject".to_string(),
                                            kind: "reject_once".to_string(),
                                        },
                                    ],
                                    created_at: None,
                                };
                                pending_perm = Some((request_id.clone(), turn));
                                let _ = signals.send(DriverSignal::Event {
                                    turn: Some(turn),
                                    body: EventBody::PermissionRequested {
                                        request_id: info.request_id.clone(),
                                        title: info.title.clone(),
                                        tool_call_id: info.tool_call_id.clone(),
                                        kind: info.kind.clone(),
                                        raw_input: info.raw_input.clone(),
                                        options: info.options.clone(),
                                    },
                                    raw: None,
                                });
                                let _ = signals.send(DriverSignal::PermissionPending(info));
                            }
                        }
                    }
                    DriverCommand::AnswerPermission {
                        request_id,
                        decision,
                        reply,
                    } => {
                        let matches = pending_perm
                            .as_ref()
                            .is_some_and(|(id, _)| id == &request_id);
                        if !matches {
                            let _ = reply.send(Err(DriverError::PermissionNotFound(request_id)));
                            continue;
                        }
                        let (_, turn) = pending_perm.take().unwrap();
                        state.lock().unwrap().answered_permissions.push((
                            cfg.session_id.clone(),
                            request_id.clone(),
                            decision.clone(),
                        ));
                        let _ = reply.send(Ok(()));
                        let _ = signals.send(DriverSignal::PermissionResolved {
                            request_id: request_id.clone(),
                        });
                        let _ = signals.send(DriverSignal::Event {
                            turn: Some(turn),
                            body: EventBody::PermissionAnswered {
                                request_id,
                                option_id: decision.option_id,
                                allow: decision.allow,
                                by: "caller".to_string(),
                            },
                            raw: None,
                        });
                        let _ = signals.send(DriverSignal::Event {
                            turn: Some(turn),
                            body: EventBody::Message {
                                text: "permission granted result".to_string(),
                            },
                            raw: None,
                        });
                        let _ = signals.send(DriverSignal::Event {
                            turn: Some(turn),
                            body: EventBody::TurnFinished {
                                stop_reason: StopReason::EndTurn,
                                usage: Usage::default(),
                            },
                            raw: None,
                        });
                        let _ = signals.send(DriverSignal::TurnCompleted { turn });
                    }
                    DriverCommand::Cancel => {
                        state
                            .lock()
                            .unwrap()
                            .cancelled_sessions
                            .push(cfg.session_id.clone());
                    }
                    DriverCommand::Close => {
                        state
                            .lock()
                            .unwrap()
                            .closed_sessions
                            .push(cfg.session_id.clone());
                        let _ = signals.send(DriverSignal::Exited {
                            reason: "closed by command".to_string(),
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

fn test_config(tmp: &TempDir, max_sessions: usize, idle_ttl_secs: u64) -> ServerConfig {
    ServerConfig {
        data_dir: tmp.path().to_path_buf(),
        max_concurrent_sessions: max_sessions,
        default_idle_ttl_secs: idle_ttl_secs,
        ..ServerConfig::default()
    }
}

fn make_params(cwd: &TempDir) -> CreateSessionParams {
    CreateSessionParams {
        agent: "codex".to_string(),
        cwd: cwd.path().to_path_buf(),
        name: None,
        model: Some("gpt-5".to_string()),
        effort: None,
        mode: None,
        permission_policy: Some(PermissionPolicy::Manual),
        idle_ttl_secs: None,
        env: BTreeMap::new(),
    }
}

async fn wait_for_state(
    mgr: &SessionManager,
    id: &str,
    target: SessionState,
) -> eucli_agent_scheduler::session::SessionDetail {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let detail = mgr.get_session(id).await.unwrap();
        if detail.record.state == target {
            return detail;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for session {id} to reach state {target:?}, current: {:?}",
            detail.record.state
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn create_session_ready_and_send_prompt() {
    let tmp = TempDir::new().unwrap();
    let store = Store::open(tmp.path().join("scheduler.db")).unwrap();
    let registry = AgentRegistry::builtin().unwrap();
    let driver = Arc::new(FakeAgentDriver::new(FakeMode::Normal {
        ready_delay_ms: 0,
        chunks_per_turn: 3,
        chunk_delay_ms: 5,
    }));
    let mgr =
        SessionManager::new(test_config(&tmp, 4, 60), registry, store, driver.clone()).unwrap();

    // Unknown agent returns UnknownAgent
    let mut bad_agent = make_params(&tmp);
    bad_agent.agent = "nonexistent-agent".to_string();
    assert!(matches!(
        mgr.create_session(bad_agent).await,
        Err(ManagerError::UnknownAgent(_))
    ));

    // Invalid cwd returns InvalidInput
    let mut bad_cwd = make_params(&tmp);
    bad_cwd.cwd = tmp.path().join("does-not-exist");
    assert!(matches!(
        mgr.create_session(bad_cwd).await,
        Err(ManagerError::InvalidInput(_))
    ));

    let created = mgr.create_session(make_params(&tmp)).await.unwrap();
    let id = created.record.id.clone();

    let ready = wait_for_state(&mgr, &id, SessionState::Idle).await;
    assert_eq!(ready.record.pid, Some(4242));
    assert_eq!(
        ready.record.agent_session_id.as_deref(),
        Some(format!("acp-{id}").as_str())
    );

    let res = mgr
        .send_prompt(&id, "hello world".to_string(), false)
        .await
        .unwrap();
    assert_eq!(res.turn, 1);
    assert!(!res.queued);
    assert_eq!(res.position, 0);

    let after = wait_for_state(&mgr, &id, SessionState::Idle).await;
    assert_eq!(after.record.current_turn, Some(1));
    assert_eq!(
        after.snapshot.assistant_text_preview,
        "chunk-0 chunk-1 chunk-2 "
    );
    assert_eq!(after.snapshot.usage.input_tokens, Some(10));
    assert_eq!(after.snapshot.usage.output_tokens, Some(5));

    let events = mgr.list_events(&id, 0, 100, false).await.unwrap();
    assert!(
        events
            .iter()
            .any(|e| matches!(e.body, EventBody::SessionStarted { .. }))
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e.body, EventBody::TurnStarted { .. }))
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e.body, EventBody::TurnFinished { .. }))
    );

    mgr.shutdown().await;
    assert_eq!(mgr.active_count(), 0);
}

#[tokio::test]
async fn rejects_sessions_when_max_concurrent_sessions_reached() {
    let tmp = TempDir::new().unwrap();
    let store = Store::open(tmp.path().join("scheduler.db")).unwrap();
    let registry = AgentRegistry::builtin().unwrap();
    let driver = Arc::new(FakeAgentDriver::new(FakeMode::default()));
    let mgr = SessionManager::new(test_config(&tmp, 2, 60), registry, store, driver).unwrap();

    let s1 = mgr.create_session(make_params(&tmp)).await.unwrap();
    let s2 = mgr.create_session(make_params(&tmp)).await.unwrap();
    assert_eq!(mgr.active_count(), 2);

    let err = mgr.create_session(make_params(&tmp)).await.unwrap_err();
    assert!(matches!(err, ManagerError::CapacityReached { max: 2 }));

    // Stopping one frees capacity for another.
    mgr.stop_and_delete_session(&s1.record.id, false)
        .await
        .unwrap();
    assert_eq!(mgr.active_count(), 1);

    let s3 = mgr.create_session(make_params(&tmp)).await.unwrap();
    assert_eq!(mgr.active_count(), 2);

    // Purge s2 and s3
    mgr.stop_and_delete_session(&s2.record.id, true)
        .await
        .unwrap();
    mgr.stop_and_delete_session(&s3.record.id, true)
        .await
        .unwrap();
    assert!(matches!(
        mgr.get_session(&s2.record.id).await,
        Err(ManagerError::NotFound(_))
    ));
    assert_eq!(mgr.active_count(), 0);
}

#[tokio::test]
async fn queues_prompts_in_order_and_rejects_when_allow_queue_is_false() {
    let tmp = TempDir::new().unwrap();
    let store = Store::open(tmp.path().join("scheduler.db")).unwrap();
    let registry = AgentRegistry::builtin().unwrap();
    let ready_gate = Arc::new(Notify::new());
    let driver = Arc::new(
        FakeAgentDriver::new(FakeMode::Normal {
            ready_delay_ms: 0,
            chunks_per_turn: 3,
            chunk_delay_ms: 20,
        })
        .with_ready_gate(Arc::clone(&ready_gate)),
    );
    let mgr =
        SessionManager::new(test_config(&tmp, 4, 60), registry, store, driver.clone()).unwrap();

    // Prompt while Starting: allow_queue=false -> Conflict, allow_queue=true -> queued!
    let created = mgr.create_session(make_params(&tmp)).await.unwrap();
    let id = created.record.id.clone();

    let conflict_starting = mgr
        .send_prompt(&id, "too early".to_string(), false)
        .await
        .unwrap_err();
    assert!(matches!(conflict_starting, ManagerError::Conflict(_)));

    let q0 = mgr
        .send_prompt(&id, "prompt-0".to_string(), true)
        .await
        .unwrap();
    assert!(q0.queued);
    assert_eq!(q0.turn, 1);
    assert_eq!(q0.position, 1);

    // Release Ready -> prompt-0 runs immediately.
    ready_gate.notify_one();
    wait_for_state(&mgr, &id, SessionState::Running).await;

    // While Running, allow_queue=false -> Conflict
    let conflict_running = mgr
        .send_prompt(&id, "reject-me".to_string(), false)
        .await
        .unwrap_err();
    assert!(matches!(conflict_running, ManagerError::Conflict(_)));

    // Queue two more prompts while Running.
    let q1 = mgr
        .send_prompt(&id, "prompt-1".to_string(), true)
        .await
        .unwrap();
    let q2 = mgr
        .send_prompt(&id, "prompt-2".to_string(), true)
        .await
        .unwrap();
    assert!(q1.queued);
    assert_eq!(q1.turn, 2);
    assert_eq!(q1.position, 1);
    assert!(q2.queued);
    assert_eq!(q2.turn, 3);
    assert_eq!(q2.position, 2);

    wait_for_state(&mgr, &id, SessionState::Idle).await;

    let executed = driver.executed_prompts(&id);
    assert_eq!(
        executed,
        vec![
            (1, "prompt-0".to_string()),
            (2, "prompt-1".to_string()),
            (3, "prompt-2".to_string()),
        ]
    );

    mgr.shutdown().await;
}

#[tokio::test]
async fn subscribe_from_replays_history_and_recovers_from_lag_without_gaps_or_duplicates() {
    let tmp = TempDir::new().unwrap();
    let store = Store::open(tmp.path().join("scheduler.db")).unwrap();

    // Insert a session and spawn SessionHandle with a small broadcast capacity (8) to exercise Lagged recovery.
    let new_rec = NewSessionRecord {
        id: "lag-test".to_string(),
        agent: "codex".to_string(),
        cwd: tmp.path().to_string_lossy().into_owned(),
        state: SessionState::Starting,
        model: None,
        effort: None,
        mode: None,
        permission_policy: PermissionPolicy::Manual,
        idle_ttl_secs: 60,
    };
    let record = store.insert_session(&new_rec).unwrap();

    let driver = Arc::new(FakeAgentDriver::new(FakeMode::Normal {
        ready_delay_ms: 0,
        chunks_per_turn: 40,
        chunk_delay_ms: 0,
    }));
    let launch_cfg = DriverLaunchConfig {
        session_id: record.id.clone(),
        agent_spec: AgentRegistry::builtin()
            .unwrap()
            .get("codex")
            .unwrap()
            .clone(),
        cwd: tmp.path().to_path_buf(),
        model: None,
        effort: None,
        mode: None,
        permission_policy: PermissionPolicy::Manual,
        permission_timeout_secs: 30,
        env: BTreeMap::new(),
    };

    let handle =
        SessionHandle::spawn_with_capacity(record, launch_cfg, store.clone(), driver, 60, 8);

    // Wait until Ready
    loop {
        if handle.detail().await.unwrap().record.state == SessionState::Idle {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    // Run turn 1 to create persisted history before subscribing.
    handle
        .send_prompt("first".to_string(), false)
        .await
        .unwrap();
    loop {
        if handle.detail().await.unwrap().record.state == SessionState::Idle {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    // Subscribe from after_seq = 2 while concurrently sending multiple burst turns (exceeding ring capacity 8).
    let mut sub = handle.subscribe_from(2).await.unwrap();

    let sender_handle = handle.clone();
    let burst_task = tokio::spawn(async move {
        for i in 2..=5 {
            sender_handle
                .send_prompt(format!("burst-{i}"), true)
                .await
                .unwrap();
        }
        // Wait for all burst turns to finish, then stop.
        loop {
            let d = sender_handle.detail().await.unwrap();
            if d.record.state == SessionState::Idle && d.queued_prompts == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        sender_handle.stop("done").await.unwrap();
    });

    let mut received: Vec<Event> = Vec::new();
    while let Some(item) = sub.next().await {
        received.push(item.unwrap());
    }
    burst_task.await.unwrap();

    let all_persisted = store.list_events("lag-test", 2, usize::MAX, true).unwrap();
    let expected_seqs: Vec<u64> = all_persisted.iter().map(|e| e.seq).collect();
    let actual_seqs: Vec<u64> = received.iter().map(|e| e.seq).collect();

    assert!(!actual_seqs.is_empty());
    assert_eq!(actual_seqs.first().copied(), Some(3));
    assert_eq!(actual_seqs, expected_seqs);
    assert!(matches!(
        received.last().unwrap().body,
        EventBody::SessionStopped { .. }
    ));
    // Verify strictly increasing with no duplicates or gaps.
    for pair in actual_seqs.windows(2) {
        assert_eq!(pair[1], pair[0] + 1);
    }
}

#[tokio::test]
async fn manual_permission_transitions_waiting_permission_to_running_to_idle() {
    let tmp = TempDir::new().unwrap();
    let store = Store::open(tmp.path().join("scheduler.db")).unwrap();
    let registry = AgentRegistry::builtin().unwrap();
    let driver = Arc::new(FakeAgentDriver::new(FakeMode::RequirePermission {
        request_id: "perm-1".to_string(),
    }));
    let mgr =
        SessionManager::new(test_config(&tmp, 4, 60), registry, store, driver.clone()).unwrap();

    let created = mgr.create_session(make_params(&tmp)).await.unwrap();
    let id = created.record.id.clone();
    wait_for_state(&mgr, &id, SessionState::Idle).await;

    mgr.send_prompt(&id, "run risky tool".to_string(), false)
        .await
        .unwrap();

    let waiting = wait_for_state(&mgr, &id, SessionState::WaitingPermission).await;
    assert_eq!(waiting.snapshot.pending_permissions.len(), 1);
    assert_eq!(waiting.snapshot.pending_permissions[0].request_id, "perm-1");

    // Wrong request_id yields NotFound
    let bad_perm = mgr
        .answer_permission(
            &id,
            "perm-missing",
            PermissionDecision {
                option_id: Some("allow_once".to_string()),
                allow: true,
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(bad_perm, ManagerError::NotFound(_)));

    // Correct request_id resolves permission and completes turn -> Idle
    mgr.answer_permission(
        &id,
        "perm-1",
        PermissionDecision {
            option_id: Some("allow_once".to_string()),
            allow: true,
        },
    )
    .await
    .unwrap();

    let finished = wait_for_state(&mgr, &id, SessionState::Idle).await;
    assert!(finished.snapshot.pending_permissions.is_empty());
    assert_eq!(
        finished.snapshot.assistant_text_preview,
        "permission granted result"
    );
    assert_eq!(driver.answered_permissions().len(), 1);

    mgr.shutdown().await;
}

#[tokio::test]
async fn idle_ttl_expires_and_stops_session_automatically() {
    let tmp = TempDir::new().unwrap();
    let store = Store::open(tmp.path().join("scheduler.db")).unwrap();
    let registry = AgentRegistry::builtin().unwrap();
    let driver = Arc::new(FakeAgentDriver::new(FakeMode::default()));
    let mgr =
        SessionManager::new(test_config(&tmp, 4, 60), registry, store, driver.clone()).unwrap();

    let mut params = make_params(&tmp);
    params.idle_ttl_secs = Some(1);

    let created = mgr.create_session(params).await.unwrap();
    let id = created.record.id.clone();
    wait_for_state(&mgr, &id, SessionState::Idle).await;

    // Poll get_session every 100ms to also verify read-only queries do NOT reset idle TTL.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let detail = mgr.get_session(&id).await.unwrap();
        if detail.record.state == SessionState::Stopped {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "idle TTL did not expire in time"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    assert_eq!(mgr.active_count(), 0);
    assert!(driver.closed_sessions().contains(&id));

    let events = mgr.list_events(&id, 0, 100, false).await.unwrap();
    assert!(events.iter().any(|e| {
        matches!(
            &e.body,
            EventBody::SessionStopped { reason } if reason == "idle ttl expired"
        )
    }));
}

#[tokio::test]
async fn restart_hydration_marks_stale_sessions_stopped_and_preserves_history_queries() {
    let tmp = TempDir::new().unwrap();
    let db_path = tmp.path().join("scheduler.db");
    let registry = AgentRegistry::builtin().unwrap();
    let driver = Arc::new(FakeAgentDriver::new(FakeMode::default()));

    // First manager run: create a session, execute a prompt, then drop manager WITHOUT shutdown()
    // (simulating an abrupt process crash / restart while session was still active in DB).
    let session_id = {
        let store = Store::open(&db_path).unwrap();
        let mgr = SessionManager::new(
            test_config(&tmp, 4, 60),
            registry.clone(),
            store,
            driver.clone(),
        )
        .unwrap();

        let created = mgr.create_session(make_params(&tmp)).await.unwrap();
        let id = created.record.id.clone();
        wait_for_state(&mgr, &id, SessionState::Idle).await;
        mgr.send_prompt(&id, "before crash".to_string(), false)
            .await
            .unwrap();
        wait_for_state(&mgr, &id, SessionState::Idle).await;
        id
    };

    // Second manager run against the same SQLite file: startup hydration must mark it Stopped.
    let store2 = Store::open(&db_path).unwrap();
    let mgr2 = SessionManager::new(test_config(&tmp, 4, 60), registry, store2, driver).unwrap();

    assert_eq!(mgr2.active_count(), 0);

    let detail = mgr2.get_session(&session_id).await.unwrap();
    assert_eq!(detail.record.state, SessionState::Stopped);
    assert_eq!(detail.record.pid, None);
    assert_eq!(detail.snapshot.state, SessionState::Stopped);
    assert_eq!(detail.snapshot.assistant_text_preview, "chunk-0 chunk-1 ");

    let all = mgr2
        .list_sessions(Some(SessionState::Stopped))
        .await
        .unwrap();
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].record.id, session_id);

    // Sending prompt to stopped historical session returns Conflict.
    assert!(matches!(
        mgr2.send_prompt(&session_id, "after restart".to_string(), true)
            .await,
        Err(ManagerError::Conflict(_))
    ));

    // list_events and subscribe_events still replay all historical events including "server restarted" and close.
    let events = mgr2.list_events(&session_id, 0, 100, false).await.unwrap();
    assert!(events.iter().any(|e| {
        matches!(
            &e.body,
            EventBody::SessionStopped { reason } if reason == "server restarted"
        )
    }));

    let mut sub = mgr2.subscribe_events(&session_id, 0).await.unwrap();
    let mut replayed = Vec::new();
    while let Some(item) = sub.recv().await {
        replayed.push(item.unwrap());
    }
    assert_eq!(replayed.len(), events.len());
    assert_eq!(
        replayed.iter().map(|e| e.seq).collect::<Vec<_>>(),
        events.iter().map(|e| e.seq).collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn cancel_clears_queued_prompts_and_notifies_driver() {
    let tmp = TempDir::new().unwrap();
    let store = Store::open(tmp.path().join("scheduler.db")).unwrap();
    let registry = AgentRegistry::builtin().unwrap();
    let driver = Arc::new(FakeAgentDriver::new(FakeMode::Normal {
        ready_delay_ms: 0,
        chunks_per_turn: 10,
        chunk_delay_ms: 20,
    }));
    let mgr =
        SessionManager::new(test_config(&tmp, 4, 60), registry, store, driver.clone()).unwrap();

    let created = mgr.create_session(make_params(&tmp)).await.unwrap();
    let id = created.record.id.clone();
    wait_for_state(&mgr, &id, SessionState::Idle).await;

    mgr.send_prompt(&id, "turn-1".to_string(), false)
        .await
        .unwrap();
    mgr.send_prompt(&id, "turn-2-queued".to_string(), true)
        .await
        .unwrap();

    mgr.cancel_session(&id).await.unwrap();
    wait_for_state(&mgr, &id, SessionState::Idle).await;

    assert!(driver.cancelled_sessions().contains(&id));
    // Queued prompt should not have been executed after cancel.
    assert_eq!(
        driver.executed_prompts(&id),
        vec![(1, "turn-1".to_string())]
    );

    mgr.shutdown().await;
}
