//! Session public handle, subscription streams, and persisted replay helpers.

mod actor;

use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use futures_util::Stream;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::sync::{broadcast, mpsc, oneshot, watch};

use crate::driver::{AgentDriver, DriverError, DriverLaunchConfig, PermissionDecision};
use crate::event::{Event, ProgressSnapshot};
use crate::store::{SessionRecord, Store, StoreError};

use self::actor::ActorCommand;
pub use self::actor::SessionActor;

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
