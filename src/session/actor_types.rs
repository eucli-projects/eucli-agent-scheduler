use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;

use serde_json::Value;
use tokio::sync::{broadcast, oneshot};

use crate::driver::{
    DriverContentBlock, DriverError, DriverSessionUpdateOutcome, PermissionDecision,
};
use crate::event::{
    ElicitationSubmission, Event, PermissionPolicy, SteerOutcome, StoredContentBlock,
};

use super::{PromptEnqueueResult, SessionDetail, SessionError, SteerResult};

pub(super) type DriverRpcReply<T> =
    oneshot::Sender<Result<oneshot::Receiver<Result<T, DriverError>>, SessionError>>;
pub(super) type SteerDriverOutcome = (SteerOutcome, Option<String>);
pub(super) type UpdateDriverOutcome = DriverSessionUpdateOutcome;
pub(super) type PendingSteerFuture = Pin<Box<dyn Future<Output = CompletedSteer> + Send>>;
pub(super) type PendingUpdateFuture = Pin<Box<dyn Future<Output = CompletedUpdate> + Send>>;

pub(super) enum ActorLifecycle {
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

#[derive(Debug)]
pub(super) struct ContentBlocks {
    pub stored: Vec<StoredContentBlock>,
    pub driver: Vec<DriverContentBlock>,
}

impl ContentBlocks {
    pub(super) fn is_empty(&self) -> bool {
        self.stored.is_empty() || self.driver.is_empty()
    }
}

#[derive(Debug)]
pub(super) struct QueuedPrompt {
    pub turn: u64,
    pub text: String,
    pub blocks: ContentBlocks,
}

pub(super) struct PreparedSteer {
    pub turn: u64,
    pub text: String,
    pub stored: Vec<StoredContentBlock>,
    pub rx: oneshot::Receiver<Result<SteerDriverOutcome, DriverError>>,
}

pub(super) struct CompletedSteer {
    pub turn: u64,
    pub text: String,
    pub stored: Vec<StoredContentBlock>,
    pub result: Result<SteerDriverOutcome, DriverError>,
    pub reply: oneshot::Sender<Result<SteerResult, SessionError>>,
}

pub(super) struct PreparedUpdate {
    pub requested_options: BTreeMap<String, Value>,
    pub permission_policy: Option<PermissionPolicy>,
    pub rx: oneshot::Receiver<Result<UpdateDriverOutcome, DriverError>>,
}

pub(super) struct CompletedUpdate {
    pub requested_options: BTreeMap<String, Value>,
    pub permission_policy: Option<PermissionPolicy>,
    pub result: Result<UpdateDriverOutcome, DriverError>,
    pub reply: oneshot::Sender<Result<SessionDetail, SessionError>>,
}

/// Formats a JSON option value into a concise display string for `EventBody::ConfigChanged`.
pub(crate) fn format_config_value(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}
