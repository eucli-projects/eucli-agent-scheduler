use std::collections::{BTreeMap, VecDeque};
use std::time::Duration;

use futures_util::FutureExt;
use futures_util::stream::{FuturesUnordered, StreamExt};
use serde_json::Value;
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio::time::Instant;

use crate::driver::{DriverCommand, DriverError, DriverSignal, PermissionDecision};
use crate::event::{
    ElicitationSubmission, Event, EventBody, OptionDescriptor, PendingElicitationInfo,
    PendingPermissionInfo, PermissionPolicy, ProgressSnapshot, SessionState,
};
use crate::store::{SessionRecord, Store};

use super::actor_types::{
    CompletedSteer, CompletedUpdate, ContentBlocks, PendingSteerFuture, PendingUpdateFuture,
    PreparedSteer, PreparedUpdate, QueuedPrompt, format_config_value,
};
use super::subscription::hydrate_resumed_state;
use super::{PromptEnqueueResult, SessionDetail, SessionError, SteerResult, summarize_blocks_text};

const DRIVER_EXIT_GRACE_TIMEOUT: Duration = Duration::from_secs(2);
const IDLE_TIMER_DISARMED_DURATION: Duration = Duration::from_secs(365 * 24 * 3600);

type DriverRpcReply<T> =
    oneshot::Sender<Result<oneshot::Receiver<Result<T, DriverError>>, SessionError>>;

enum ActorLifecycle {
    Starting {
        resume: bool,
    },
    Active,
    Stopping {
        reason: String,
        closing_replies: Vec<oneshot::Sender<Result<(), SessionError>>>,
    },
    Terminated,
}

pub(super) enum ActorCommand {
    GetDetail(oneshot::Sender<SessionDetail>),
    Prompt(
        ContentBlocks,
        bool,
        oneshot::Sender<Result<PromptEnqueueResult, SessionError>>,
    ),
    Steer(
        ContentBlocks,
        oneshot::Sender<Result<SteerResult, SessionError>>,
    ),
    UpdateSession {
        options: BTreeMap<String, Value>,
        permission_policy: Option<PermissionPolicy>,
        reply: oneshot::Sender<Result<SessionDetail, SessionError>>,
    },
    Cancel(oneshot::Sender<Result<(), SessionError>>),
    AnswerPermission(String, PermissionDecision, DriverRpcReply<()>),
    AnswerElicitation(String, ElicitationSubmission, DriverRpcReply<()>),
    Stop(String, oneshot::Sender<Result<(), SessionError>>),
    Subscribe(oneshot::Sender<broadcast::Receiver<Event>>),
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
    lifecycle: ActorLifecycle,
}

impl SessionActor {
    pub(super) fn new(
        mut record: SessionRecord,
        resume: bool,
        store: Store,
        driver_cmd_tx: mpsc::UnboundedSender<DriverCommand>,
        events_tx: broadcast::Sender<Event>,
        idle_ttl_secs: u64,
    ) -> Self {
        let (snapshot, next_turn) = if resume {
            hydrate_resumed_state(&store, &mut record)
        } else {
            let mut snap = ProgressSnapshot::default();
            snap.state = record.state;
            snap.last_seq = record.last_seq;
            snap.current_turn = record.current_turn;
            (snap, record.current_turn.unwrap_or(0).saturating_add(1))
        };

        let actor = Self {
            record,
            snapshot,
            store,
            driver_cmd_tx,
            events_tx,
            next_turn,
            running_turn: None,
            queue: VecDeque::new(),
            idle_ttl_secs,
            lifecycle: ActorLifecycle::Starting { resume },
        };
        if resume {
            actor.sync_store_state();
        }
        actor
    }

    fn is_terminated(&self) -> bool {
        matches!(self.lifecycle, ActorLifecycle::Terminated)
    }

    fn is_closed_for_work(&self) -> bool {
        matches!(
            self.lifecycle,
            ActorLifecycle::Stopping { .. } | ActorLifecycle::Terminated
        ) || self.record.state.is_terminal()
    }

    fn is_pending_elicitation(&self, request_id: &str) -> bool {
        self.snapshot
            .pending_elicitation
            .as_ref()
            .is_some_and(|e| e.request_id == request_id)
    }

    fn ensure_accepting_commands(&self) -> Result<(), SessionError> {
        if self.is_closed_for_work() {
            return Err(SessionError::InvalidState(format!(
                "session '{}' is in state '{}'",
                self.record.id, self.record.state
            )));
        }
        Ok(())
    }

    fn set_state(&mut self, state: SessionState) {
        self.record.state = state;
        self.snapshot.state = state;
        self.sync_store_state();
    }

    fn is_idle_for_ttl(&self) -> bool {
        self.idle_ttl_secs > 0
            && matches!(self.lifecycle, ActorLifecycle::Active)
            && self.record.state == SessionState::Idle
            && self.queue.is_empty()
            && self.running_turn.is_none()
            && self.snapshot.pending_permissions.is_empty()
            && self.snapshot.pending_elicitation.is_none()
    }

    fn resume_if_wait_cleared(&mut self, waiting: SessionState) {
        let cleared = match waiting {
            SessionState::WaitingPermission => self.snapshot.pending_permissions.is_empty(),
            SessionState::WaitingInput => self.snapshot.pending_elicitation.is_none(),
            _ => false,
        };
        if !cleared || self.record.state != waiting {
            return;
        }
        let next = if !self.snapshot.pending_permissions.is_empty() {
            SessionState::WaitingPermission
        } else if self.snapshot.pending_elicitation.is_some() {
            SessionState::WaitingInput
        } else if self.running_turn.is_some() {
            SessionState::Running
        } else {
            SessionState::Idle
        };
        self.set_state(next);
    }

    fn send_driver_rpc<T>(
        &self,
        build: impl FnOnce(oneshot::Sender<Result<T, DriverError>>) -> DriverCommand,
    ) -> Result<oneshot::Receiver<Result<T, DriverError>>, SessionError> {
        let (tx, rx) = oneshot::channel();
        self.driver_cmd_tx
            .send(build(tx))
            .map_err(|_| SessionError::Driver(DriverError::Closed))?;
        Ok(rx)
    }

    pub(super) async fn run(
        mut self,
        mut cmd_rx: mpsc::UnboundedReceiver<ActorCommand>,
        mut driver_sig_rx: mpsc::UnboundedReceiver<DriverSignal>,
        mut driver_task: tokio::task::JoinHandle<Result<(), DriverError>>,
    ) {
        let idle_sleep = tokio::time::sleep_until(Instant::now() + IDLE_TIMER_DISARMED_DURATION);
        tokio::pin!(idle_sleep);
        let mut idle_armed = false;
        let mut pending_steers: FuturesUnordered<PendingSteerFuture> = FuturesUnordered::new();
        let mut pending_updates: FuturesUnordered<PendingUpdateFuture> = FuturesUnordered::new();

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
                cmd = cmd_rx.recv() => match cmd {
                    Some(cmd) => self.on_command(cmd, &mut pending_steers, &mut pending_updates),
                    None => self.begin_stop("all handles dropped".to_string(), None),
                },
                sig = driver_sig_rx.recv() => match sig {
                    Some(sig) => {
                        self.on_signal(sig);
                        if self.is_terminated() {
                            break;
                        }
                    }
                    None => break,
                },
                Some(completed) = pending_steers.next(), if !pending_steers.is_empty() => {
                    self.finish_steer(completed);
                }
                Some(completed) = pending_updates.next(), if !pending_updates.is_empty() => {
                    self.finish_update(completed);
                }
                result = &mut driver_task => {
                    while let Ok(sig) = driver_sig_rx.try_recv() {
                        self.on_signal(sig);
                    }
                    self.finish_from_driver_result(result);
                    break;
                }
                () = &mut idle_sleep, if idle_armed => {
                    idle_armed = false;
                    self.begin_stop("idle ttl expired".to_string(), None);
                }
            }
        }

        if self.is_terminated() {
            while let Ok(sig) = driver_sig_rx.try_recv() {
                self.on_signal(sig);
            }
            if !driver_task.is_finished() {
                let _ = tokio::time::timeout(DRIVER_EXIT_GRACE_TIMEOUT, &mut driver_task).await;
            }
        } else {
            let result = driver_task.await;
            while let Ok(sig) = driver_sig_rx.try_recv() {
                self.on_signal(sig);
            }
            self.finish_from_driver_result(result);
        }

        while let Some(Some(completed)) = pending_steers.next().now_or_never() {
            self.finish_steer(completed);
        }
        while let Some(Some(completed)) = pending_updates.next().now_or_never() {
            self.finish_update(completed);
        }
        drop(pending_steers);
        drop(pending_updates);
        self.drain_remaining_commands(&mut cmd_rx);
    }

    fn finish_from_driver_result(
        &mut self,
        result: Result<Result<(), DriverError>, tokio::task::JoinError>,
    ) {
        if self.is_terminated() {
            return;
        }
        let (reason, is_error) = match result {
            Ok(Ok(())) => ("driver exited".to_string(), false),
            Ok(Err(err)) => (err.to_string(), true),
            Err(join_err) => (format!("driver task failed: {join_err}"), true),
        };
        self.finish_session(reason, is_error);
    }

    fn drain_remaining_commands(&self, cmd_rx: &mut mpsc::UnboundedReceiver<ActorCommand>) {
        let ended =
            || SessionError::InvalidState(format!("session '{}' has ended", self.record.id));
        while let Ok(cmd) = cmd_rx.try_recv() {
            match cmd {
                ActorCommand::GetDetail(reply) => drop(reply.send(self.detail())),
                ActorCommand::Prompt(_, _, reply) => drop(reply.send(Err(ended()))),
                ActorCommand::Steer(_, reply) => drop(reply.send(Err(ended()))),
                ActorCommand::UpdateSession { reply, .. } => drop(reply.send(Err(ended()))),
                ActorCommand::Cancel(reply) => drop(reply.send(Err(ended()))),
                ActorCommand::AnswerPermission(_, _, reply)
                | ActorCommand::AnswerElicitation(_, _, reply) => drop(reply.send(Err(ended()))),
                ActorCommand::Stop(_, reply) => drop(reply.send(Ok(()))),
                ActorCommand::Subscribe(reply) => drop(reply.send(self.events_tx.subscribe())),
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

    fn on_command(
        &mut self,
        cmd: ActorCommand,
        pending_steers: &mut FuturesUnordered<PendingSteerFuture>,
        pending_updates: &mut FuturesUnordered<PendingUpdateFuture>,
    ) {
        match cmd {
            ActorCommand::GetDetail(reply) => drop(reply.send(self.detail())),
            ActorCommand::Prompt(blocks, allow_queue, reply) => {
                drop(reply.send(self.handle_prompt(blocks, allow_queue)));
            }
            ActorCommand::Steer(blocks, reply) => match self.prepare_steer(blocks) {
                Ok(p) => pending_steers.push(Box::pin(async move {
                    CompletedSteer {
                        turn: p.turn,
                        text: p.text,
                        stored: p.stored,
                        result: p.rx.await.unwrap_or(Err(DriverError::Closed)),
                        reply,
                    }
                })),
                Err(err) => drop(reply.send(Err(err))),
            },
            ActorCommand::UpdateSession {
                options,
                permission_policy,
                reply,
            } => match self.prepare_update(options, permission_policy) {
                Ok(p) => pending_updates.push(Box::pin(async move {
                    CompletedUpdate {
                        requested_options: p.requested_options,
                        permission_policy: p.permission_policy,
                        result: p.rx.await.unwrap_or(Err(DriverError::Closed)),
                        reply,
                    }
                })),
                Err(err) => drop(reply.send(Err(err))),
            },
            ActorCommand::Cancel(reply) => drop(reply.send(self.handle_cancel())),
            ActorCommand::AnswerPermission(id, decision, reply) => {
                drop(reply.send(self.handle_answer_permission(id, decision)));
            }
            ActorCommand::AnswerElicitation(id, submission, reply) => {
                drop(reply.send(self.handle_answer_elicitation(id, submission)));
            }
            ActorCommand::Stop(reason, reply) => self.begin_stop(reason, Some(reply)),
            ActorCommand::Subscribe(reply) => drop(reply.send(self.events_tx.subscribe())),
        }
    }

    fn handle_prompt(
        &mut self,
        blocks: ContentBlocks,
        allow_queue: bool,
    ) -> Result<PromptEnqueueResult, SessionError> {
        self.ensure_accepting_commands()?;
        if blocks.is_empty() {
            return Err(SessionError::InvalidInput(
                "prompt must contain at least one content block".into(),
            ));
        }
        if self.driver_cmd_tx.is_closed() {
            return Err(SessionError::Driver(DriverError::Closed));
        }

        let can_run_now = matches!(self.lifecycle, ActorLifecycle::Active)
            && self.record.state == SessionState::Idle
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
        let text = summarize_blocks_text(&blocks.stored);
        let body = EventBody::PromptReceived {
            text: text.clone(),
            blocks: blocks.stored.clone(),
        };
        self.emit_event_checked(Some(turn), body, None)?;

        if can_run_now {
            self.start_turn(turn, text, blocks)?;
            return Ok(PromptEnqueueResult {
                turn,
                queued: false,
                position: 0,
            });
        }
        self.snapshot.current_turn = self.running_turn.or(self.record.current_turn);
        self.queue.push_back(QueuedPrompt { turn, text, blocks });
        Ok(PromptEnqueueResult {
            turn,
            queued: true,
            position: self.queue.len(),
        })
    }

    fn prepare_steer(&self, blocks: ContentBlocks) -> Result<PreparedSteer, SessionError> {
        if blocks.is_empty() {
            return Err(SessionError::InvalidInput(
                "steer must contain at least one content block".to_string(),
            ));
        }
        let turn = match (&self.lifecycle, self.record.state, self.running_turn) {
            (ActorLifecycle::Active, SessionState::Running, Some(turn)) => turn,
            _ => {
                return Err(SessionError::InvalidState(format!(
                    "session '{}' cannot be steered in state '{}'; steer requires state 'running'",
                    self.record.id, self.record.state
                )));
            }
        };
        let text = summarize_blocks_text(&blocks.stored);
        let rx = self.send_driver_rpc(|reply| DriverCommand::Steer {
            turn,
            blocks: blocks.driver,
            reply,
        })?;
        Ok(PreparedSteer {
            turn,
            text,
            stored: blocks.stored,
            rx,
        })
    }

    fn finish_steer(&mut self, completed: CompletedSteer) {
        let outcome = match completed.result {
            Ok((outcome, reason)) => {
                if self.is_terminated() {
                    Err(SessionError::InvalidState(format!(
                        "session '{}' has ended",
                        self.record.id
                    )))
                } else {
                    let submitted = EventBody::SteerSubmitted {
                        text: completed.text,
                        blocks: completed.stored,
                    };
                    let applied = EventBody::SteerApplied {
                        outcome,
                        reason: reason.clone(),
                    };
                    self.emit_event_checked(Some(completed.turn), submitted, None)
                        .and_then(|_| self.emit_event_checked(Some(completed.turn), applied, None))
                        .map(|_| {
                            if self.running_turn.is_some() {
                                self.snapshot.current_turn = self.running_turn;
                            }
                            SteerResult {
                                turn: completed.turn,
                                outcome,
                                reason,
                            }
                        })
                }
            }
            Err(DriverError::UnsupportedCapability(msg)) => {
                Err(SessionError::UnsupportedCapability(msg))
            }
            Err(err) => Err(SessionError::Driver(err)),
        };
        let _ = completed.reply.send(outcome);
    }

    fn prepare_update(
        &self,
        options: BTreeMap<String, Value>,
        permission_policy: Option<PermissionPolicy>,
    ) -> Result<PreparedUpdate, SessionError> {
        self.ensure_accepting_commands()?;
        if options.is_empty() && permission_policy.is_none() {
            return Err(SessionError::InvalidInput(
                "update must provide at least one option or permission_policy".to_string(),
            ));
        }
        let requested_options = options.clone();
        let rx = self.send_driver_rpc(|reply| DriverCommand::UpdateSession {
            options,
            permission_policy,
            reply,
        })?;
        Ok(PreparedUpdate {
            requested_options,
            permission_policy,
            rx,
        })
    }

    fn finish_update(&mut self, completed: CompletedUpdate) {
        let outcome = match completed.result {
            Ok((applied_options, descriptors)) => self.apply_session_update(
                completed.requested_options,
                completed.permission_policy,
                applied_options,
                descriptors,
            ),
            Err(DriverError::UnsupportedCapability(msg)) => {
                Err(SessionError::UnsupportedCapability(msg))
            }
            Err(DriverError::InvalidInput(msg)) => Err(SessionError::InvalidInput(msg)),
            Err(DriverError::InvalidState(msg)) => Err(SessionError::InvalidState(msg)),
            Err(err) => Err(SessionError::Driver(err)),
        };
        let _ = completed.reply.send(outcome);
    }

    fn apply_session_update(
        &mut self,
        requested_options: BTreeMap<String, Value>,
        permission_policy: Option<PermissionPolicy>,
        applied_options: BTreeMap<String, Value>,
        descriptors: Vec<OptionDescriptor>,
    ) -> Result<SessionDetail, SessionError> {
        if self.is_terminated() {
            return Err(SessionError::InvalidState(format!(
                "session '{}' has ended",
                self.record.id
            )));
        }
        let old_options = self.record.options.clone();
        let old_policy = self.record.permission_policy;

        let mut merged_options = old_options.clone();
        merged_options.extend(requested_options);
        merged_options.extend(applied_options);
        let new_policy = permission_policy.unwrap_or(old_policy);

        self.store
            .update_session_settings(&self.record.id, &merged_options, new_policy)?;
        self.record.options = merged_options;
        self.record.permission_policy = new_policy;

        let changed_opts: Vec<(String, String)> = self
            .record
            .options
            .iter()
            .filter(|(k, v)| old_options.get(*k) != Some(*v))
            .map(|(k, v)| (k.clone(), format_config_value(v)))
            .collect();
        for (option, value) in changed_opts {
            self.emit_event_checked(None, EventBody::ConfigChanged { option, value }, None)?;
        }
        if new_policy != old_policy {
            self.emit_event_checked(
                None,
                EventBody::ConfigChanged {
                    option: "permission_policy".to_string(),
                    value: new_policy.as_str().to_string(),
                },
                None,
            )?;
        }
        if !descriptors.is_empty() && self.snapshot.options != descriptors {
            self.emit_event_checked(
                None,
                EventBody::OptionsUpdated {
                    options: descriptors,
                },
                None,
            )?;
        }
        Ok(self.detail())
    }

    fn handle_cancel(&mut self) -> Result<(), SessionError> {
        self.ensure_accepting_commands()?;
        self.queue.clear();
        let _ = self.driver_cmd_tx.send(DriverCommand::Cancel);
        Ok(())
    }

    fn handle_answer_permission(
        &mut self,
        request_id: String,
        decision: PermissionDecision,
    ) -> Result<oneshot::Receiver<Result<(), DriverError>>, SessionError> {
        self.ensure_accepting_commands()?;
        if !self
            .snapshot
            .pending_permissions
            .iter()
            .any(|p| p.request_id == request_id)
        {
            return Err(SessionError::PermissionNotFound(request_id));
        }
        self.send_driver_rpc(|reply| DriverCommand::AnswerPermission {
            request_id,
            decision,
            reply,
        })
    }

    fn handle_answer_elicitation(
        &mut self,
        request_id: String,
        submission: ElicitationSubmission,
    ) -> Result<oneshot::Receiver<Result<(), DriverError>>, SessionError> {
        self.ensure_accepting_commands()?;
        let Some(info) = self
            .snapshot
            .pending_elicitation
            .as_ref()
            .filter(|pending| pending.request_id == request_id)
        else {
            return Err(SessionError::ElicitationNotFound(request_id));
        };
        info.validate_submission(&submission)
            .map_err(SessionError::InvalidInput)?;
        self.send_driver_rpc(|reply| DriverCommand::AnswerElicitation {
            request_id,
            submission,
            reply,
        })
    }

    fn begin_stop(
        &mut self,
        reason: String,
        reply: Option<oneshot::Sender<Result<(), SessionError>>>,
    ) {
        match &mut self.lifecycle {
            ActorLifecycle::Terminated => {
                if let Some(tx) = reply {
                    let _ = tx.send(Ok(()));
                }
            }
            ActorLifecycle::Stopping {
                closing_replies, ..
            } => {
                if let Some(tx) = reply {
                    closing_replies.push(tx);
                }
            }
            ActorLifecycle::Starting { .. } | ActorLifecycle::Active => {
                self.lifecycle = ActorLifecycle::Stopping {
                    reason,
                    closing_replies: reply.into_iter().collect(),
                };
                self.queue.clear();
                if !self.record.state.is_terminal() && self.record.state != SessionState::Stopping {
                    self.set_state(SessionState::Stopping);
                }
                let _ = self.driver_cmd_tx.send(DriverCommand::Close);
            }
        }
    }

    fn start_turn(
        &mut self,
        turn: u64,
        text: String,
        blocks: ContentBlocks,
    ) -> Result<(), SessionError> {
        if self.driver_cmd_tx.is_closed() {
            return Err(SessionError::Driver(DriverError::Closed));
        }
        self.running_turn = Some(turn);
        self.record.current_turn = Some(turn);
        self.record.last_error = None;
        self.snapshot.current_turn = Some(turn);
        self.set_state(SessionState::Running);

        let body = EventBody::TurnStarted {
            prompt: text,
            blocks: blocks.stored,
        };
        self.emit_event_checked(Some(turn), body, None)?;
        self.driver_cmd_tx
            .send(DriverCommand::Prompt {
                turn,
                blocks: blocks.driver,
            })
            .map_err(|_| SessionError::Driver(DriverError::Closed))
    }

    fn dispatch_next_if_ready(&mut self) {
        if !matches!(self.lifecycle, ActorLifecycle::Active)
            || self.running_turn.is_some()
            || !self.snapshot.pending_permissions.is_empty()
            || self.snapshot.pending_elicitation.is_some()
        {
            return;
        }
        if let Some(next) = self.queue.pop_front() {
            if let Err(err) = self.start_turn(next.turn, next.text, next.blocks) {
                tracing::warn!(session_id = %self.record.id, error = %err, "failed to dispatch queued prompt");
            }
        } else if self.record.state != SessionState::Idle {
            self.set_state(SessionState::Idle);
        }
    }

    fn on_signal(&mut self, sig: DriverSignal) {
        if self.is_terminated() {
            return;
        }
        match sig {
            DriverSignal::Ready {
                external_session_id,
                pid,
                plugin_version,
                options,
            } => self.handle_ready(external_session_id, pid, plugin_version, options),
            DriverSignal::Event { turn, body, raw } => self.handle_driver_event(turn, body, raw),
            DriverSignal::PermissionPending(info) => self.handle_permission_pending(info),
            DriverSignal::PermissionResolved { request_id } => {
                self.snapshot
                    .pending_permissions
                    .retain(|p| p.request_id != request_id);
                if !self.is_closed_for_work() {
                    self.resume_if_wait_cleared(SessionState::WaitingPermission);
                }
            }
            DriverSignal::ElicitationPending(info) => self.handle_elicitation_pending(info),
            DriverSignal::ElicitationResolved { request_id } => {
                let _ = self
                    .snapshot
                    .pending_elicitation
                    .take_if(|e| e.request_id == request_id);
                if !self.is_closed_for_work() {
                    self.resume_if_wait_cleared(SessionState::WaitingInput);
                }
            }
            DriverSignal::TurnCompleted { turn } => {
                if self.running_turn == Some(turn) {
                    self.running_turn = None;
                    self.dispatch_next_if_ready();
                }
            }
            DriverSignal::Exited { reason, is_error } => self.finish_session(reason, is_error),
        }
    }

    fn handle_ready(
        &mut self,
        external_session_id: Option<String>,
        pid: Option<u32>,
        plugin_version: Option<String>,
        options: Vec<OptionDescriptor>,
    ) {
        let ActorLifecycle::Starting { resume } = self.lifecycle else {
            return;
        };
        if self.record.state.is_terminal() {
            return;
        }
        self.lifecycle = ActorLifecycle::Active;

        let ready_event = if resume {
            let updated = match self
                .store
                .mark_session_resumed(&self.record.id, external_session_id.as_deref())
            {
                Ok(updated) => updated,
                Err(err) => {
                    tracing::error!(session_id = %self.record.id, error = %err, "failed to mark session resumed");
                    self.finish_session(format!("failed to mark session resumed: {err}"), true);
                    return;
                }
            };
            self.record.resume_count = updated.resume_count;
            self.record.external_session_id = updated.external_session_id;
            self.record.last_error = None;
            self.record.last_seq = self.record.last_seq.max(updated.last_seq);
            self.snapshot.last_error = None;
            EventBody::SessionResumed {
                external_session_id: self.record.external_session_id.clone(),
                resumed_from_seq: self.record.last_seq,
            }
        } else {
            if external_session_id.is_some() {
                self.record.external_session_id = external_session_id.clone();
            }
            EventBody::SessionStarted {
                plugin_id: self.record.plugin_id.clone(),
                cwd: self.record.cwd.clone(),
                external_session_id,
                plugin_version,
                pid,
            }
        };

        if pid.is_some() {
            self.record.pid = pid;
        }
        self.set_state(SessionState::Idle);
        self.emit_event(None, ready_event, None);
        if !options.is_empty() {
            self.emit_event(None, EventBody::OptionsUpdated { options }, None);
        }
        self.dispatch_next_if_ready();
    }

    fn handle_permission_pending(&mut self, info: PendingPermissionInfo) {
        if self.is_closed_for_work() {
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
        self.set_state(SessionState::WaitingPermission);
    }

    fn handle_elicitation_pending(&mut self, info: PendingElicitationInfo) {
        if self.is_closed_for_work() {
            return;
        }
        if !self.is_pending_elicitation(&info.request_id) {
            let body = EventBody::ElicitationPending {
                request_id: info.request_id.clone(),
                title: info.title.clone(),
                description: info.description.clone(),
                fields: info.fields.clone(),
                expires_at: info.expires_at.clone(),
            };
            self.emit_event(self.running_turn.or(self.record.current_turn), body, None);
        }
        self.snapshot.pending_elicitation = Some(info);
        self.set_state(SessionState::WaitingInput);
    }

    fn handle_driver_event(&mut self, turn: Option<u64>, body: EventBody, raw: Option<Value>) {
        if let EventBody::ElicitationPending { request_id, .. } = &body
            && self.is_pending_elicitation(request_id)
        {
            return;
        }
        if let EventBody::OptionsUpdated { options } = &body
            && self.snapshot.options == *options
        {
            return;
        }
        let Some(ev) = self.emit_event(turn, body, raw) else {
            return;
        };
        if self.is_closed_for_work() {
            return;
        }

        match &ev.body {
            EventBody::TurnStarted { .. } => {
                if let Some(t) = ev.turn {
                    self.running_turn = Some(t);
                    self.record.current_turn = Some(t);
                }
                self.record.last_error = None;
                self.set_state(SessionState::Running);
            }
            EventBody::PermissionRequested { .. } => {
                self.set_state(SessionState::WaitingPermission)
            }
            EventBody::PermissionAnswered { .. } => {
                self.resume_if_wait_cleared(SessionState::WaitingPermission);
            }
            EventBody::ElicitationPending { .. } => self.set_state(SessionState::WaitingInput),
            EventBody::ElicitationResolved { .. } => {
                self.resume_if_wait_cleared(SessionState::WaitingInput);
            }
            EventBody::TurnFinished { .. } => self.apply_turn_ended_state(),
            EventBody::TurnFailed { error, .. } => {
                self.record.last_error = Some(error.clone());
                self.apply_turn_ended_state();
            }
            EventBody::SessionStarted { .. } | EventBody::SessionResumed { .. } => {
                if matches!(self.lifecycle, ActorLifecycle::Starting { .. }) {
                    self.lifecycle = ActorLifecycle::Active;
                }
                if self.running_turn.is_none() {
                    self.set_state(SessionState::Idle);
                }
            }
            _ => {}
        }
    }

    fn apply_turn_ended_state(&mut self) {
        if self.queue.is_empty()
            && self.snapshot.pending_permissions.is_empty()
            && self.snapshot.pending_elicitation.is_none()
        {
            self.running_turn = None;
            self.set_state(SessionState::Idle);
        } else {
            self.record.state = SessionState::Running;
            self.snapshot.state = SessionState::Running;
        }
    }

    fn finish_session(&mut self, reason: String, is_error: bool) {
        if self.is_terminated() {
            return;
        }
        let (stop_reason, closing_replies) =
            match std::mem::replace(&mut self.lifecycle, ActorLifecycle::Terminated) {
                ActorLifecycle::Stopping {
                    reason,
                    closing_replies,
                } => (Some(reason), closing_replies),
                _ => (None, Vec::new()),
            };

        self.queue.clear();
        self.running_turn = None;
        self.record.pid = None;

        let (final_state, terminal_event) = if is_error {
            self.record.last_error = Some(reason.clone());
            (
                SessionState::Error,
                EventBody::SessionError { error: reason },
            )
        } else {
            let reason = stop_reason.unwrap_or(reason);
            (SessionState::Stopped, EventBody::SessionStopped { reason })
        };

        self.record.state = final_state;
        self.emit_event(self.record.current_turn, terminal_event, None);
        self.snapshot.state = final_state;
        self.snapshot.active_tools.clear();
        self.snapshot.pending_permissions.clear();
        self.snapshot.pending_elicitation = None;
        self.sync_store_state();

        for reply in closing_replies {
            let _ = reply.send(Ok(()));
        }
    }

    fn emit_event_checked(
        &mut self,
        turn: Option<u64>,
        body: EventBody,
        raw: Option<Value>,
    ) -> Result<Event, SessionError> {
        let ev = self.store.append_event(&self.record.id, turn, body, raw)?;
        self.record.last_seq = ev.seq;
        self.record.updated_at = ev.ts.clone();
        self.record.last_activity_at = ev.ts.clone();
        self.snapshot.apply_event(&ev);
        let _ = self.events_tx.send(ev.clone());
        Ok(ev)
    }

    fn emit_event(
        &mut self,
        turn: Option<u64>,
        body: EventBody,
        raw: Option<Value>,
    ) -> Option<Event> {
        self.emit_event_checked(turn, body, raw)
            .map_err(|err| {
                tracing::error!(session_id = %self.record.id, error = %err, "failed to append event");
            })
            .ok()
    }

    fn sync_store_state(&self) {
        if let Err(err) = self.store.update_session_state(
            &self.record.id,
            self.record.state,
            self.record.current_turn,
            self.record.pid,
            self.record.external_session_id.as_deref(),
            self.record.last_error.as_deref(),
        ) {
            tracing::error!(session_id = %self.record.id, error = %err, "failed to sync session state");
        }
    }
}
