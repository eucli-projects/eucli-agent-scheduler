//! Shared contracts for the `eucli-as` command-line client.
//!
//! This module owns the error model, exit-code conventions, and JSON output
//! helpers that every CLI submodule builds on. Keeping them here ensures the
//! binary surface stays consistent across configuration, HTTP, SSE, and
//! command layers.

pub mod commands;
pub mod config;
pub mod guide;
pub mod http;
pub mod http_workflows;
pub mod key_cmd;
pub mod plugin_cmd;
pub mod session_cmd;
pub mod sse;
pub mod workflow_cmd;

/// Successful command completion.
pub const EXIT_OK: u8 = 0;
/// Command-line, configuration, transport, or server-side failure.
pub const EXIT_ERROR: u8 = 1;
/// A `session prompt --wait` / `session watch` turn failed, the session died,
/// or it timed out.
pub const EXIT_WAIT_FAILED: u8 = 2;

/// Unified error type for every `eucli-as` failure path.
#[derive(Debug, thiserror::Error)]
pub enum CliError {
    #[error("configuration error: {0}")]
    Config(String),
    #[error("invalid argument: {0}")]
    InvalidArgument(String),
    #[error("transport error: {0}")]
    Transport(String),
    #[error("server error ({status} {code}): {message}")]
    Server {
        status: u16,
        code: String,
        message: String,
        errors: Vec<serde_json::Value>,
    },
    #[error("stream parse error: {0}")]
    Stream(String),
    #[error("wait failed ({code}): {message}")]
    WaitFailed { code: String, message: String },
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
}

impl CliError {
    /// Process exit code associated with this error.
    pub fn exit_code(&self) -> u8 {
        match self {
            CliError::WaitFailed { .. } => EXIT_WAIT_FAILED,
            _ => EXIT_ERROR,
        }
    }

    /// Stable machine-readable error code for JSON output.
    pub fn code(&self) -> &str {
        match self {
            CliError::Config(_) => "config_error",
            CliError::InvalidArgument(_) => "invalid_argument",
            CliError::Transport(_) => "transport_error",
            CliError::Server { code, .. } => code.as_str(),
            CliError::Stream(_) => "stream_error",
            CliError::WaitFailed { code, .. } => code.as_str(),
            CliError::Io(_) => "io_error",
            CliError::Json(_) => "json_error",
        }
    }

    /// Render the unified error object emitted on stderr.
    pub fn to_error_json(&self) -> serde_json::Value {
        match self {
            CliError::Server {
                status,
                code,
                message,
                errors,
            } => {
                let mut payload = serde_json::json!({
                    "status": "failed",
                    "http_status": status,
                    "code": code,
                    "reason": message,
                });
                if !errors.is_empty()
                    && let Some(obj) = payload.as_object_mut()
                {
                    obj.insert(
                        "errors".to_string(),
                        serde_json::Value::Array(errors.clone()),
                    );
                }
                payload
            }
            _ => serde_json::json!({
                "status": "failed",
                "code": self.code(),
                "reason": self.to_string(),
            }),
        }
    }
}

/// Serialize a value as JSON, optionally pretty-printed.
pub fn format_json(value: &impl serde::Serialize, pretty: bool) -> Result<String, CliError> {
    if pretty {
        Ok(serde_json::to_string_pretty(value)?)
    } else {
        Ok(serde_json::to_string(value)?)
    }
}

/// Write a value as a single JSON document followed by a newline and flush.
pub fn write_json(
    writer: &mut impl std::io::Write,
    value: &impl serde::Serialize,
    pretty: bool,
) -> Result<(), CliError> {
    let json = format_json(value, pretty)?;
    writeln!(writer, "{json}")?;
    writer.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_error_exit_codes_and_json_shape() {
        let config_err = CliError::Config("missing token".to_string());
        assert_eq!(config_err.exit_code(), EXIT_ERROR);
        assert_eq!(config_err.code(), "config_error");
        let json = config_err.to_error_json();
        assert_eq!(json["status"], "failed");
        assert_eq!(json["code"], "config_error");
        assert_eq!(json["reason"], "configuration error: missing token");
        assert!(json.get("http_status").is_none());

        let server_err = CliError::Server {
            status: 404,
            code: "session_not_found".to_string(),
            message: "no such session".to_string(),
            errors: Vec::new(),
        };
        assert_eq!(server_err.exit_code(), EXIT_ERROR);
        assert_eq!(server_err.code(), "session_not_found");
        let json = server_err.to_error_json();
        assert_eq!(json["status"], "failed");
        assert_eq!(json["http_status"], 404);
        assert_eq!(json["code"], "session_not_found");
        assert_eq!(json["reason"], "no such session");
        assert!(json.get("errors").is_none());

        let validation_err = CliError::Server {
            status: 400,
            code: "workflow_validation_failed".to_string(),
            message: "workflow validation failed".to_string(),
            errors: vec![serde_json::json!({ "code": "unregistered_placeholder" })],
        };
        let vjson = validation_err.to_error_json();
        assert_eq!(vjson["errors"][0]["code"], "unregistered_placeholder");

        let wait_err = CliError::WaitFailed {
            code: "turn_failed".to_string(),
            message: "agent crashed".to_string(),
        };
        assert_eq!(wait_err.exit_code(), EXIT_WAIT_FAILED);
        assert_eq!(wait_err.code(), "turn_failed");
        let json = wait_err.to_error_json();
        assert_eq!(json["status"], "failed");
        assert_eq!(json["code"], "turn_failed");
        assert_eq!(json["reason"], "wait failed (turn_failed): agent crashed");
    }

    #[test]
    fn format_and_write_json_compact_and_pretty() {
        let value = serde_json::json!({ "a": 1, "b": "two" });

        let compact = format_json(&value, false).unwrap();
        assert_eq!(compact, "{\"a\":1,\"b\":\"two\"}");
        let pretty = format_json(&value, true).unwrap();
        assert_eq!(pretty, "{\n  \"a\": 1,\n  \"b\": \"two\"\n}");

        let mut compact_out = Vec::new();
        write_json(&mut compact_out, &value, false).unwrap();
        assert_eq!(compact_out, b"{\"a\":1,\"b\":\"two\"}\n");

        let mut pretty_out = Vec::new();
        write_json(&mut pretty_out, &value, true).unwrap();
        assert_eq!(
            String::from_utf8(pretty_out).unwrap(),
            "{\n  \"a\": 1,\n  \"b\": \"two\"\n}\n"
        );
    }
}
