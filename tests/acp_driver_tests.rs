use std::collections::BTreeMap;
use std::time::Duration;

use eucli_agent_scheduler::acp_driver::AcpDriver;
use eucli_agent_scheduler::agents::{AgentSpec, OptionIds};
use eucli_agent_scheduler::driver::{
    AgentDriver, DriverCommand, DriverLaunchConfig, DriverSignal, PermissionDecision,
};
use eucli_agent_scheduler::event::{EventBody, PermissionPolicy, StopReason};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

const TEST_TIMEOUT: Duration = Duration::from_secs(10);

fn mock_agent_spec() -> AgentSpec {
    AgentSpec {
        id: "mock".to_string(),
        kind: "acp".to_string(),
        command: vec![env!("CARGO_BIN_EXE_mock_acp_agent").to_string()],
        requires: None,
        paths: Vec::new(),
        env: BTreeMap::new(),
        docs: None,
        options: OptionIds {
            model: Some("model".to_string()),
            effort: Some("reasoning_effort".to_string()),
            mode: Some("mode".to_string()),
        },
        effort: BTreeMap::from([
            ("low".to_string(), "low".to_string()),
            ("medium".to_string(), "medium".to_string()),
            ("high".to_string(), "high".to_string()),
        ]),
        modes: BTreeMap::from([
            ("read-only".to_string(), "read-only".to_string()),
            ("workspace".to_string(), "workspace-write".to_string()),
            ("full".to_string(), "agent-full-access".to_string()),
        ]),
        reject: vec!["reject_once".to_string()],
    }
}

fn launch_cfg(policy: PermissionPolicy, permission_timeout_secs: u64) -> DriverLaunchConfig {
    DriverLaunchConfig {
        session_id: "test-session".to_string(),
        agent_spec: mock_agent_spec(),
        cwd: std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from(".")),
        model: Some("mock-model-2".to_string()),
        effort: Some("high".to_string()),
        mode: Some("workspace".to_string()),
        permission_policy: policy,
        permission_timeout_secs,
        env: BTreeMap::new(),
    }
}

fn start_driver(
    cfg: DriverLaunchConfig,
) -> (
    mpsc::UnboundedSender<DriverCommand>,
    mpsc::UnboundedReceiver<DriverSignal>,
    JoinHandle<Result<(), eucli_agent_scheduler::driver::DriverError>>,
) {
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (sig_tx, sig_rx) = mpsc::unbounded_channel();
    let handle = tokio::spawn(AcpDriver.spawn(cfg, cmd_rx, sig_tx));
    (cmd_tx, sig_rx, handle)
}

async fn recv_signal(rx: &mut mpsc::UnboundedReceiver<DriverSignal>) -> DriverSignal {
    tokio::time::timeout(TEST_TIMEOUT, rx.recv())
        .await
        .expect("timed out waiting for driver signal")
        .expect("driver signal channel closed unexpectedly")
}

async fn collect_until<F>(
    rx: &mut mpsc::UnboundedReceiver<DriverSignal>,
    mut predicate: F,
) -> Vec<DriverSignal>
where
    F: FnMut(&DriverSignal) -> bool,
{
    let mut collected = Vec::new();
    loop {
        let sig = recv_signal(rx).await;
        let done = predicate(&sig);
        collected.push(sig);
        if done {
            return collected;
        }
    }
}

async fn wait_ready(rx: &mut mpsc::UnboundedReceiver<DriverSignal>) -> Vec<DriverSignal> {
    collect_until(rx, |sig| matches!(sig, DriverSignal::Ready { .. })).await
}

async fn close_and_join(
    cmd_tx: &mpsc::UnboundedSender<DriverCommand>,
    rx: &mut mpsc::UnboundedReceiver<DriverSignal>,
    handle: JoinHandle<Result<(), eucli_agent_scheduler::driver::DriverError>>,
) {
    let _ = cmd_tx.send(DriverCommand::Close);
    let signals = collect_until(rx, |sig| matches!(sig, DriverSignal::Exited { .. })).await;
    assert!(matches!(
        signals.last(),
        Some(DriverSignal::Exited {
            is_error: false,
            ..
        })
    ));
    let res = tokio::time::timeout(TEST_TIMEOUT, handle)
        .await
        .expect("driver task timed out on close")
        .expect("driver task panicked");
    assert!(res.is_ok(), "expected clean exit, got {res:?}");
}

#[tokio::test]
async fn handshake_multi_turn_streaming_and_usage() {
    let (cmd_tx, mut sig_rx, handle) = start_driver(launch_cfg(PermissionPolicy::AutoApprove, 0));

    let startup = wait_ready(&mut sig_rx).await;
    assert!(startup.iter().any(|s| matches!(
        s,
        DriverSignal::Event {
            body: EventBody::SessionStarted { agent, agent_session_id: Some(id), adapter: Some(adp), .. },
            ..
        } if agent == "mock" && id == "mock-session-1" && adp.contains("mock-acp-agent")
    )));
    assert!(startup.iter().any(|s| matches!(
        s,
        DriverSignal::Ready {
            agent_session_id: Some(id),
            ..
        } if id == "mock-session-1"
    )));

    // Turn 1
    cmd_tx
        .send(DriverCommand::Prompt {
            turn: 1,
            text: "hello".to_string(),
        })
        .unwrap();
    let turn1 = collect_until(&mut sig_rx, |s| {
        matches!(s, DriverSignal::TurnCompleted { turn: 1 })
    })
    .await;

    let deltas1: String = turn1
        .iter()
        .filter_map(|s| match s {
            DriverSignal::Event {
                body: EventBody::MessageDelta { text },
                ..
            } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(deltas1, "Echo: hello [done]");
    assert!(turn1.iter().any(|s| matches!(
        s,
        DriverSignal::Event {
            turn: Some(1),
            body: EventBody::Message { text },
            ..
        } if text == "Echo: hello [done]"
    )));
    assert!(turn1.iter().any(|s| matches!(
        s,
        DriverSignal::Event {
            turn: Some(1),
            body: EventBody::TurnFinished {
                stop_reason: StopReason::EndTurn,
                usage,
            },
            ..
        } if usage.input_tokens == Some(10)
            && usage.output_tokens == Some(20)
            && usage.total_tokens == Some(30)
    )));

    // Turn 2
    cmd_tx
        .send(DriverCommand::Prompt {
            turn: 2,
            text: "second turn".to_string(),
        })
        .unwrap();
    let turn2 = collect_until(&mut sig_rx, |s| {
        matches!(s, DriverSignal::TurnCompleted { turn: 2 })
    })
    .await;
    assert!(turn2.iter().any(|s| matches!(
        s,
        DriverSignal::Event {
            turn: Some(2),
            body: EventBody::Message { text },
            ..
        } if text == "Echo: second turn [done]"
    )));

    close_and_join(&cmd_tx, &mut sig_rx, handle).await;
}

#[tokio::test]
async fn tools_and_plan_events_are_mapped() {
    let (cmd_tx, mut sig_rx, handle) = start_driver(launch_cfg(PermissionPolicy::AutoApprove, 0));
    wait_ready(&mut sig_rx).await;

    cmd_tx
        .send(DriverCommand::Prompt {
            turn: 1,
            text: "[plan] [tools] inspect".to_string(),
        })
        .unwrap();

    let events = collect_until(&mut sig_rx, |s| {
        matches!(s, DriverSignal::TurnCompleted { turn: 1 })
    })
    .await;

    assert!(events.iter().any(|s| matches!(
        s,
        DriverSignal::Event {
            turn: Some(1),
            body: EventBody::Plan { entries },
            ..
        } if entries.len() == 2 && entries[0].content == "Inspect repository"
    )));
    assert!(events.iter().any(|s| matches!(
        s,
        DriverSignal::Event {
            turn: Some(1),
            body: EventBody::ThoughtDelta { text },
            ..
        } if text.contains("Analyzing")
    )));
    assert!(events.iter().any(|s| matches!(
        s,
        DriverSignal::Event {
            turn: Some(1),
            body: EventBody::ToolStarted { id, title, kind: Some(k), locations, .. },
            ..
        } if id == "tool-1" && title == "Read Cargo.toml" && k == "read" && *locations == ["Cargo.toml"]
    )));
    assert!(events.iter().any(|s| matches!(
        s,
        DriverSignal::Event {
            turn: Some(1),
            body: EventBody::ToolFinished { id, status, output: Some(out), .. },
            ..
        } if id == "tool-1" && status == "completed" && out.contains("eucli-agent-scheduler")
    )));
    assert!(events.iter().any(|s| matches!(
        s,
        DriverSignal::Event {
            turn: Some(1),
            body: EventBody::Usage(u),
            ..
        } if u.context_used == Some(120) && u.context_size == Some(4096)
    )));
    assert!(events.iter().any(|s| matches!(
        s,
        DriverSignal::Event {
            turn: Some(1),
            body: EventBody::TurnFinished { stop_reason: StopReason::EndTurn, usage },
            ..
        } if usage.input_tokens == Some(15) && usage.output_tokens == Some(25)
    )));

    close_and_join(&cmd_tx, &mut sig_rx, handle).await;
}

#[tokio::test]
async fn manual_permission_allow_and_timeout_and_auto_policies() {
    // 1. Manual -> AnswerPermission(allow = true)
    {
        let (cmd_tx, mut sig_rx, handle) = start_driver(launch_cfg(PermissionPolicy::Manual, 0));
        wait_ready(&mut sig_rx).await;

        cmd_tx
            .send(DriverCommand::Prompt {
                turn: 1,
                text: "[permission] write".to_string(),
            })
            .unwrap();

        let until_pending = collect_until(&mut sig_rx, |s| {
            matches!(s, DriverSignal::PermissionPending(_))
        })
        .await;
        let pending = until_pending
            .iter()
            .find_map(|s| match s {
                DriverSignal::PermissionPending(info) => Some(info.clone()),
                _ => None,
            })
            .expect("expected PermissionPending");
        assert_eq!(pending.title, "Write config.toml");
        assert_eq!(pending.tool_call_id.as_deref(), Some("perm-tool-1"));
        assert_eq!(pending.kind.as_deref(), Some("edit"));

        let (reply_tx, reply_rx) = oneshot::channel();
        cmd_tx
            .send(DriverCommand::AnswerPermission {
                request_id: pending.request_id.clone(),
                decision: PermissionDecision {
                    option_id: None,
                    allow: true,
                },
                reply: reply_tx,
            })
            .unwrap();
        reply_rx.await.unwrap().unwrap();

        let rest = collect_until(&mut sig_rx, |s| {
            matches!(s, DriverSignal::TurnCompleted { turn: 1 })
        })
        .await;
        assert!(rest.iter().any(|s| matches!(
            s,
            DriverSignal::Event {
                body: EventBody::PermissionAnswered { request_id, allow: true, by, .. },
                ..
            } if request_id == &pending.request_id && by == "caller"
        )));
        assert!(rest.iter().any(|s| matches!(
            s,
            DriverSignal::PermissionResolved { request_id } if request_id == &pending.request_id
        )));
        assert!(rest.iter().any(|s| matches!(
            s,
            DriverSignal::Event {
                body: EventBody::Message { text },
                ..
            } if text.contains("Permission granted.")
        )));

        close_and_join(&cmd_tx, &mut sig_rx, handle).await;
    }

    // 2. Manual with timeout -> auto-denies with by="timeout"
    {
        let (cmd_tx, mut sig_rx, handle) = start_driver(launch_cfg(PermissionPolicy::Manual, 1));
        wait_ready(&mut sig_rx).await;

        cmd_tx
            .send(DriverCommand::Prompt {
                turn: 1,
                text: "[permission] timeout".to_string(),
            })
            .unwrap();

        let signals = collect_until(&mut sig_rx, |s| {
            matches!(s, DriverSignal::TurnCompleted { turn: 1 })
        })
        .await;
        assert!(signals.iter().any(|s| matches!(
            s,
            DriverSignal::Event {
                body: EventBody::PermissionAnswered { allow: false, by, .. },
                ..
            } if by == "timeout"
        )));
        assert!(
            signals
                .iter()
                .any(|s| matches!(s, DriverSignal::PermissionResolved { .. }))
        );
        assert!(signals.iter().any(|s| matches!(
            s,
            DriverSignal::Event {
                body: EventBody::Message { text },
                ..
            } if text.contains("Permission denied.")
        )));

        close_and_join(&cmd_tx, &mut sig_rx, handle).await;
    }

    // 3. AutoApprove
    {
        let (cmd_tx, mut sig_rx, handle) =
            start_driver(launch_cfg(PermissionPolicy::AutoApprove, 0));
        wait_ready(&mut sig_rx).await;

        cmd_tx
            .send(DriverCommand::Prompt {
                turn: 1,
                text: "[permission] auto allow".to_string(),
            })
            .unwrap();
        let signals = collect_until(&mut sig_rx, |s| {
            matches!(s, DriverSignal::TurnCompleted { turn: 1 })
        })
        .await;
        assert!(signals.iter().any(|s| matches!(
            s,
            DriverSignal::Event {
                body: EventBody::PermissionAnswered { allow: true, .. },
                ..
            }
        )));
        assert!(signals.iter().any(|s| matches!(
            s,
            DriverSignal::Event {
                body: EventBody::Message { text },
                ..
            } if text.contains("Permission granted.")
        )));

        close_and_join(&cmd_tx, &mut sig_rx, handle).await;
    }

    // 4. AutoDeny
    {
        let (cmd_tx, mut sig_rx, handle) = start_driver(launch_cfg(PermissionPolicy::AutoDeny, 0));
        wait_ready(&mut sig_rx).await;

        cmd_tx
            .send(DriverCommand::Prompt {
                turn: 1,
                text: "[permission] auto deny".to_string(),
            })
            .unwrap();
        let signals = collect_until(&mut sig_rx, |s| {
            matches!(s, DriverSignal::TurnCompleted { turn: 1 })
        })
        .await;
        assert!(signals.iter().any(|s| matches!(
            s,
            DriverSignal::Event {
                body: EventBody::PermissionAnswered { allow: false, .. },
                ..
            }
        )));
        assert!(signals.iter().any(|s| matches!(
            s,
            DriverSignal::Event {
                body: EventBody::Message { text },
                ..
            } if text.contains("Permission denied.")
        )));

        close_and_join(&cmd_tx, &mut sig_rx, handle).await;
    }
}

#[tokio::test]
async fn cancel_interrupts_slow_turn_with_cancelled_stop_reason() {
    let (cmd_tx, mut sig_rx, handle) = start_driver(launch_cfg(PermissionPolicy::AutoApprove, 0));
    wait_ready(&mut sig_rx).await;

    cmd_tx
        .send(DriverCommand::Prompt {
            turn: 1,
            text: "[slow] long task".to_string(),
        })
        .unwrap();

    // Wait for at least one chunk before cancelling.
    collect_until(&mut sig_rx, |s| {
        matches!(
            s,
            DriverSignal::Event {
                body: EventBody::MessageDelta { .. },
                ..
            }
        )
    })
    .await;

    cmd_tx.send(DriverCommand::Cancel).unwrap();

    let rest = collect_until(&mut sig_rx, |s| {
        matches!(s, DriverSignal::TurnCompleted { turn: 1 })
    })
    .await;

    assert!(rest.iter().any(|s| matches!(
        s,
        DriverSignal::Event {
            turn: Some(1),
            body: EventBody::TurnFinished {
                stop_reason: StopReason::Cancelled,
                ..
            },
            ..
        }
    )));

    close_and_join(&cmd_tx, &mut sig_rx, handle).await;
}

#[tokio::test]
async fn crash_emits_exited_error_with_stderr_context() {
    let (cmd_tx, mut sig_rx, handle) = start_driver(launch_cfg(PermissionPolicy::AutoApprove, 0));
    wait_ready(&mut sig_rx).await;

    cmd_tx
        .send(DriverCommand::Prompt {
            turn: 1,
            text: "[crash] now".to_string(),
        })
        .unwrap();

    let signals = collect_until(&mut sig_rx, |s| matches!(s, DriverSignal::Exited { .. })).await;

    let exited = signals.iter().find_map(|s| match s {
        DriverSignal::Exited { reason, is_error } => Some((reason.clone(), *is_error)),
        _ => None,
    });
    let (reason, is_error) = exited.expect("expected Exited signal");
    assert!(
        is_error,
        "expected is_error=true on crash, got reason={reason}"
    );
    assert!(
        reason.contains("simulated fatal crash triggered"),
        "expected stderr context in reason, got: {reason}"
    );

    let res = tokio::time::timeout(TEST_TIMEOUT, handle)
        .await
        .expect("driver task timed out after crash")
        .expect("driver task panicked");
    assert!(res.is_err(), "expected Err on crash, got {res:?}");
}
