use std::collections::VecDeque;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use futures_util::Stream;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio::time::Instant;

use crate::driver::{
    AgentDriver, DriverCommand, DriverError, DriverLaunchConfig, DriverSignal, PermissionDecision,
};
use crate::event::{Event, EventBody, ProgressSnapshot, SessionState};
use crate::store::{SessionRecord, Store, StoreError};

const DEFAULT_BROADCAST_CAPACITY: usize = 256;
const SUBSCRIPTION_CHANNEL_CAPACITY: usize = 256;
const REPLAY_PAGE_SIZE: usize = 256;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionDetail {
    pub record: SessionRecord,
    pub snapshot: ProgressSnapshot,
    pub queued_prompts: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptEnqueueResult {
    pub turn: u64,
    pub queued: bool,
    pub position: usize,
}

#[derive(Debug, Error)]
pub enum SessionError {
    #[error("session not found: {0}")]
    NotFound(String),
    #[error("invalid session state: {0}")]
    InvalidState(String),
    #[error("permission request not found: {0}")]
    PermissionNotFound(String),
    #[error("session is busy: {0}")]
    Busy(String),
    #[error("driver error: {0}")]
    Driver(#[from] DriverError),
    #[error("store error: {0}")]
    Store(#[from] StoreError),
    #[error("internal session error: {0}")]
    Internal(String),
}

/// Ordered, gap-free, deduplicated event subscription stream for a session.
#[derive(Debug)]
pub struct SessionSubscription {
    rx: mpsc::Receiver<Result<Event, SessionError>>,
}

impl SessionSubscription {
    pub fn new(rx: mpsc::Receiver<Result<Event, SessionError>>) -> Self {
        Self { rx }
    }

    pub async fn recv(&mut self) -> Option<Result<Event, SessionError>> {
        self.rx.recv().await
    }

    pub fn into_receiver(self) -> mpsc::Receiver<Result<Event, SessionError>> {
        self.rx
    }
}

impl Stream for SessionSubscription {
    type Item = Result<Event, SessionError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.rx.poll_recv(cx)
    }
}

#[derive(Debug)]
struct QueuedPrompt {
    turn: u64,
    text: String,
}

enum ActorCommand {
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

/// Cloneable handle to a running [`SessionActor`].
#[derive(Debug, Clone)]
pub struct SessionHandle {
    id: String,
    store: Store,
    cmd_tx: mpsc::UnboundedSender<ActorCommand>,
    finished: watch::Receiver<bool>,
}

impl SessionHandle {
    /// Spawns a new driver task and [`SessionActor`] for an inserted `SessionRecord`.
    pub fn spawn(
        record: SessionRecord,
        launch_cfg: DriverLaunchConfig,
        store: Store,
        driver: Arc<dyn AgentDriver>,
        idle_ttl_secs: u64,
    ) -> Self {
        Self::spawn_with_capacity(
            record,
            launch_cfg,
            store,
            driver,
            idle_ttl_secs,
            DEFAULT_BROADCAST_CAPACITY,
        )
    }

    /// Spawns a [`SessionActor`] with a custom broadcast ring buffer capacity (useful in tests).
    pub fn spawn_with_capacity(
        record: SessionRecord,
        launch_cfg: DriverLaunchConfig,
        store: Store,
        driver: Arc<dyn AgentDriver>,
        idle_ttl_secs: u64,
        broadcast_capacity: usize,
    ) -> Self {
        let id = record.id.clone();
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (driver_cmd_tx, driver_cmd_rx) = mpsc::unbounded_channel();
        let (driver_sig_tx, driver_sig_rx) = mpsc::unbounded_channel();
        let (events_tx, _) = broadcast::channel(broadcast_capacity.max(1));
        let (finished_tx, finished_rx) = watch::channel(false);

        let driver_task = tokio::spawn(driver.spawn(launch_cfg, driver_cmd_rx, driver_sig_tx));

        let actor = SessionActor::new(
            record,
            store.clone(),
            driver_cmd_tx,
            events_tx,
            idle_ttl_secs,
        );

        tokio::spawn(async move {
            actor.run(cmd_rx, driver_sig_rx, driver_task).await;
            let _ = finished_tx.send(true);
        });

        Self {
            id,
            store,
            cmd_tx,
            finished: finished_rx,
        }
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn is_finished(&self) -> bool {
        *self.finished.borrow()
    }

    pub async fn wait_finished(&self) {
        let mut finished = self.finished.clone();
        let _ = finished.wait_for(|done| *done).await;
    }

    pub async fn detail(&self) -> Result<SessionDetail, SessionError> {
        let (tx, rx) = oneshot::channel();
        if self
            .cmd_tx
            .send(ActorCommand::GetDetail { reply: tx })
            .is_ok()
            && let Ok(detail) = rx.await
        {
            return Ok(detail);
        }
        load_detail_from_store(&self.store, &self.id)
    }

    pub async fn send_prompt(
        &self,
        text: impl Into<String>,
        allow_queue: bool,
    ) -> Result<PromptEnqueueResult, SessionError> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(ActorCommand::Prompt {
                text: text.into(),
                allow_queue,
                reply: tx,
            })
            .map_err(|_| SessionError::InvalidState(format!("session '{}' has ended", self.id)))?;
        rx.await
            .map_err(|_| SessionError::InvalidState(format!("session '{}' has ended", self.id)))?
    }

    pub async fn cancel(&self) -> Result<(), SessionError> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(ActorCommand::Cancel { reply: tx })
            .map_err(|_| SessionError::InvalidState(format!("session '{}' has ended", self.id)))?;
        rx.await
            .map_err(|_| SessionError::InvalidState(format!("session '{}' has ended", self.id)))?
    }

    pub async fn answer_permission(
        &self,
        request_id: impl Into<String>,
        decision: PermissionDecision,
    ) -> Result<(), SessionError> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(ActorCommand::AnswerPermission {
                request_id: request_id.into(),
                decision,
                reply: tx,
            })
            .map_err(|_| SessionError::InvalidState(format!("session '{}' has ended", self.id)))?;
        let driver_rx = rx.await.map_err(|_| {
            SessionError::InvalidState(format!("session '{}' has ended", self.id))
        })??;
        let driver_res = driver_rx.await.map_err(|_| DriverError::Closed)?;
        driver_res.map_err(|err| match err {
            DriverError::PermissionNotFound(req_id) => SessionError::PermissionNotFound(req_id),
            other => SessionError::Driver(other),
        })
    }

    pub async fn stop(&self, reason: impl Into<String>) -> Result<(), SessionError> {
        if self.is_finished() {
            return Ok(());
        }
        let (tx, rx) = oneshot::channel();
        if self
            .cmd_tx
            .send(ActorCommand::Stop {
                reason: reason.into(),
                reply: tx,
            })
            .is_err()
        {
            self.wait_finished().await;
            return Ok(());
        }
        let _ = rx.await;
        self.wait_finished().await;
        Ok(())
    }

    /// Subscribes to all events with `seq > after_seq`, replaying persisted history first and
    /// transitioning seamlessly to live broadcast events without gaps or duplicates.
    pub async fn subscribe_from(
        &self,
        after_seq: u64,
    ) -> Result<SessionSubscription, SessionError> {
        let (tx, rx) = oneshot::channel();
        if self
            .cmd_tx
            .send(ActorCommand::Subscribe { reply: tx })
            .is_ok()
            && let Ok(broadcast_rx) = rx.await
        {
            return Ok(spawn_live_subscription(
                self.store.clone(),
                self.id.clone(),
                after_seq,
                broadcast_rx,
            ));
        }

        // Actor already exited: replay persisted events and close the stream.
        if self.store.get_session(&self.id)?.is_none() {
            return Err(SessionError::NotFound(self.id.clone()));
        }
        Ok(replay_events_subscription(
            self.store.clone(),
            self.id.clone(),
            after_seq,
        ))
    }
}

/// Reconstructs a `SessionDetail` for an inactive/historical session from SQLite.
pub fn load_detail_from_store(
    store: &Store,
    session_id: &str,
) -> Result<SessionDetail, SessionError> {
    let record = store
        .get_session(session_id)?
        .ok_or_else(|| SessionError::NotFound(session_id.to_string()))?;
    let events = store.list_events(session_id, 0, usize::MAX, false)?;
    let mut snapshot = ProgressSnapshot::from_events(&events);
    snapshot.state = record.state;
    snapshot.last_seq = snapshot.last_seq.max(record.last_seq);
    if snapshot.current_turn.is_none() {
        snapshot.current_turn = record.current_turn;
    }
    if snapshot.last_error.is_none() {
        snapshot.last_error = record.last_error.clone();
    }
    Ok(SessionDetail {
        record,
        snapshot,
        queued_prompts: 0,
    })
}

/// Creates a subscription stream that replays all persisted events with `seq > after_seq` and closes.
pub fn replay_events_subscription(
    store: Store,
    session_id: String,
    after_seq: u64,
) -> SessionSubscription {
    let (sub_tx, sub_rx) = mpsc::channel(SUBSCRIPTION_CHANNEL_CAPACITY);
    tokio::spawn(async move {
        let mut last_sent_seq = after_seq;
        let _ = pump_persisted_events(&store, &session_id, &mut last_sent_seq, &sub_tx).await;
    });
    SessionSubscription::new(sub_rx)
}

fn spawn_live_subscription(
    store: Store,
    session_id: String,
    after_seq: u64,
    mut broadcast_rx: broadcast::Receiver<Event>,
) -> SessionSubscription {
    let (sub_tx, sub_rx) = mpsc::channel(SUBSCRIPTION_CHANNEL_CAPACITY);
    tokio::spawn(async move {
        let mut last_sent_seq = after_seq;
        if !pump_persisted_events(&store, &session_id, &mut last_sent_seq, &sub_tx).await {
            return;
        }

        loop {
            match broadcast_rx.recv().await {
                Ok(ev) => {
                    if ev.seq > last_sent_seq {
                        last_sent_seq = ev.seq;
                        if sub_tx.send(Ok(ev)).await.is_err() {
                            return;
                        }
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    if !pump_persisted_events(&store, &session_id, &mut last_sent_seq, &sub_tx)
                        .await
                    {
                        return;
                    }
                }
                Err(broadcast::error::RecvError::Closed) => {
                    // Sweep any events persisted right before the actor closed the broadcast channel.
                    let _ = pump_persisted_events(&store, &session_id, &mut last_sent_seq, &sub_tx)
                        .await;
                    return;
                }
            }
        }
    });
    SessionSubscription::new(sub_rx)
}

/// Returns `true` if pumping should continue (all available pages sent and receiver still open).
async fn pump_persisted_events(
    store: &Store,
    session_id: &str,
    last_sent_seq: &mut u64,
    sub_tx: &mpsc::Sender<Result<Event, SessionError>>,
) -> bool {
    loop {
        let page = match store.list_events(session_id, *last_sent_seq, REPLAY_PAGE_SIZE, true) {
            Ok(events) => events,
            Err(err) => {
                let _ = sub_tx.send(Err(SessionError::Store(err))).await;
                return false;
            }
        };
        let count = page.len();
        for ev in page {
            if ev.seq > *last_sent_seq {
                *last_sent_seq = ev.seq;
                if sub_tx.send(Ok(ev)).await.is_err() {
                    return false;
                }
            }
        }
        if count < REPLAY_PAGE_SIZE {
            return true;
        }
    }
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
    fn new(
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

    async fn run(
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
                sig = driver_sig_rx.recv() => {
                    match sig {
                        Some(sig) => {
                            self.on_signal(sig);
                            if self.terminated {
                                // Give driver_task a chance to finish cleanly after Exited.
                                break;
                            }
                        }
                        None => {
                            // Signal channel closed; wait for driver_task below.
                            break;
                        }
                    }
                }
                result = &mut driver_task => {
                    while let Ok(sig) = driver_sig_rx.try_recv() {
                        self.on_signal(sig);
                    }
                    if !self.terminated {
                        let (reason, is_error) = match result {
                            Ok(Ok(())) => ("driver exited".to_string(), false),
                            Ok(Err(err)) => (err.to_string(), true),
                            Err(join_err) => (format!("driver task failed: {join_err}"), true),
                        };
                        self.finish_session(reason, is_error);
                    }
                    break;
                }
                () = &mut idle_sleep, if idle_armed => {
                    idle_armed = false;
                    self.initiate_stop("idle ttl expired".to_string());
                }
            }
        }

        // If we broke out on `DriverSignal::Exited`, await driver_task briefly if it hasn't completed.
        if self.terminated {
            while let Ok(sig) = driver_sig_rx.try_recv() {
                self.on_signal(sig);
            }
            if !driver_task.is_finished() {
                let _ = tokio::time::timeout(Duration::from_secs(2), &mut driver_task).await;
            }
        } else {
            let result = driver_task.await;
            while let Ok(sig) = driver_sig_rx.try_recv() {
                self.on_signal(sig);
            }
            if !self.terminated {
                let (reason, is_error) = match result {
                    Ok(Ok(())) => ("driver exited".to_string(), false),
                    Ok(Err(err)) => (err.to_string(), true),
                    Err(join_err) => (format!("driver task failed: {join_err}"), true),
                };
                self.finish_session(reason, is_error);
            }
        }

        // Reply to any remaining commands queued in cmd_rx before exiting.
        while let Ok(cmd) = cmd_rx.try_recv() {
            match cmd {
                ActorCommand::GetDetail { reply } => {
                    let _ = reply.send(self.detail());
                }
                ActorCommand::Prompt { reply, .. } => {
                    let _ = reply.send(Err(SessionError::InvalidState(format!(
                        "session '{}' has ended",
                        self.record.id
                    ))));
                }
                ActorCommand::Cancel { reply } => {
                    let _ = reply.send(Err(SessionError::InvalidState(format!(
                        "session '{}' has ended",
                        self.record.id
                    ))));
                }
                ActorCommand::AnswerPermission { reply, .. } => {
                    let _ = reply.send(Err(SessionError::InvalidState(format!(
                        "session '{}' has ended",
                        self.record.id
                    ))));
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
