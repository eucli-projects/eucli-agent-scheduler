mod actor;
mod actor_types;
mod subscription;

use std::collections::BTreeMap;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;
use tokio::sync::{broadcast, mpsc, oneshot, watch};

use crate::driver::{
    AgentDriver, DriverContentBlock, DriverError, DriverLaunchConfig, PermissionDecision,
};
use crate::event::{
    ElicitationSubmission, PermissionPolicy, ProgressSnapshot, SteerOutcome, StoredContentBlock,
};
use crate::store::{SessionRecord, Store, StoreError};

pub use actor::SessionActor;
pub(crate) use actor_types::format_config_value;
use actor_types::{ActorCommand, ContentBlocks};
pub use subscription::{SessionSubscription, load_detail_from_store, replay_events_subscription};

const DEFAULT_BROADCAST_CAPACITY: usize = 256;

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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SteerResult {
    pub turn: u64,
    pub outcome: SteerOutcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Error)]
pub enum SessionError {
    #[error("session not found: {0}")]
    NotFound(String),
    #[error("invalid session state: {0}")]
    InvalidState(String),
    #[error("permission request not found: {0}")]
    PermissionNotFound(String),
    #[error("elicitation request not found: {0}")]
    ElicitationNotFound(String),
    #[error("unsupported capability: {0}")]
    UnsupportedCapability(String),
    #[error("invalid input: {0}")]
    InvalidInput(String),
    #[error("session is busy: {0}")]
    Busy(String),
    #[error("driver error: {0}")]
    Driver(#[from] DriverError),
    #[error("store error: {0}")]
    Store(#[from] StoreError),
    #[error("internal session error: {0}")]
    Internal(String),
}

/// Produces a human-readable summary of multimodal stored content blocks for
/// `PromptReceived.text`, `TurnStarted.prompt`, and `SteerSubmitted.text`.
pub fn summarize_blocks_text(blocks: &[StoredContentBlock]) -> String {
    let mut parts = Vec::with_capacity(blocks.len());
    for block in blocks {
        match block {
            StoredContentBlock::Text { text } if !text.is_empty() => parts.push(text.clone()),
            StoredContentBlock::Text { .. } => {}
            StoredContentBlock::Image {
                attachment_id,
                mime_type,
                size_bytes,
                filename,
            } => {
                let label = filename
                    .as_deref()
                    .map(str::trim)
                    .filter(|name| !name.is_empty())
                    .unwrap_or_else(|| &attachment_id[..attachment_id.len().min(12)]);
                parts.push(format!(
                    "[image: {label} ({mime_type}, {size_bytes} bytes)]"
                ));
            }
            StoredContentBlock::Resource { uri, mime_type, .. } => {
                if let Some(mime) = mime_type
                    .as_deref()
                    .map(str::trim)
                    .filter(|m| !m.is_empty())
                {
                    parts.push(format!("[resource: {uri} ({mime})]"));
                } else {
                    parts.push(format!("[resource: {uri}]"));
                }
            }
        }
    }
    parts.join("\n")
}

/// Cloneable handle to a running [`SessionActor`].
#[derive(Debug, Clone)]
pub struct SessionHandle {
    id: String,
    store: Store,
    cmd_tx: mpsc::UnboundedSender<ActorCommand>,
    ready: watch::Receiver<Option<Result<(), String>>>,
    finished: watch::Receiver<bool>,
}

impl SessionHandle {
    /// Spawns a new driver task and [`SessionActor`] for an inserted or resumed `SessionRecord`.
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
        let resume = launch_cfg.resume;
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (driver_cmd_tx, driver_cmd_rx) = mpsc::unbounded_channel();
        let (driver_sig_tx, driver_sig_rx) = mpsc::unbounded_channel();
        let (events_tx, _) = broadcast::channel(broadcast_capacity.max(1));
        let (ready_tx, ready_rx) = watch::channel(None);
        let (finished_tx, finished_rx) = watch::channel(false);

        let actor = SessionActor::new(
            record,
            resume,
            store.clone(),
            driver_cmd_tx,
            events_tx,
            ready_tx,
            idle_ttl_secs,
        );
        let driver_task = tokio::spawn(driver.spawn(launch_cfg, driver_cmd_rx, driver_sig_tx));

        tokio::spawn(async move {
            actor.run(cmd_rx, driver_sig_rx, driver_task).await;
            let _ = finished_tx.send(true);
        });

        Self {
            id,
            store,
            cmd_tx,
            ready: ready_rx,
            finished: finished_rx,
        }
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn is_finished(&self) -> bool {
        *self.finished.borrow()
    }

    pub fn is_ready(&self) -> bool {
        matches!(self.ready.borrow().as_ref(), Some(Ok(())))
    }

    pub async fn wait_ready(&self) -> Result<(), SessionError> {
        let mut rx = self.ready.clone();
        let outcome = rx
            .wait_for(Option::is_some)
            .await
            .map_err(|_| self.ended_error())?
            .clone();
        match outcome {
            Some(Ok(())) => Ok(()),
            Some(Err(reason)) => Err(SessionError::InvalidState(reason)),
            None => Err(self.ended_error()),
        }
    }

    pub async fn wait_finished(&self) {
        let mut finished = self.finished.clone();
        let _ = finished.wait_for(|done| *done).await;
    }

    pub async fn detail(&self) -> Result<SessionDetail, SessionError> {
        let (tx, rx) = oneshot::channel();
        if self.cmd_tx.send(ActorCommand::GetDetail(tx)).is_ok()
            && let Ok(detail) = rx.await
        {
            return Ok(detail);
        }
        load_detail_from_store(&self.store, &self.id)
    }

    pub async fn prompt(
        &self,
        stored_blocks: Vec<StoredContentBlock>,
        driver_blocks: Vec<DriverContentBlock>,
        allow_queue: bool,
    ) -> Result<PromptEnqueueResult, SessionError> {
        let blocks = ContentBlocks {
            stored: stored_blocks,
            driver: driver_blocks,
        };
        self.call_actor(|reply| ActorCommand::Prompt(blocks, allow_queue, reply))
            .await
    }

    pub async fn steer(
        &self,
        stored_blocks: Vec<StoredContentBlock>,
        driver_blocks: Vec<DriverContentBlock>,
    ) -> Result<SteerResult, SessionError> {
        let blocks = ContentBlocks {
            stored: stored_blocks,
            driver: driver_blocks,
        };
        self.call_actor(|reply| ActorCommand::Steer(blocks, reply))
            .await
    }

    pub async fn update_session(
        &self,
        options: BTreeMap<String, Value>,
        permission_policy: Option<PermissionPolicy>,
    ) -> Result<SessionDetail, SessionError> {
        self.call_actor(|reply| ActorCommand::UpdateSession {
            options,
            permission_policy,
            reply,
        })
        .await
    }

    pub async fn cancel(&self) -> Result<(), SessionError> {
        self.call_actor(ActorCommand::Cancel).await
    }

    pub async fn answer_permission(
        &self,
        request_id: impl Into<String>,
        decision: PermissionDecision,
    ) -> Result<(), SessionError> {
        let driver_rx = self
            .call_actor(|reply| ActorCommand::AnswerPermission(request_id.into(), decision, reply))
            .await?;
        let driver_res = driver_rx.await.map_err(|_| DriverError::Closed)?;
        driver_res.map_err(|err| match err {
            DriverError::PermissionNotFound(req_id) => SessionError::PermissionNotFound(req_id),
            DriverError::UnsupportedCapability(msg) => SessionError::UnsupportedCapability(msg),
            other => SessionError::Driver(other),
        })
    }

    pub async fn answer_elicitation(
        &self,
        request_id: String,
        submission: ElicitationSubmission,
    ) -> Result<(), SessionError> {
        let driver_rx = self
            .call_actor(|reply| ActorCommand::AnswerElicitation(request_id, submission, reply))
            .await?;
        let driver_res = driver_rx.await.map_err(|_| DriverError::Closed)?;
        driver_res.map_err(|err| match err {
            DriverError::ElicitationNotFound(req_id) => SessionError::ElicitationNotFound(req_id),
            DriverError::UnsupportedCapability(msg) => SessionError::UnsupportedCapability(msg),
            DriverError::InvalidState(msg) => SessionError::InvalidState(msg),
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
            .send(ActorCommand::Stop(reason.into(), tx))
            .is_ok()
        {
            let _ = rx.await;
        }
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
        if self.cmd_tx.send(ActorCommand::Subscribe(tx)).is_ok()
            && let Ok(broadcast_rx) = rx.await
        {
            return Ok(replay_events_subscription(
                &self.store,
                self.id.clone(),
                after_seq,
                Some(broadcast_rx),
            ));
        }

        if self.store.get_session(&self.id)?.is_none() {
            return Err(SessionError::NotFound(self.id.clone()));
        }
        Ok(replay_events_subscription(
            &self.store,
            self.id.clone(),
            after_seq,
            None,
        ))
    }

    async fn call_actor<T>(
        &self,
        build: impl FnOnce(oneshot::Sender<Result<T, SessionError>>) -> ActorCommand,
    ) -> Result<T, SessionError> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(build(tx))
            .map_err(|_| self.ended_error())?;
        rx.await.map_err(|_| self.ended_error())?
    }

    fn ended_error(&self) -> SessionError {
        SessionError::InvalidState(format!("session '{}' has ended", self.id))
    }
}
