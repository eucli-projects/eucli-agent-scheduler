use std::collections::BTreeMap;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;
use tokio::sync::{mpsc, oneshot};

use crate::agents::AgentSpec;
use crate::event::{EventBody, PendingPermissionInfo, PermissionPolicy};

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum DriverError {
    #[error("failed to spawn agent process: {0}")]
    SpawnFailed(String),
    #[error("ACP protocol error: {0}")]
    Protocol(String),
    #[error("driver session closed")]
    Closed,
    #[error("permission request not found: {0}")]
    PermissionNotFound(String),
    #[error("invalid driver state: {0}")]
    InvalidState(String),
    #[error("driver I/O error: {0}")]
    Io(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionDecision {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub option_id: Option<String>,
    pub allow: bool,
}

#[derive(Debug, Clone)]
pub struct DriverLaunchConfig {
    pub session_id: String,
    pub agent_spec: AgentSpec,
    pub cwd: PathBuf,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub mode: Option<String>,
    pub permission_policy: PermissionPolicy,
    pub permission_timeout_secs: u64,
    pub env: BTreeMap<String, String>,
}

#[derive(Debug)]
pub enum DriverCommand {
    Prompt {
        turn: u64,
        text: String,
    },
    Cancel,
    AnswerPermission {
        request_id: String,
        decision: PermissionDecision,
        reply: oneshot::Sender<Result<(), DriverError>>,
    },
    Close,
}

#[derive(Debug, Clone)]
pub enum DriverSignal {
    Ready {
        agent_session_id: Option<String>,
        pid: Option<u32>,
        adapter: Option<String>,
    },
    Event {
        turn: Option<u64>,
        body: EventBody,
        raw: Option<Value>,
    },
    PermissionPending(PendingPermissionInfo),
    PermissionResolved {
        request_id: String,
    },
    TurnCompleted {
        turn: u64,
    },
    Exited {
        reason: String,
        is_error: bool,
    },
}

pub trait AgentDriver: Send + Sync {
    fn spawn(
        &self,
        cfg: DriverLaunchConfig,
        commands: mpsc::UnboundedReceiver<DriverCommand>,
        signals: mpsc::UnboundedSender<DriverSignal>,
    ) -> Pin<Box<dyn Future<Output = Result<(), DriverError>> + Send>>;
}
