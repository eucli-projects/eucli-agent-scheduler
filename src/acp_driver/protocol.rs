//! Low-level ACP protocol message wrappers, stderr tail buffer, and error helpers.

use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use agent_client_protocol::v1::schema::PromptRequest;
use agent_client_protocol::{JsonRpcMessage, JsonRpcRequest, JsonRpcResponse, UntypedMessage};
use serde_json::Value;

use crate::driver::DriverError;

#[derive(Debug, Clone)]
pub(super) struct RawPromptRequest(pub(super) PromptRequest);

#[derive(Debug, Clone)]
pub(super) struct RawPromptResponse(pub(super) Value);

impl JsonRpcMessage for RawPromptRequest {
    fn matches_method(method: &str) -> bool {
        method == "session/prompt"
    }

    fn method(&self) -> &str {
        "session/prompt"
    }

    fn to_untyped_message(&self) -> Result<UntypedMessage, agent_client_protocol::Error> {
        UntypedMessage::new("session/prompt", &self.0)
    }

    fn parse_message(method: &str, params: &Value) -> Result<Self, agent_client_protocol::Error> {
        PromptRequest::parse_message(method, params).map(Self)
    }
}

impl JsonRpcRequest for RawPromptRequest {
    type Response = RawPromptResponse;
}

impl JsonRpcResponse for RawPromptResponse {
    fn into_json(self, _method: &str) -> Result<Value, agent_client_protocol::Error> {
        Ok(self.0)
    }

    fn from_json(_method: &str, value: Value) -> Result<Self, agent_client_protocol::Error> {
        Ok(Self(value))
    }
}

pub(super) type PromptFuture =
    Pin<Box<dyn Future<Output = std::result::Result<Value, agent_client_protocol::Error>> + Send>>;

const STDERR_TAIL_LINES: usize = 20;

/// Keeps the last 20 lines written by the child process to stderr.
#[derive(Clone, Default)]
pub(super) struct StderrTail(Arc<Mutex<VecDeque<String>>>);

impl StderrTail {
    pub(super) fn push(&self, line: &str) {
        if let Ok(mut lines) = self.0.lock() {
            if lines.len() == STDERR_TAIL_LINES {
                lines.pop_front();
            }
            lines.push_back(line.to_string());
        }
    }

    pub(super) fn text(&self) -> String {
        self.0
            .lock()
            .map(|lines| lines.iter().cloned().collect::<Vec<_>>().join("\n"))
            .unwrap_or_default()
    }
}

pub(super) fn describe_acp_error(error: &agent_client_protocol::Error) -> String {
    match serde_json::to_value(error).ok().and_then(|value| {
        value
            .get("data")
            .and_then(Value::as_str)
            .map(str::to_string)
    }) {
        Some(data) => data,
        None => error.to_string(),
    }
}

pub(super) fn json_of(value: &impl serde::Serialize) -> Value {
    serde_json::to_value(value).unwrap_or(Value::Null)
}

pub(super) fn map_acp_err(error: agent_client_protocol::Error) -> DriverError {
    DriverError::Protocol(describe_acp_error(&error))
}
