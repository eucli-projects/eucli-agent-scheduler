use std::collections::BTreeMap;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;
use tokio::sync::{mpsc, oneshot};

use crate::event::{
    ElicitationSubmission, EventBody, OptionDescriptor, PendingElicitationInfo,
    PendingPermissionInfo, PermissionPolicy, SteerOutcome,
};

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum DriverError {
    #[error("failed to spawn plugin process: {0}")]
    SpawnFailed(String),
    #[error("plugin protocol error: {0}")]
    Protocol(String),
    #[error("unsupported plugin capability: {0}")]
    UnsupportedCapability(String),
    #[error("driver session closed")]
    Closed,
    #[error("permission request not found: {0}")]
    PermissionNotFound(String),
    #[error("elicitation request not found: {0}")]
    ElicitationNotFound(String),
    #[error("invalid driver state: {0}")]
    InvalidState(String),
    #[error("invalid driver input: {0}")]
    InvalidInput(String),
    #[error("driver I/O error: {0}")]
    Io(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionDecision {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub option_id: Option<String>,
    pub allow: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum DriverContentBlock {
    Text {
        text: String,
    },
    Image {
        mime_type: String,
        data_base64: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        filename: Option<String>,
    },
    Resource {
        uri: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mime_type: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text: Option<String>,
    },
}

#[derive(Debug, Clone)]
pub struct DriverLaunchConfig {
    pub session_id: String,
    pub plugin_id: String,
    pub cwd: PathBuf,
    pub resume: bool,
    pub external_session_id: Option<String>,
    pub options: BTreeMap<String, Value>,
    pub permission_policy: PermissionPolicy,
    pub permission_timeout_secs: u64,
    pub elicitation_timeout_secs: u64,
    pub env: BTreeMap<String, String>,
}

pub type DriverSessionUpdateOutcome = (BTreeMap<String, Value>, Vec<OptionDescriptor>);

#[derive(Debug)]
pub enum DriverCommand {
    Prompt {
        turn: u64,
        blocks: Vec<DriverContentBlock>,
    },
    Steer {
        turn: u64,
        blocks: Vec<DriverContentBlock>,
        reply: oneshot::Sender<Result<(SteerOutcome, Option<String>), DriverError>>,
    },
    Cancel,
    AnswerPermission {
        request_id: String,
        decision: PermissionDecision,
        reply: oneshot::Sender<Result<(), DriverError>>,
    },
    AnswerElicitation {
        request_id: String,
        submission: ElicitationSubmission,
        reply: oneshot::Sender<Result<(), DriverError>>,
    },
    UpdateSession {
        options: BTreeMap<String, Value>,
        permission_policy: Option<PermissionPolicy>,
        reply: oneshot::Sender<Result<DriverSessionUpdateOutcome, DriverError>>,
    },
    Close,
}

#[derive(Debug, Clone)]
pub enum DriverSignal {
    Ready {
        external_session_id: Option<String>,
        pid: Option<u32>,
        plugin_version: Option<String>,
        options: Vec<OptionDescriptor>,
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
    ElicitationPending(PendingElicitationInfo),
    ElicitationResolved {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn driver_content_blocks_round_trip_with_snake_case_tags() {
        let blocks = vec![
            DriverContentBlock::Text {
                text: "analyze".into(),
            },
            DriverContentBlock::Image {
                mime_type: "image/webp".into(),
                data_base64: "AQID".into(),
                filename: Some("clip.webp".into()),
            },
            DriverContentBlock::Resource {
                uri: "file:///doc.md".into(),
                mime_type: Some("text/markdown".into()),
                text: Some("# title".into()),
            },
        ];
        let encoded = serde_json::to_value(&blocks).unwrap();
        assert_eq!(encoded[0]["type"], "text");
        assert_eq!(encoded[1]["type"], "image");
        assert_eq!(encoded[2]["type"], "resource");
        let decoded: Vec<DriverContentBlock> = serde_json::from_value(encoded).unwrap();
        assert_eq!(decoded, blocks);
    }

    #[test]
    fn permission_decision_deserializes_with_optional_reason() {
        let minimal: PermissionDecision = serde_json::from_str(r#"{"allow":true}"#).unwrap();
        assert!(minimal.allow);
        assert!(minimal.option_id.is_none());
        assert!(minimal.reason.is_none());

        let full = PermissionDecision {
            option_id: Some("allow_once".into()),
            allow: true,
            reason: Some("approved by operator".into()),
        };
        let decoded: PermissionDecision =
            serde_json::from_str(&serde_json::to_string(&full).unwrap()).unwrap();
        assert_eq!(decoded, full);
    }
}
