use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;

use serde_json::Value;
use tokio::sync::oneshot;

use crate::driver::{DriverContentBlock, DriverError, DriverSessionUpdateOutcome};
use crate::event::{PermissionPolicy, SteerOutcome, StoredContentBlock};

use super::{SessionDetail, SessionError, SteerResult};

pub(super) type SteerDriverOutcome = (SteerOutcome, Option<String>);
pub(super) type UpdateDriverOutcome = DriverSessionUpdateOutcome;
pub(super) type PendingSteerFuture = Pin<Box<dyn Future<Output = CompletedSteer> + Send>>;
pub(super) type PendingUpdateFuture = Pin<Box<dyn Future<Output = CompletedUpdate> + Send>>;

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
