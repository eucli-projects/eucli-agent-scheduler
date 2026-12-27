//! Internal actor runtime driving session state transitions and SQLite event emission.

use std::collections::VecDeque;
use std::time::Duration;

use tokio::sync::{broadcast, mpsc, oneshot};
use tokio::time::Instant;

use crate::driver::{DriverCommand, DriverError, DriverSignal, PermissionDecision};
use crate::event::{Event, EventBody, ProgressSnapshot, SessionState};
use crate::store::{SessionRecord, Store};

use super::{PromptEnqueueResult, SessionDetail, SessionError};

#[derive(Debug)]
struct QueuedPrompt {
    turn: u64,
    text: String,
}

pub(super) enum ActorCommand {
    GetDetail {
        reply: oneshot::Sender<SessionDetail>,
    },
    Prompt {
        text: String,
        allow_queue: bool,
        reply: oneshot::Sender<Result<PromptEnqueueResult, SessionError>>,
    },
    Cancel {
        reply: oneshot::Sender<Result<(), SessionError>>,
    },
    AnswerPermission {
        request_id: String,
        decision: PermissionDecision,
        reply: oneshot::Sender<Result<oneshot::Receiver<Result<(), DriverError>>, SessionError>>,
    },
    Stop {
        reason: String,
        reply: oneshot::Sender<Result<(), SessionError>>,
    },
    Subscribe {
        reply: oneshot::Sender<broadcast::Receiver<Event>>,
    },
}

pub struct SessionActor {
    record: SessionRecord,
    snapshot: ProgressSnapshot,
    store: Store,
    driver_cmd_tx: mpsc::UnboundedSender<DriverCommand>,
    events_tx: broadcast::Sender<Event>,
    next_turn: u64,
    running_turn: Option<u64>,
    queue: VecDeque<QueuedPrompt>,
    idle_ttl_secs: u64,
    stop_reason: Option<String>,
    closing_replies: Vec<oneshot::Sender<Result<(), SessionError>>>,
    terminated: bool,
    ready_received: bool,
}

impl SessionActor {
    pub(super) fn new(
        record: SessionRecord,
        store: Store,
        driver_cmd_tx: mpsc::UnboundedSender<DriverCommand>,
        events_tx: broadcast::Sender<Event>,
        idle_ttl_secs: u64,
    ) -> Self {
        let mut snapshot = ProgressSnapshot::default();
        snapshot.state = record.state;
        snapshot.last_seq = record.last_seq;
        snapshot.current_turn = record.current_turn;
        let next_turn = record.current_turn.unwrap_or(0).saturating_add(1);
        Self {
            record,
            snapshot,
            store,
            driver_cmd_tx,
            events_tx,
            next_turn,
            running_turn: None,
            queue: VecDeque::new(),
            idle_ttl_secs,
            stop_reason: None,
            closing_replies: Vec::new(),
            terminated: false,
            ready_received: false,
        }
    }

    fn is_idle_for_ttl(&self) -> bool {
        self.idle_ttl_secs > 0
            && self.record.state == SessionState::Idle
            && self.queue.is_empty()
            && self.running_turn.is_none()
            && self.snapshot.pending_permissions.is_empty()
            && self.stop_reason.is_none()
            && !self.terminated
    }

    pub(super) async fn run(
        mut self,
        mut cmd_rx: mpsc::UnboundedReceiver<ActorCommand>,
        mut driver_sig_rx: mpsc::UnboundedReceiver<DriverSignal>,
        mut driver_task: tokio::task::JoinHandle<Result<(), DriverError>>,
    ) {
        let far_future = Instant::now() + Duration::from_secs(365 * 24 * 3600);
        let idle_sleep = tokio::time::sleep_until(far_future);
        tokio::pin!(idle_sleep);
        let mut idle_armed = false;

        loop {
            let should_arm = self.is_idle_for_ttl();
            if should_arm && !idle_armed {
                idle_sleep
                    .as_mut()
                    .reset(Instant::now() + Duration::from_secs(self.idle_ttl_secs));
                idle_armed = true;
            } else if !should_arm && idle_armed {
                idle_armed = false;
            }

            tokio::select! {
                cmd = cmd_rx.recv() => {
                    self.handle_cmd_recv(cmd);
                }
                sig = driver_sig_rx.recv() => {
                    if self.handle_signal_recv(sig) {
                        break;
                    }
                }
                result = &mut driver_task => {
                    self.drain_pending_signals(&mut driver_sig_rx);
                    self.finish_from_driver_result(result);
                    break;
                }
                () = &mut idle_sleep, if idle_armed => {
                    idle_armed = false;
                    self.initiate_stop("idle ttl expired".to_string());
                }
            }
        }

        self.await_driver_shutdown(&mut driver_sig_rx, driver_task)
            .await;
        self.drain_remaining_commands(&mut cmd_rx);
    }

    fn handle_cmd_recv(&mut self, cmd: Option<ActorCommand>) {
        match cmd {
            Some(cmd) => self.on_command(cmd),
            None => {
                // All SessionHandles dropped; shut down driver if still running.
                if !self.terminated && self.stop_reason.is_none() {
                    self.initiate_stop("all handles dropped".to_string());
                }
            }
        }
    }

    fn handle_signal_recv(&mut self, sig: Option<DriverSignal>) -> bool {
        match sig {
            Some(sig) => {
                self.on_signal(sig);
                self.terminated
            }
            None => true,
        }
    }

    fn drain_pending_signals(&mut self, driver_sig_rx: &mut mpsc::UnboundedReceiver<DriverSignal>) {
        while let Ok(sig) = driver_sig_rx.try_recv() {
            self.on_signal(sig);
        }
    }

    fn finish_from_driver_result(
        &mut self,
        result: Result<Result<(), DriverError>, tokio::task::JoinError>,
    ) {
        if self.terminated {
            return;
        }
        let (reason, is_error) = match result {
            Ok(Ok(())) => ("driver exited".to_string(), false),
            Ok(Err(err)) => (err.to_string(), true),
            Err(join_err) => (format!("driver task failed: {join_err}"), true),
        };
        self.finish_session(reason, is_error);
    }

    async fn await_driver_shutdown(
        &mut self,
        driver_sig_rx: &mut mpsc::UnboundedReceiver<DriverSignal>,
        mut driver_task: tokio::task::JoinHandle<Result<(), DriverError>>,
    ) {
        // If we broke out on `DriverSignal::Exited`, await driver_task briefly if it hasn't completed.
        if self.terminated {
            self.drain_pending_signals(driver_sig_rx);
            if !driver_task.is_finished() {
                let _ = tokio::time::timeout(Duration::from_secs(2), &mut driver_task).await;
            }
            return;
        }
        let result = driver_task.await;
        self.drain_pending_signals(driver_sig_rx);
        self.finish_from_driver_result(result);
    }

    fn drain_remaining_commands(&self, cmd_rx: &mut mpsc::UnboundedReceiver<ActorCommand>) {
        while let Ok(cmd) = cmd_rx.try_recv() {
            let ended_err =
                || SessionError::InvalidState(format!("session '{}' has ended", self.record.id));
            match cmd {
                ActorCommand::GetDetail { reply } => {
                    let _ = reply.send(self.detail());
                }
                ActorCommand::Prompt { reply, .. } => {
                    let _ = reply.send(Err(ended_err()));
                }
                ActorCommand::Cancel { reply } => {
                    let _ = reply.send(Err(ended_err()));
                }
                ActorCommand::AnswerPermission { reply, .. } => {
                    let _ = reply.send(Err(ended_err()));
                }
                ActorCommand::Stop { reply, .. } => {
                    let _ = reply.send(Ok(()));
                }
                ActorCommand::Subscribe { reply } => {
                    let _ = reply.send(self.events_tx.subscribe());
                }
            }
        }
    }

    fn detail(&self) -> SessionDetail {
        SessionDetail {
            record: self.record.clone(),
            snapshot: self.snapshot.clone(),
            queued_prompts: self.queue.len(),
        }
    }

    fn on_command(&mut self, cmd: ActorCommand) {
        match cmd {
            ActorCommand::GetDetail { reply } => {
                let _ = reply.send(self.detail());
            }
            ActorCommand::Prompt {
                text,
                allow_queue,
                reply,
            } => {
                let res = self.handle_prompt(text, allow_queue);
                let _ = reply.send(res);
            }
            ActorCommand::Cancel { reply } => {
                if self.terminated || self.stop_reason.is_some() || self.record.state.is_terminal()
                {
                    let _ = reply.send(Err(SessionError::InvalidState(format!(
                        "session '{}' is in state '{}'",
                        self.record.id, self.record.state
                    ))));
                    return;
                }
                self.queue.clear();
                let _ = self.driver_cmd_tx.send(DriverCommand::Cancel);
                let _ = reply.send(Ok(()));
            }
            ActorCommand::AnswerPermission {
                request_id,
                decision,
                reply,
            } => {
                if self.terminated || self.stop_reason.is_some() || self.record.state.is_terminal()
                {
                    let _ = reply.send(Err(SessionError::InvalidState(format!(
                        "session '{}' is in state '{}'",
                        self.record.id, self.record.state
                    ))));
                    return;
                }
                if !self
                    .snapshot
                    .pending_permissions
                    .iter()
                    .any(|p| p.request_id == request_id)
                {
                    let _ = reply.send(Err(SessionError::PermissionNotFound(request_id)));
                    return;
                }
                let (driver_tx, driver_rx) = oneshot::channel();
                if self
                    .driver_cmd_tx
                    .send(DriverCommand::AnswerPermission {
                        request_id,
                        decision,
                        reply: driver_tx,
                    })
                    .is_err()
                {
                    let _ = reply.send(Err(SessionError::Driver(DriverError::Closed)));
                    return;
                }
                let _ = reply.send(Ok(driver_rx));
            }
            ActorCommand::Stop { reason, reply } => {
                if self.terminated {
                    let _ = reply.send(Ok(()));
                    return;
                }
                self.closing_replies.push(reply);
                self.initiate_stop(reason);
            }
            ActorCommand::Subscribe { reply } => {
                let _ = reply.send(self.events_tx.subscribe());
            }
        }
    }

    fn handle_prompt(
        &mut self,
        text: String,
        allow_queue: bool,
    ) -> Result<PromptEnqueueResult, SessionError> {
        if self.terminated || self.stop_reason.is_some() || self.record.state.is_terminal() {
            return Err(SessionError::InvalidState(format!(
                "session '{}' is in state '{}' and cannot accept prompts",
                self.record.id, self.record.state
            )));
        }

        let can_run_now = self.record.state == SessionState::Idle
            && self.running_turn.is_none()
            && self.queue.is_empty();

        if !can_run_now && !allow_queue {
            return Err(SessionError::Busy(format!(
                "session '{}' is currently '{}' and queueing is disabled",
                self.record.id, self.record.state
            )));
        }

        let turn = self.next_turn;
        self.next_turn = self.next_turn.saturating_add(1);

        if can_run_now {
            self.start_turn(turn, text)?;
            Ok(PromptEnqueueResult {
                turn,
                queued: false,
                position: 0,
            })
        } else {
            self.queue.push_back(QueuedPrompt { turn, text });
            Ok(PromptEnqueueResult {
                turn,
                queued: true,
                position: self.queue.len(),
            })
        }
    }

    fn start_turn(&mut self, turn: u64, text: String) -> Result<(), SessionError> {
        self.running_turn = Some(turn);
        self.record.state = SessionState::Running;
        self.record.current_turn = Some(turn);
        self.snapshot.state = SessionState::Running;
        self.snapshot.current_turn = Some(turn);
        self.sync_store_state();

        if self
            .driver_cmd_tx
            .send(DriverCommand::Prompt { turn, text })
            .is_err()
        {
            return Err(SessionError::Driver(DriverError::Closed));
        }
        Ok(())
    }

    fn dispatch_next_if_ready(&mut self) {
        if self.terminated || self.stop_reason.is_some() || self.running_turn.is_some() {
            return;
        }
        if !self.ready_received && self.record.state == SessionState::Starting {
            return;
        }
        if !self.snapshot.pending_permissions.is_empty() {
            return;
        }
        if let Some(next) = self.queue.pop_front() {
            if let Err(err) = self.start_turn(next.turn, next.text) {
                tracing::warn!(session_id = %self.record.id, error = %err, "failed to dispatch queued prompt");
            }
        } else if self.record.state != SessionState::Idle {
            self.record.state = SessionState::Idle;
            self.snapshot.state = SessionState::Idle;
            self.sync_store_state();
        }
    }

    fn initiate_stop(&mut self, reason: String) {
        if self.terminated {
            return;
        }
        if self.stop_reason.is_none() {
            self.stop_reason = Some(reason);
        }
        self.queue.clear();
        if !self.record.state.is_terminal() && self.record.state != SessionState::Stopping {
            self.record.state = SessionState::Stopping;
            self.snapshot.state = SessionState::Stopping;
            self.sync_store_state();
        }
        let _ = self.driver_cmd_tx.send(DriverCommand::Close);
    }

    fn on_signal(&mut self, sig: DriverSignal) {
        if self.terminated {
            return;
        }
        match sig {
            DriverSignal::Ready {
                agent_session_id,
                pid,
                adapter,
            } => {
                if self.stop_reason.is_some() || self.record.state.is_terminal() {
                    return;
                }
                self.ready_received = true;
                if agent_session_id.is_some() {
                    self.record.agent_session_id = agent_session_id.clone();
                }
                if pid.is_some() {
                    self.record.pid = pid;
                }
                self.record.state = SessionState::Idle;
                self.snapshot.state = SessionState::Idle;
                self.sync_store_state();

                self.emit_event(
                    None,
                    EventBody::SessionStarted {
                        agent: self.record.agent.clone(),
                        cwd: self.record.cwd.clone(),
                        agent_session_id,
                        adapter,
                        pid,
                    },
                    None,
                );

                self.dispatch_next_if_ready();
            }
            DriverSignal::Event { turn, body, raw } => {
                self.handle_driver_event(turn, body, raw);
            }
            DriverSignal::PermissionPending(info) => {
                if self.stop_reason.is_some() || self.record.state.is_terminal() {
                    return;
                }
                if let Some(existing) = self
                    .snapshot
                    .pending_permissions
                    .iter_mut()
                    .find(|p| p.request_id == info.request_id)
                {
                    *existing = info;
                } else {
                    self.snapshot.pending_permissions.push(info);
                }
                self.snapshot.state = SessionState::WaitingPermission;
                self.record.state = SessionState::WaitingPermission;
                self.sync_store_state();
            }
            DriverSignal::PermissionResolved { request_id } => {
                self.snapshot
                    .pending_permissions
                    .retain(|p| p.request_id != request_id);
                if self.stop_reason.is_some() || self.record.state.is_terminal() {
                    return;
                }
                if self.snapshot.pending_permissions.is_empty()
                    && self.record.state == SessionState::WaitingPermission
                {
                    let next_state = if self.running_turn.is_some() {
                        SessionState::Running
                    } else {
                        SessionState::Idle
                    };
                    self.record.state = next_state;
                    self.snapshot.state = next_state;
                    self.sync_store_state();
                }
            }
            DriverSignal::TurnCompleted { turn } => {
                if self.running_turn == Some(turn) {
                    self.running_turn = None;
                    self.dispatch_next_if_ready();
                }
            }
            DriverSignal::Exited { reason, is_error } => {
                self.finish_session(reason, is_error);
            }
        }
    }

    fn handle_driver_event(
        &mut self,
        turn: Option<u64>,
        body: EventBody,
        raw: Option<serde_json::Value>,
    ) {
        let Some(ev) = self.emit_event(turn, body, raw) else {
            return;
        };

        if self.stop_reason.is_some() || self.record.state.is_terminal() {
            return;
        }

        match &ev.body {
            EventBody::TurnStarted { .. } => {
                if let Some(t) = ev.turn {
                    self.running_turn = Some(t);
                    self.record.current_turn = Some(t);
                }
                self.record.state = SessionState::Running;
                self.record.last_error = None;
                self.sync_store_state();
            }
            EventBody::PermissionRequested { .. } => {
                self.record.state = SessionState::WaitingPermission;
                self.sync_store_state();
            }
            EventBody::PermissionAnswered { .. } => {
                if self.snapshot.pending_permissions.is_empty()
                    && self.record.state == SessionState::WaitingPermission
                {
                    let next_state = if self.running_turn.is_some() {
                        SessionState::Running
                    } else {
                        SessionState::Idle
                    };
                    self.record.state = next_state;
                    self.snapshot.state = next_state;
                    self.sync_store_state();
                }
            }
            EventBody::TurnFinished { .. } => {
                if self.queue.is_empty() && self.snapshot.pending_permissions.is_empty() {
                    self.running_turn = None;
                    self.record.state = SessionState::Idle;
                    self.snapshot.state = SessionState::Idle;
                    self.sync_store_state();
                } else {
                    // Keep state Running while queued prompts wait for TurnCompleted.
                    self.record.state = SessionState::Running;
                    self.snapshot.state = SessionState::Running;
                }
            }
            EventBody::TurnFailed { error, .. } => {
                self.record.last_error = Some(error.clone());
                if self.queue.is_empty() && self.snapshot.pending_permissions.is_empty() {
                    self.running_turn = None;
                    self.record.state = SessionState::Idle;
                    self.snapshot.state = SessionState::Idle;
                    self.sync_store_state();
                } else {
                    self.record.state = SessionState::Running;
                    self.snapshot.state = SessionState::Running;
                }
            }
            EventBody::SessionStarted { .. } => {
                self.ready_received = true;
                if self.running_turn.is_none() {
                    self.record.state = SessionState::Idle;
                    self.sync_store_state();
                }
            }
            _ => {}
        }
    }

    fn finish_session(&mut self, reason: String, is_error: bool) {
        if self.terminated {
            return;
        }
        self.terminated = true;
        self.queue.clear();
        self.running_turn = None;
        self.record.pid = None;

        let effective_reason = if !is_error {
            self.stop_reason.take().unwrap_or(reason)
        } else {
            self.stop_reason = None;
            reason
        };

        if is_error {
            self.record.state = SessionState::Error;
            self.record.last_error = Some(effective_reason.clone());
            self.emit_event(
                self.record.current_turn,
                EventBody::SessionError {
                    error: effective_reason,
                },
                None,
            );
            self.snapshot.state = SessionState::Error;
        } else {
            self.record.state = SessionState::Stopped;
            self.emit_event(
                self.record.current_turn,
                EventBody::SessionStopped {
                    reason: effective_reason,
                },
                None,
            );
            self.snapshot.state = SessionState::Stopped;
        }

        self.sync_store_state();

        for reply in self.closing_replies.drain(..) {
            let _ = reply.send(Ok(()));
        }
    }

    fn emit_event(
        &mut self,
        turn: Option<u64>,
        body: EventBody,
        raw: Option<serde_json::Value>,
    ) -> Option<Event> {
        match self.store.append_event(&self.record.id, turn, body, raw) {
            Ok(ev) => {
                self.record.last_seq = ev.seq;
                self.record.updated_at = ev.ts.clone();
                self.record.last_activity_at = ev.ts.clone();
                self.snapshot.apply_event(&ev);
                let _ = self.events_tx.send(ev.clone());
                Some(ev)
            }
            Err(err) => {
                tracing::error!(session_id = %self.record.id, error = %err, "failed to append event");
                None
            }
        }
    }

    fn sync_store_state(&self) {
        if let Err(err) = self.store.update_session_state(
            &self.record.id,
            self.record.state,
            self.record.current_turn,
            self.record.pid,
            self.record.agent_session_id.as_deref(),
            self.record.last_error.as_deref(),
        ) {
            tracing::error!(session_id = %self.record.id, error = %err, "failed to sync session state");
        }
    }
}
