use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

use tokio::sync::{broadcast, watch};

use crate::event::{EventBody, PromptInputBlock, StopReason, now_rfc3339};
use crate::manager::{CreateSessionParams, SessionManager};
use crate::store::{NodeRunUpdate, Store};

use super::model::{
    AgentNodeSpec, ProgramNodeSpec, WorkflowNode, WorkflowNodeKind, WorkflowNodeStatus,
    WorkflowRunEvent, WorkflowRunEventBody,
};
use super::placeholder::{normalize_allowlist_entry, render_single_pass};
use super::program_runner::{
    OutputChunkCallback, ProgramOutcome, ProgramRunRequest, run_program_node,
};

#[derive(Debug, Clone)]
pub(super) enum NodeExecOutcome {
    Completed {
        session_id: Option<String>,
        exit_code: Option<i32>,
        output_text: String,
        stderr_text: Option<String>,
    },
    Failed {
        session_id: Option<String>,
        exit_code: Option<i32>,
        output_text: Option<String>,
        stderr_text: Option<String>,
        error: String,
    },
    Cancelled {
        session_id: Option<String>,
        output_text: Option<String>,
        stderr_text: Option<String>,
    },
}

#[derive(Clone)]
pub(super) struct NodeExecContext {
    pub run_id: String,
    pub owner_key_id: Option<String>,
    pub workflow_allowlist: Vec<String>,
    pub placeholders: BTreeMap<String, String>,
    pub store: Store,
    pub session_manager: SessionManager,
    pub events_tx: broadcast::Sender<WorkflowRunEvent>,
}

impl NodeExecContext {
    pub(super) fn emit_event(&self, body: WorkflowRunEventBody) {
        match self.store.append_workflow_run_event(&self.run_id, body) {
            Ok(ev) => {
                let _ = self.events_tx.send(ev);
            }
            Err(err) => {
                tracing::warn!(run_id = %self.run_id, error = %err, "failed to persist workflow run event");
            }
        }
    }

    fn effective_allowlist(&self, node: &WorkflowNode) -> HashSet<String> {
        self.workflow_allowlist
            .iter()
            .chain(node.literal_placeholder_allowlist.iter())
            .filter_map(|entry| normalize_allowlist_entry(entry).ok())
            .collect()
    }
}

pub(super) async fn execute_node(
    ctx: NodeExecContext,
    node: WorkflowNode,
    cancel_rx: watch::Receiver<bool>,
) -> NodeExecOutcome {
    let allowlist = ctx.effective_allowlist(&node);
    match &node.kind {
        WorkflowNodeKind::Agent(spec) => {
            execute_agent_node(ctx, &node.id, spec, &allowlist, cancel_rx).await
        }
        WorkflowNodeKind::Program(spec) => {
            execute_program_node(ctx, &node.id, spec, &allowlist, cancel_rx).await
        }
    }
}

fn render_agent_blocks(
    spec: &AgentNodeSpec,
    placeholders: &BTreeMap<String, String>,
    allowlist: &HashSet<String>,
) -> Result<Vec<PromptInputBlock>, String> {
    let rendered_prompt = render_single_pass(&spec.prompt, placeholders, allowlist)?;
    let mut blocks = Vec::new();
    if !rendered_prompt.trim().is_empty() {
        blocks.push(PromptInputBlock::Text {
            text: rendered_prompt,
        });
    }
    if let Some(raw_blocks) = &spec.blocks {
        for block in raw_blocks {
            match block {
                PromptInputBlock::Text { text } => {
                    let rendered = render_single_pass(text, placeholders, allowlist)?;
                    if !rendered.trim().is_empty() {
                        blocks.push(PromptInputBlock::Text { text: rendered });
                    }
                }
                other => blocks.push(other.clone()),
            }
        }
    }
    if blocks.is_empty() {
        return Err(
            "rendered agent input is empty after placeholder substitution; refusing to start agent with empty input".to_string(),
        );
    }
    Ok(blocks)
}

async fn execute_agent_node(
    ctx: NodeExecContext,
    node_id: &str,
    spec: &AgentNodeSpec,
    allowlist: &HashSet<String>,
    mut cancel_rx: watch::Receiver<bool>,
) -> NodeExecOutcome {
    if *cancel_rx.borrow() {
        return NodeExecOutcome::Cancelled {
            session_id: None,
            output_text: None,
            stderr_text: None,
        };
    }

    let blocks = match render_agent_blocks(spec, &ctx.placeholders, allowlist) {
        Ok(b) => b,
        Err(error) => {
            return NodeExecOutcome::Failed {
                session_id: None,
                exit_code: None,
                output_text: None,
                stderr_text: None,
                error,
            };
        }
    };

    let params = CreateSessionParams {
        plugin_id: spec.plugin_id.clone(),
        cwd: spec.cwd.clone(),
        options: spec.options.clone(),
        model: None,
        effort: None,
        mode: None,
        permission_policy: spec.permission_policy,
        idle_ttl_secs: None,
        env: spec.env.clone(),
    };
    let detail = match ctx
        .session_manager
        .create_session_for_owner(params, ctx.owner_key_id.clone())
        .await
    {
        Ok(d) => d,
        Err(err) => {
            return NodeExecOutcome::Failed {
                session_id: None,
                exit_code: None,
                output_text: None,
                stderr_text: None,
                error: format!("failed to start agent session: {err}"),
            };
        }
    };
    let session_id = detail.record.id;
    let started_at = now_rfc3339();
    let _ = ctx.store.update_workflow_node_run(
        &ctx.run_id,
        node_id,
        &NodeRunUpdate {
            status: Some(WorkflowNodeStatus::Running),
            session_id: Some(session_id.clone()),
            started_at: Some(started_at),
            ..NodeRunUpdate::default()
        },
    );
    ctx.emit_event(WorkflowRunEventBody::NodeStarted {
        node_id: node_id.to_string(),
        node_kind: "agent".to_string(),
        session_id: Some(session_id.clone()),
    });

    if *cancel_rx.borrow() {
        let _ = ctx.session_manager.delete_session(&session_id, false).await;
        return NodeExecOutcome::Cancelled {
            session_id: Some(session_id),
            output_text: None,
            stderr_text: None,
        };
    }

    let mut sub = match ctx.session_manager.subscribe_events(&session_id, 0).await {
        Ok(s) => s,
        Err(err) => {
            let _ = ctx.session_manager.delete_session(&session_id, false).await;
            return NodeExecOutcome::Failed {
                session_id: Some(session_id),
                exit_code: None,
                output_text: None,
                stderr_text: None,
                error: format!("failed to subscribe to agent session events: {err}"),
            };
        }
    };

    let enqueued = match ctx
        .session_manager
        .send_prompt(&session_id, blocks, true)
        .await
    {
        Ok(res) => res,
        Err(err) => {
            let _ = ctx.session_manager.delete_session(&session_id, false).await;
            return NodeExecOutcome::Failed {
                session_id: Some(session_id),
                exit_code: None,
                output_text: None,
                stderr_text: None,
                error: format!("failed to dispatch agent prompt: {err}"),
            };
        }
    };

    let outcome = drive_agent_session_turn(
        &ctx,
        node_id,
        &session_id,
        enqueued.turn,
        &mut sub,
        &mut cancel_rx,
    )
    .await;

    if matches!(outcome, NodeExecOutcome::Cancelled { .. }) {
        let _ = ctx.session_manager.cancel_session(&session_id).await;
    }
    let _ = ctx.session_manager.delete_session(&session_id, false).await;
    outcome
}

struct AgentTurnTracker {
    current_status: WorkflowNodeStatus,
    pending_permissions: HashSet<String>,
    pending_elicitation: Option<String>,
    saw_delta: bool,
    reply_text: String,
}

impl AgentTurnTracker {
    fn new() -> Self {
        Self {
            current_status: WorkflowNodeStatus::Running,
            pending_permissions: HashSet::new(),
            pending_elicitation: None,
            saw_delta: false,
            reply_text: String::new(),
        }
    }

    fn desired_status(&self) -> WorkflowNodeStatus {
        if !self.pending_permissions.is_empty() {
            WorkflowNodeStatus::WaitingPermission
        } else if self.pending_elicitation.is_some() {
            WorkflowNodeStatus::WaitingInput
        } else {
            WorkflowNodeStatus::Running
        }
    }

    fn sync_status(&mut self, ctx: &NodeExecContext, node_id: &str, session_id: &str) {
        let next = self.desired_status();
        if next == self.current_status {
            return;
        }
        self.current_status = next;
        let _ = ctx.store.update_workflow_node_run(
            &ctx.run_id,
            node_id,
            &NodeRunUpdate {
                status: Some(next),
                ..NodeRunUpdate::default()
            },
        );
        ctx.emit_event(WorkflowRunEventBody::NodeStatusChanged {
            node_id: node_id.to_string(),
            status: next,
            session_id: Some(session_id.to_string()),
        });
    }
}

async fn drive_agent_session_turn(
    ctx: &NodeExecContext,
    node_id: &str,
    session_id: &str,
    turn: u64,
    sub: &mut crate::session::SessionSubscription,
    cancel_rx: &mut watch::Receiver<bool>,
) -> NodeExecOutcome {
    let mut tracker = AgentTurnTracker::new();
    loop {
        let next_item = tokio::select! {
            biased;
            _ = wait_cancelled(cancel_rx) => {
                return NodeExecOutcome::Cancelled {
                    session_id: Some(session_id.to_string()),
                    output_text: (!tracker.reply_text.is_empty()).then_some(tracker.reply_text),
                    stderr_text: None,
                };
            }
            item = sub.recv() => item,
        };
        let Some(ev_res) = next_item else {
            return NodeExecOutcome::Failed {
                session_id: Some(session_id.to_string()),
                exit_code: None,
                output_text: (!tracker.reply_text.is_empty()).then_some(tracker.reply_text),
                stderr_text: None,
                error: "agent event stream closed before turn finished".to_string(),
            };
        };
        let ev = match ev_res {
            Ok(ev) => ev,
            Err(err) => {
                return NodeExecOutcome::Failed {
                    session_id: Some(session_id.to_string()),
                    exit_code: None,
                    output_text: (!tracker.reply_text.is_empty()).then_some(tracker.reply_text),
                    stderr_text: None,
                    error: format!("agent event stream error: {err}"),
                };
            }
        };
        if let Some(outcome) = apply_agent_event(ctx, node_id, session_id, turn, &ev, &mut tracker)
        {
            return outcome;
        }
    }
}

fn apply_agent_event(
    ctx: &NodeExecContext,
    node_id: &str,
    session_id: &str,
    turn: u64,
    ev: &crate::event::Event,
    tracker: &mut AgentTurnTracker,
) -> Option<NodeExecOutcome> {
    let same_turn = ev.turn.is_none() || ev.turn == Some(turn);
    match &ev.body {
        EventBody::MessageDelta { text } if same_turn => {
            tracker.saw_delta = true;
            tracker.reply_text.push_str(text);
        }
        EventBody::Message { text } if same_turn && !tracker.saw_delta => {
            tracker.reply_text.push_str(text);
        }
        EventBody::PermissionRequested {
            request_id, title, ..
        } => {
            tracker.pending_permissions.insert(request_id.clone());
            tracker.sync_status(ctx, node_id, session_id);
            ctx.emit_event(WorkflowRunEventBody::NodeWaitingPermission {
                node_id: node_id.to_string(),
                session_id: session_id.to_string(),
                request_id: request_id.clone(),
                title: title.clone(),
            });
        }
        EventBody::PermissionAnswered { request_id, .. } => {
            tracker.pending_permissions.remove(request_id);
            tracker.sync_status(ctx, node_id, session_id);
        }
        EventBody::ElicitationPending {
            request_id, title, ..
        } => {
            tracker.pending_elicitation = Some(request_id.clone());
            tracker.sync_status(ctx, node_id, session_id);
            ctx.emit_event(WorkflowRunEventBody::NodeWaitingInput {
                node_id: node_id.to_string(),
                session_id: session_id.to_string(),
                request_id: request_id.clone(),
                title: title.clone(),
            });
        }
        EventBody::ElicitationResolved { request_id, .. } => {
            if tracker.pending_elicitation.as_deref() == Some(request_id.as_str()) {
                tracker.pending_elicitation = None;
            }
            tracker.sync_status(ctx, node_id, session_id);
        }
        EventBody::TurnFinished { stop_reason, .. } if same_turn => {
            if *stop_reason == StopReason::Cancelled {
                return Some(NodeExecOutcome::Failed {
                    session_id: Some(session_id.to_string()),
                    exit_code: None,
                    output_text: (!tracker.reply_text.is_empty())
                        .then_some(tracker.reply_text.clone()),
                    stderr_text: None,
                    error: "agent turn was cancelled".to_string(),
                });
            }
            return Some(NodeExecOutcome::Completed {
                session_id: Some(session_id.to_string()),
                exit_code: None,
                output_text: tracker.reply_text.clone(),
                stderr_text: None,
            });
        }
        EventBody::TurnFailed { error, .. } if same_turn => {
            return Some(NodeExecOutcome::Failed {
                session_id: Some(session_id.to_string()),
                exit_code: None,
                output_text: (!tracker.reply_text.is_empty()).then_some(tracker.reply_text.clone()),
                stderr_text: None,
                error: error.clone(),
            });
        }
        EventBody::SessionError { error } => {
            return Some(NodeExecOutcome::Failed {
                session_id: Some(session_id.to_string()),
                exit_code: None,
                output_text: (!tracker.reply_text.is_empty()).then_some(tracker.reply_text.clone()),
                stderr_text: None,
                error: error.clone(),
            });
        }
        EventBody::SessionStopped { reason } => {
            return Some(NodeExecOutcome::Failed {
                session_id: Some(session_id.to_string()),
                exit_code: None,
                output_text: (!tracker.reply_text.is_empty()).then_some(tracker.reply_text.clone()),
                stderr_text: None,
                error: format!("agent session stopped unexpectedly: {reason}"),
            });
        }
        _ => {}
    }
    None
}

fn render_program_request(
    spec: &ProgramNodeSpec,
    placeholders: &BTreeMap<String, String>,
    allowlist: &HashSet<String>,
) -> Result<ProgramRunRequest, String> {
    let mut args = Vec::with_capacity(spec.args.len());
    for arg in &spec.args {
        args.push(render_single_pass(arg, placeholders, allowlist)?);
    }
    let stdin = spec
        .stdin
        .as_deref()
        .map(|s| render_single_pass(s, placeholders, allowlist))
        .transpose()?;
    let mut env = BTreeMap::new();
    for (k, v) in &spec.env {
        env.insert(k.clone(), render_single_pass(v, placeholders, allowlist)?);
    }
    let abs_cwd = std::path::absolute(&spec.cwd).map_err(|err| {
        format!(
            "invalid program working directory '{}': {err}",
            spec.cwd.display()
        )
    })?;
    Ok(ProgramRunRequest {
        command: spec.command.clone(),
        args,
        cwd: abs_cwd,
        stdin,
        env,
    })
}

async fn execute_program_node(
    ctx: NodeExecContext,
    node_id: &str,
    spec: &ProgramNodeSpec,
    allowlist: &HashSet<String>,
    cancel_rx: watch::Receiver<bool>,
) -> NodeExecOutcome {
    let req = match render_program_request(spec, &ctx.placeholders, allowlist) {
        Ok(r) => r,
        Err(error) => {
            return NodeExecOutcome::Failed {
                session_id: None,
                exit_code: None,
                output_text: None,
                stderr_text: None,
                error,
            };
        }
    };

    let started_at = now_rfc3339();
    let _ = ctx.store.update_workflow_node_run(
        &ctx.run_id,
        node_id,
        &NodeRunUpdate {
            status: Some(WorkflowNodeStatus::Running),
            started_at: Some(started_at),
            ..NodeRunUpdate::default()
        },
    );
    ctx.emit_event(WorkflowRunEventBody::NodeStarted {
        node_id: node_id.to_string(),
        node_kind: "program".to_string(),
        session_id: None,
    });

    let emit_ctx = ctx.clone();
    let emit_node = node_id.to_string();
    let on_output: OutputChunkCallback = Arc::new(move |stream, chunk| {
        emit_ctx.emit_event(WorkflowRunEventBody::NodeOutput {
            node_id: emit_node.clone(),
            stream: stream.to_string(),
            chunk,
        });
    });

    match run_program_node(req, cancel_rx, on_output).await {
        ProgramOutcome::Completed {
            exit_code,
            stdout,
            stderr,
        } => NodeExecOutcome::Completed {
            session_id: None,
            exit_code: Some(exit_code),
            output_text: stdout,
            stderr_text: Some(stderr),
        },
        ProgramOutcome::Failed {
            exit_code,
            stdout,
            stderr,
            error,
        } => NodeExecOutcome::Failed {
            session_id: None,
            exit_code,
            output_text: Some(stdout),
            stderr_text: Some(stderr),
            error,
        },
        ProgramOutcome::Cancelled { stdout, stderr } => NodeExecOutcome::Cancelled {
            session_id: None,
            output_text: (!stdout.is_empty()).then_some(stdout),
            stderr_text: (!stderr.is_empty()).then_some(stderr),
        },
    }
}

async fn wait_cancelled(rx: &mut watch::Receiver<bool>) {
    while !*rx.borrow() {
        if rx.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}
