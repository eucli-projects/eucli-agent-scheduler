//! `session`, `permission`, and `elicitation` subcommands for `eucli-as`.
//!
//! Covers session creation/resume, multimodal prompt & mid-turn steering (local
//! image MIME detection + base64 encoding), permission approvals/denials,
//! elicitation submissions/cancellations, event replay, NDJSON watching, and
//! non-hanging `prompt --wait` handling for `WaitingPermission` / `WaitingInput`.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use clap::{Args, Subcommand};
use futures_util::{Stream, StreamExt};
use serde::Serialize;
use serde_json::Value;

use crate::driver::PermissionDecision;
use crate::event::{
    ElicitationStatus, ElicitationSubmission, Event, EventBody, PendingElicitationInfo,
    PendingPermissionInfo, PermissionPolicy, PromptInputBlock, SessionState, StopReason, Usage,
};
use crate::session::SessionDetail;

use super::commands::GlobalArgs;
use super::http::{
    CreateSessionRequest, ResumeSessionRequest, SchedulerClient, SendPromptRequest, SteerRequest,
    UpdateSessionRequest,
};
use super::plugin_cmd::{parse_json_object, read_text_or_stdin};
use super::sse::{self, TurnEventDisposition};
use super::{CliError, EXIT_OK, EXIT_WAIT_FAILED, write_json};

const DEFAULT_WAIT_TIMEOUT_SECS: u64 = 300;
const DEFAULT_EVENTS_LIMIT: usize = 200;

#[derive(Debug, Subcommand)]
pub enum SessionCommand {
    /// Create a new session backed by an installed plugin.
    New(SessionNewArgs),
    /// List sessions, optionally filtered by state.
    List {
        #[arg(long, value_name = "STATE", value_parser = str::parse::<SessionState>)]
        state: Option<SessionState>,
    },
    /// Show one session's record, progress snapshot, and queue depth.
    Show { id: String },
    /// Update options and/or permission policy of a session (live hot-update when active).
    Update(SessionUpdateArgs),
    /// Stop a session, optionally purging its stored events.
    Stop {
        id: String,
        #[arg(long)]
        purge: bool,
    },
    /// Resume a previously stopped or errored session.
    Resume {
        id: String,
        #[command(flatten)]
        overrides: SessionOverridesArgs,
    },
    /// Send a prompt (text and/or images), optionally waiting for completion or wait-state.
    Prompt(SessionPromptArgs),
    /// Send mid-turn steering instructions to a running session.
    Steer {
        id: String,
        #[command(flatten)]
        content: ContentInputArgs,
    },
    /// Cancel the active turn of a session.
    Cancel { id: String },
    /// Fetch persisted session events.
    Events(SessionEventsArgs),
    /// Stream session events as compact NDJSON lines.
    Watch(SessionWatchArgs),
}

#[derive(Debug, Subcommand)]
pub enum PermissionCommand {
    /// Approve a pending permission request.
    Approve(PermissionDecisionArgs),
    /// Deny a pending permission request.
    Deny(PermissionDecisionArgs),
}

#[derive(Debug, Subcommand)]
pub enum ElicitationCommand {
    /// Submit answers for a pending elicitation form.
    Submit(ElicitationSubmitArgs),
    /// Cancel a pending elicitation form.
    Cancel { session_id: String, req_id: String },
}

#[derive(Debug, Args)]
pub struct SessionOverridesArgs {
    #[arg(long = "option", value_name = "KEY=VALUE")]
    pub option: Vec<String>,
    #[arg(long = "permission-policy", alias = "policy", value_name = "POLICY", value_parser = str::parse::<PermissionPolicy>)]
    pub permission_policy: Option<PermissionPolicy>,
    #[arg(long, value_name = "SECS")]
    pub idle_ttl: Option<u64>,
    #[arg(long = "env", value_name = "KEY=VALUE")]
    pub env: Vec<String>,
}

#[derive(Debug, Args)]
pub struct ContentInputArgs {
    #[arg(value_name = "TEXT")]
    pub text: Option<String>,
    #[arg(long, value_name = "PATH", conflicts_with = "text")]
    pub text_file: Option<PathBuf>,
    #[arg(long = "image", value_name = "PATH")]
    pub image: Vec<PathBuf>,
}

#[derive(Debug, Args)]
pub struct SessionUpdateArgs {
    pub id: String,
    #[arg(long = "option", value_name = "KEY=VALUE")]
    pub option: Vec<String>,
    #[arg(long = "permission-policy", alias = "policy", value_name = "POLICY", value_parser = str::parse::<PermissionPolicy>)]
    pub permission_policy: Option<PermissionPolicy>,
}

#[derive(Debug, Args)]
pub struct SessionNewArgs {
    #[arg(long = "plugin", alias = "agent", value_name = "PLUGIN_ID")]
    pub plugin: String,
    #[arg(long, value_name = "DIR")]
    pub cwd: PathBuf,
    #[arg(long)]
    pub model: Option<String>,
    #[arg(long)]
    pub effort: Option<String>,
    #[arg(long)]
    pub mode: Option<String>,
    #[command(flatten)]
    pub overrides: SessionOverridesArgs,
}

#[derive(Debug, Args)]
pub struct SessionPromptArgs {
    pub id: String,
    #[command(flatten)]
    pub content: ContentInputArgs,
    #[arg(long, conflicts_with = "no_queue")]
    pub queue: bool,
    #[arg(long, conflicts_with = "queue")]
    pub no_queue: bool,
    #[arg(long)]
    pub wait: bool,
    #[arg(long, value_name = "SECS", default_value_t = DEFAULT_WAIT_TIMEOUT_SECS)]
    pub timeout: u64,
}

#[derive(Debug, Args)]
pub struct SessionEventsArgs {
    pub id: String,
    #[arg(long, default_value_t = 0)]
    pub after_seq: u64,
    #[arg(long, default_value_t = DEFAULT_EVENTS_LIMIT)]
    pub limit: usize,
    #[arg(long)]
    pub raw: bool,
}

#[derive(Debug, Args)]
pub struct SessionWatchArgs {
    pub id: String,
    #[arg(long, default_value_t = 0)]
    pub after_seq: u64,
    #[arg(long)]
    pub until_idle: bool,
    #[arg(long)]
    pub stop_on_wait: bool,
    #[arg(long, value_name = "SECS")]
    pub timeout: Option<u64>,
}

#[derive(Debug, Args)]
pub struct PermissionDecisionArgs {
    pub session_id: String,
    pub req_id: String,
    #[arg(long = "option-id", alias = "option")]
    pub option_id: Option<String>,
    #[arg(long)]
    pub reason: Option<String>,
}

#[derive(Debug, Args)]
pub struct ElicitationSubmitArgs {
    pub session_id: String,
    pub req_id: String,
    #[arg(long, value_name = "JSON_OBJECT", conflicts_with = "answers_file")]
    pub answers: Option<String>,
    #[arg(long, value_name = "PATH", conflicts_with = "answers")]
    pub answers_file: Option<PathBuf>,
    #[arg(long = "field", value_name = "KEY=VALUE")]
    pub field: Vec<String>,
}

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum WaitOutput<'a> {
    Completed {
        turn: u64,
        stop_reason: StopReason,
        usage: &'a Usage,
        last_seq: u64,
        session: Option<SessionDetail>,
    },
    WaitingPermission {
        turn: u64,
        last_seq: u64,
        permission: PendingPermissionInfo,
        session: SessionDetail,
    },
    WaitingInput {
        turn: u64,
        last_seq: u64,
        elicitation: PendingElicitationInfo,
        session: SessionDetail,
    },
}

fn bad_arg(msg: impl Into<String>) -> CliError {
    CliError::InvalidArgument(msg.into())
}

fn wait_err(code: &str, msg: impl Into<String>) -> CliError {
    CliError::WaitFailed {
        code: code.into(),
        message: msg.into(),
    }
}

fn emit_ok(out: &mut impl Write, pretty: bool, value: &impl Serialize) -> Result<u8, CliError> {
    write_json(out, value, pretty)?;
    Ok(EXIT_OK)
}

// ---------------------------------------------------------------------------
// Command execution
// ---------------------------------------------------------------------------

pub(crate) async fn run_session(
    global: &GlobalArgs,
    command: SessionCommand,
    out: &mut impl Write,
) -> Result<u8, CliError> {
    let p = global.pretty;
    match command {
        SessionCommand::New(args) => {
            let req = args.into_request()?;
            let c = global.authenticated_client()?;
            emit_ok(out, p, &c.create_session(&req).await?)
        }
        SessionCommand::List { state } => {
            let c = global.authenticated_client()?;
            emit_ok(out, p, &c.list_sessions(state).await?)
        }
        SessionCommand::Show { id } => {
            let c = global.authenticated_client()?;
            emit_ok(out, p, &c.get_session(&id).await?)
        }
        SessionCommand::Update(args) => {
            let options = parse_option_pairs(&args.option)?;
            if options.is_empty() && args.permission_policy.is_none() {
                return Err(bad_arg(
                    "session update requires at least one --option or --permission-policy",
                ));
            }
            let req = UpdateSessionRequest {
                options,
                permission_policy: args.permission_policy,
            };
            let c = global.authenticated_client()?;
            emit_ok(out, p, &c.update_session(&args.id, &req).await?)
        }
        SessionCommand::Stop { id, purge } => {
            let c = global.authenticated_client()?;
            emit_ok(out, p, &c.delete_session(&id, purge).await?)
        }
        SessionCommand::Resume { id, overrides } => {
            let req = ResumeSessionRequest {
                options: parse_option_pairs(&overrides.option)?,
                permission_policy: overrides.permission_policy,
                idle_ttl_secs: overrides.idle_ttl,
                env: parse_env_pairs(&overrides.env)?,
            };
            let c = global.authenticated_client()?;
            emit_ok(out, p, &c.resume_session(&id, &req).await?)
        }
        SessionCommand::Prompt(args) => run_prompt(global, args, out).await,
        SessionCommand::Steer { id, content } => {
            let (text, blocks) = build_content_payload(&content, "steer")?;
            let c = global.authenticated_client()?;
            let res = c.steer_session(&id, &SteerRequest { text, blocks }).await?;
            emit_ok(out, p, &res)
        }
        SessionCommand::Cancel { id } => {
            let c = global.authenticated_client()?;
            emit_ok(out, p, &c.cancel_session(&id).await?)
        }
        SessionCommand::Events(a) => {
            let c = global.authenticated_client()?;
            let res = c.list_events(&a.id, a.after_seq, a.limit, a.raw).await?;
            emit_ok(out, p, &res)
        }
        SessionCommand::Watch(args) => run_watch(global, args, out).await,
    }
}

pub(crate) async fn run_permission(
    global: &GlobalArgs,
    command: PermissionCommand,
    out: &mut impl Write,
) -> Result<u8, CliError> {
    let (args, allow) = match command {
        PermissionCommand::Approve(a) => (a, true),
        PermissionCommand::Deny(a) => (a, false),
    };
    let dec = PermissionDecision {
        option_id: args.option_id,
        allow,
        reason: args.reason,
    };
    let c = global.authenticated_client()?;
    let res = c
        .answer_permission(&args.session_id, &args.req_id, &dec)
        .await?;
    emit_ok(out, global.pretty, &res)
}

pub(crate) async fn run_elicitation(
    global: &GlobalArgs,
    command: ElicitationCommand,
    out: &mut impl Write,
) -> Result<u8, CliError> {
    let (sid, req_id, sub) = match command {
        ElicitationCommand::Submit(a) => {
            let answers = parse_elicitation_answers(
                a.answers.as_deref(),
                a.answers_file.as_deref(),
                &a.field,
            )?;
            let sub = ElicitationSubmission {
                status: ElicitationStatus::Submitted,
                answers,
            };
            (a.session_id, a.req_id, sub)
        }
        ElicitationCommand::Cancel { session_id, req_id } => (
            session_id,
            req_id,
            ElicitationSubmission {
                status: ElicitationStatus::Cancelled,
                answers: BTreeMap::new(),
            },
        ),
    };
    let c = global.authenticated_client()?;
    let res = c.answer_elicitation(&sid, &req_id, &sub).await?;
    emit_ok(out, global.pretty, &res)
}

impl SessionNewArgs {
    fn into_request(self) -> Result<CreateSessionRequest, CliError> {
        let plugin_id = self.plugin.trim().to_string();
        if plugin_id.is_empty() {
            return Err(bad_arg("--plugin must not be empty"));
        }
        Ok(CreateSessionRequest {
            plugin_id,
            cwd: self.cwd,
            options: parse_option_pairs(&self.overrides.option)?,
            model: self.model,
            effort: self.effort,
            mode: self.mode,
            permission_policy: self.overrides.permission_policy,
            idle_ttl_secs: self.overrides.idle_ttl,
            env: parse_env_pairs(&self.overrides.env)?,
        })
    }
}

async fn run_prompt(
    global: &GlobalArgs,
    args: SessionPromptArgs,
    out: &mut impl Write,
) -> Result<u8, CliError> {
    if args.wait && args.timeout == 0 {
        return Err(bad_arg("--timeout must be at least 1 second"));
    }
    let (text, blocks) = build_content_payload(&args.content, "prompt")?;
    let body = SendPromptRequest {
        text,
        blocks,
        queue: !args.no_queue,
    };
    let c = global.authenticated_client()?;
    if !args.wait {
        return emit_ok(out, global.pretty, &c.send_prompt(&args.id, &body).await?);
    }

    let after_seq = c.get_session(&args.id).await?.record.last_seq;
    let enqueued = c.send_prompt(&args.id, &body).await?;
    wait_for_turn(
        &c,
        &args.id,
        enqueued.turn,
        after_seq,
        args.timeout,
        global.pretty,
        out,
    )
    .await
}

async fn wait_for_turn(
    client: &SchedulerClient,
    session_id: &str,
    turn: u64,
    after_seq: u64,
    timeout_secs: u64,
    pretty: bool,
    out: &mut impl Write,
) -> Result<u8, CliError> {
    let resp = client.open_event_stream(session_id, after_seq).await?;
    let mut events = Box::pin(sse::sse_event_stream(Box::pin(resp.bytes_stream())));

    tokio::time::timeout(Duration::from_secs(timeout_secs), async {
        while let Some(item) = events.next().await {
            let ev = item?;
            if let Some(code) =
                handle_wait_event(client, session_id, turn, &ev, pretty, out).await?
            {
                return Ok(code);
            }
        }
        Err(wait_err(
            "stream_closed",
            "event stream ended before the turn finished",
        ))
    })
    .await
    .unwrap_or_else(|_| {
        Err(wait_err(
            "wait_timeout",
            format!("turn {turn} did not finish within {timeout_secs}s"),
        ))
    })
}

async fn handle_wait_event(
    client: &SchedulerClient,
    session_id: &str,
    turn: u64,
    event: &Event,
    pretty: bool,
    out: &mut impl Write,
) -> Result<Option<u8>, CliError> {
    match sse::classify_turn_event(event, turn) {
        TurnEventDisposition::Continue => Ok(None),
        TurnEventDisposition::Completed => {
            let EventBody::TurnFinished { stop_reason, usage } = &event.body else {
                return Ok(None);
            };
            if *stop_reason == StopReason::Cancelled {
                return Err(wait_err(
                    "turn_cancelled",
                    format!("turn {turn} was cancelled"),
                ));
            }
            let payload = WaitOutput::Completed {
                turn,
                stop_reason: *stop_reason,
                usage,
                last_seq: event.seq,
                session: client.get_session(session_id).await.ok(),
            };
            Ok(Some(emit_ok(out, pretty, &payload)?))
        }
        TurnEventDisposition::WaitingPermission => {
            let EventBody::PermissionRequested {
                request_id, kind, ..
            } = &event.body
            else {
                return Ok(None);
            };
            let session = client.get_session(session_id).await?;
            let Some(permission) = find_pending_permission(&session, request_id, kind.as_deref())
            else {
                return Ok(None);
            };
            let payload = WaitOutput::WaitingPermission {
                turn,
                last_seq: event.seq,
                permission,
                session,
            };
            Ok(Some(emit_ok(out, pretty, &payload)?))
        }
        TurnEventDisposition::WaitingInput => {
            let EventBody::ElicitationPending { request_id, .. } = &event.body else {
                return Ok(None);
            };
            let session = client.get_session(session_id).await?;
            let Some(elicitation) = session
                .snapshot
                .pending_elicitation
                .clone()
                .filter(|e| e.request_id == *request_id)
            else {
                return Ok(None);
            };
            let payload = WaitOutput::WaitingInput {
                turn,
                last_seq: event.seq,
                elicitation,
                session,
            };
            Ok(Some(emit_ok(out, pretty, &payload)?))
        }
        TurnEventDisposition::Failed => {
            let (code, message) = match &event.body {
                EventBody::TurnFailed { error, .. } => ("turn_failed", error.clone()),
                EventBody::SessionStopped { reason } => ("session_stopped", reason.clone()),
                EventBody::SessionError { error } => ("session_error", error.clone()),
                _ => ("wait_failed", "turn terminated unexpectedly".into()),
            };
            Err(wait_err(code, message))
        }
    }
}

fn find_pending_permission(
    session: &SessionDetail,
    request_id: &str,
    kind: Option<&str>,
) -> Option<PendingPermissionInfo> {
    let is_read = kind.is_some_and(|k| {
        matches!(
            k.to_ascii_lowercase().as_str(),
            "read" | "search" | "think" | "fetch"
        )
    });
    let auto = matches!(
        session.record.permission_policy,
        PermissionPolicy::AutoApprove | PermissionPolicy::AutoDeny
    ) || (session.record.permission_policy == PermissionPolicy::AutoApproveReads
        && is_read);
    (!auto)
        .then(|| {
            session
                .snapshot
                .pending_permissions
                .iter()
                .find(|p| p.request_id == request_id)
                .cloned()
        })
        .flatten()
}

async fn run_watch(
    global: &GlobalArgs,
    args: SessionWatchArgs,
    out: &mut impl Write,
) -> Result<u8, CliError> {
    if args.timeout == Some(0) {
        return Err(bad_arg("--timeout must be at least 1 second"));
    }
    let c = global.authenticated_client()?;
    let resp = c.open_event_stream(&args.id, args.after_seq).await?;
    let events = Box::pin(sse::sse_event_stream(Box::pin(resp.bytes_stream())));
    let watch = write_watch_events(events, args.until_idle, args.stop_on_wait, out);
    match args.timeout {
        Some(secs) => tokio::time::timeout(Duration::from_secs(secs), watch)
            .await
            .unwrap_or_else(|_| {
                Err(wait_err(
                    "wait_timeout",
                    format!("watch timed out after {secs}s"),
                ))
            }),
        None => watch.await,
    }
}

async fn write_watch_events<S>(
    mut events: S,
    until_idle: bool,
    stop_on_wait: bool,
    out: &mut impl Write,
) -> Result<u8, CliError>
where
    S: Stream<Item = Result<Event, CliError>> + Unpin,
{
    while let Some(item) = events.next().await {
        let event = item?;
        write_json(out, &event, false)?;
        if until_idle && sse::is_turn_terminal(&event) {
            return Ok(match &event.body {
                EventBody::TurnFailed { .. } | EventBody::SessionError { .. } => EXIT_WAIT_FAILED,
                _ => EXIT_OK,
            });
        }
        if stop_on_wait && sse::is_turn_waiting(&event) {
            return Ok(EXIT_OK);
        }
    }
    Ok(EXIT_OK)
}

// ---------------------------------------------------------------------------
// Boundary parsers for options, env, multimodal blocks, and elicitation
// ---------------------------------------------------------------------------

pub(crate) fn parse_env_pairs(pairs: &[String]) -> Result<BTreeMap<String, String>, CliError> {
    parse_kv_map(pairs, "--env", |v| v.to_string())
}

pub(crate) fn parse_option_pairs(pairs: &[String]) -> Result<BTreeMap<String, Value>, CliError> {
    parse_kv_map(pairs, "--option", |v| match v {
        "true" => Value::Bool(true),
        "false" => Value::Bool(false),
        s if s.starts_with(['{', '[']) => {
            serde_json::from_str(s).unwrap_or_else(|_| Value::String(s.to_string()))
        }
        s => Value::String(s.to_string()),
    })
}

fn parse_kv_map<T>(
    pairs: &[String],
    flag: &str,
    convert: impl Fn(&str) -> T,
) -> Result<BTreeMap<String, T>, CliError> {
    pairs
        .iter()
        .map(|p| split_kv(p, flag).map(|(k, v)| (k.to_string(), convert(v))))
        .collect()
}

fn parse_elicitation_answers(
    answers_json: Option<&str>,
    answers_file: Option<&Path>,
    fields: &[String],
) -> Result<BTreeMap<String, Value>, CliError> {
    if answers_json.is_none() && answers_file.is_none() && fields.is_empty() {
        return Err(bad_arg(
            "elicitation submit requires --answers, --answers-file, or at least one --field",
        ));
    }
    let mut map = match (answers_json, answers_file) {
        (Some(inline), None) => parse_json_object(inline, "elicitation answers")?,
        (None, Some(path)) => {
            let raw = read_text_or_stdin(path, "--answers-file")?;
            parse_json_object(&raw, "elicitation answers")?
        }
        (None, None) => BTreeMap::new(),
        (Some(_), Some(_)) => {
            return Err(bad_arg(
                "specify either --answers or --answers-file, not both",
            ));
        }
    };
    for (k, v) in parse_kv_map(fields, "--field", parse_field_value)? {
        map.insert(k, v);
    }
    Ok(map)
}

fn parse_field_value(raw: &str) -> Value {
    match raw {
        "true" => Value::Bool(true),
        "false" => Value::Bool(false),
        "null" => Value::Null,
        s if s.starts_with(['{', '[', '"']) => {
            serde_json::from_str(s).unwrap_or_else(|_| Value::String(s.to_string()))
        }
        s => serde_json::from_str::<serde_json::Number>(s)
            .map(Value::Number)
            .unwrap_or_else(|_| Value::String(s.to_string())),
    }
}

fn split_kv<'a>(pair: &'a str, flag: &str) -> Result<(&'a str, &'a str), CliError> {
    let (key, value) = pair
        .split_once('=')
        .ok_or_else(|| bad_arg(format!("invalid {flag} value '{pair}': expected KEY=VALUE")))?;
    let key = key.trim();
    if key.is_empty() {
        return Err(bad_arg(format!(
            "invalid {flag} value '{pair}': key must not be empty"
        )));
    }
    Ok((key, value))
}

pub(crate) fn detect_image_mime(path: &Path) -> Result<&'static str, CliError> {
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .map(str::to_ascii_lowercase);
    match ext.as_deref() {
        Some("png") => Ok("image/png"),
        Some("jpg" | "jpeg") => Ok("image/jpeg"),
        Some("webp") => Ok("image/webp"),
        Some("gif") => Ok("image/gif"),
        _ => Err(bad_arg(format!(
            "unsupported image format for '{}': expected png, jpg, jpeg, webp, or gif",
            path.display()
        ))),
    }
}

pub(crate) fn build_content_payload(
    content: &ContentInputArgs,
    action: &str,
) -> Result<(Option<String>, Option<Vec<PromptInputBlock>>), CliError> {
    let resolved = match (content.text.as_deref(), content.text_file.as_deref()) {
        (Some(inline), None) => Some(inline.to_string()),
        (None, Some(path)) => Some(read_text_or_stdin(path, "--text-file")?),
        (None, None) => None,
        (Some(_), Some(_)) => {
            return Err(bad_arg(
                "specify either positional text or --text-file, not both",
            ));
        }
    };
    let text = resolved.filter(|t| !t.trim().is_empty());
    if text.is_none() && content.image.is_empty() {
        return Err(bad_arg(format!(
            "{action} requires text or at least one --image"
        )));
    }
    if content.image.is_empty() {
        return Ok((text, None));
    }
    let mut blocks = Vec::with_capacity(content.image.len() + usize::from(text.is_some()));
    if let Some(t) = text {
        blocks.push(PromptInputBlock::Text { text: t });
    }
    for path in &content.image {
        blocks.push(read_image_block(path)?);
    }
    Ok((None, Some(blocks)))
}

fn read_image_block(path: &Path) -> Result<PromptInputBlock, CliError> {
    let mime_type = detect_image_mime(path)?.to_string();
    let bytes = std::fs::read(path)
        .map_err(|e| bad_arg(format!("failed to read image '{}': {e}", path.display())))?;
    if bytes.is_empty() {
        return Err(bad_arg(format!("image file '{}' is empty", path.display())));
    }
    let filename = path.file_name().map(|n| n.to_string_lossy().into_owned());
    Ok(PromptInputBlock::Image {
        mime_type,
        data_base64: BASE64.encode(&bytes),
        filename,
    })
}

#[cfg(test)]
mod tests {
    use std::process::ExitCode;

    use clap::Parser;
    use futures_util::stream;
    use serde_json::json;
    use tempfile::TempDir;

    use super::*;
    use crate::cli::EXIT_ERROR;
    use crate::cli::commands::{Cli, execute};

    fn content(text: Option<&str>, images: Vec<PathBuf>) -> ContentInputArgs {
        ContentInputArgs {
            text: text.map(String::from),
            text_file: None,
            image: images,
        }
    }

    #[test]
    fn parses_session_permission_and_elicitation_commands() {
        for cmd in [
            "eucli-as session new --plugin p1 --cwd /tmp --option temperature=0.2 --model m --effort high --mode code --permission-policy auto_approve --idle-ttl 60 --env A=1",
            "eucli-as session new --agent alias-id --cwd .",
            "eucli-as session list --state waiting_input",
            "eucli-as session show s1",
            "eucli-as session update s1 --option model=mock-fast --option effort=high --permission-policy auto_approve",
            "eucli-as session stop s1 --purge",
            "eucli-as session resume s1 --option mode=plan --idle-ttl 30",
            "eucli-as session prompt s1 hi --image a.png --queue --wait --timeout 15",
            "eucli-as session prompt s1 --image a.png",
            "eucli-as session steer s1 pivot",
            "eucli-as session cancel s1",
            "eucli-as session events s1 --after-seq 3 --limit 50 --raw",
            "eucli-as session watch s1 --until-idle --stop-on-wait --timeout 10",
            "eucli-as permission approve s1 r1 --option-id allow_once --reason ok",
            "eucli-as permission deny s1 r1",
            r#"eucli-as elicitation submit s1 e1 --answers {"a":"b"}"#,
            "eucli-as elicitation submit s1 e1 --field a=b --field ok=true",
            "eucli-as elicitation cancel s1 e1",
        ] {
            Cli::try_parse_from(cmd.split_whitespace()).unwrap_or_else(|e| panic!("{cmd}: {e}"));
        }
    }

    #[test]
    fn parses_options_elicitation_fields_and_multimodal_images() {
        let opts = parse_option_pairs(&["temperature=0.2".into(), "flag=true".into()]).unwrap();
        assert_eq!(
            (&opts["temperature"], &opts["flag"]),
            (&json!("0.2"), &json!(true))
        );
        assert!(parse_option_pairs(&["BROKEN".into()]).is_err());

        let fields = ["env=prod".into(), "confirm=true".into(), "retries=3".into()];
        let ans =
            parse_elicitation_answers(Some(r#"{"name":"a","env":"dev"}"#), None, &fields).unwrap();
        assert_eq!(
            (&ans["name"], &ans["env"], &ans["confirm"], &ans["retries"]),
            (&json!("a"), &json!("prod"), &json!(true), &json!(3))
        );
        assert!(parse_elicitation_answers(None, None, &[]).is_err());

        let tmp = TempDir::new().unwrap();
        let (png, bad) = (tmp.path().join("shot.PNG"), tmp.path().join("doc.pdf"));
        std::fs::write(&png, b"\x89PNG\r\n\x1a\npayload").unwrap();
        std::fs::write(&bad, b"pdf").unwrap();
        let (text, blocks) =
            build_content_payload(&content(Some("inspect"), vec![png]), "prompt").unwrap();
        assert!(text.is_none() && blocks.unwrap().len() == 2);
        assert!(build_content_payload(&content(None, vec![bad]), "prompt").is_err());
        assert!(build_content_payload(&content(Some("   "), vec![]), "prompt").is_err());
    }

    #[tokio::test]
    async fn watch_stops_on_waiting_input_and_empty_prompt_fails_early() {
        let elic: Event = serde_json::from_value(json!({
            "v": 1, "seq": 1, "ts": "2026-12-27T00:00:00Z", "session_id": "s1", "turn": 1,
            "type": "elicitation.pending", "request_id": "e1", "title": "Confirm",
            "fields": [], "expires_at": "2026-12-27T01:00:00Z"
        }))
        .unwrap();
        let mut out = Vec::new();
        let code = write_watch_events(stream::iter(vec![Ok(elic)]), true, true, &mut out)
            .await
            .unwrap();
        assert_eq!(code, EXIT_OK);
        assert!(
            String::from_utf8(out)
                .unwrap()
                .contains("elicitation.pending")
        );

        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = execute(["eucli-as", "session", "prompt", "s1"], &mut out, &mut err).await;
        assert_eq!(code, ExitCode::from(EXIT_ERROR));
        assert!(out.is_empty());
        assert_eq!(
            serde_json::from_slice::<Value>(&err).unwrap()["code"],
            "invalid_argument"
        );
    }
}
