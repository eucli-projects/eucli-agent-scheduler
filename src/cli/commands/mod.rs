//! `eucli-as` command surface: `clap` definitions and command execution.
//!
//! [`execute`] is the single entry point shared by the binary and the unit
//! tests. Every command emits exactly one JSON document on stdout — except
//! `watch`, which streams one compact JSON event per line (NDJSON) — and every
//! failure is reported through the unified [`CliError`] error object with exit
//! code `1`, or `2` for wait failures.

mod args;
#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use clap::Parser;
use clap::error::ErrorKind;
use futures_util::{Stream, StreamExt};
use serde_json::json;

use crate::driver::PermissionDecision;
use crate::event::{Event, EventBody, StopReason};
use crate::manager::CreateSessionParams;

use super::config::{self, ClientOverrides, ResolvedConnection};
use super::http::SchedulerClient;
use super::sse;
use super::{CliError, EXIT_OK, EXIT_WAIT_FAILED, write_json};

pub use self::args::Cli;
use self::args::{
    ClientCommand, ClientTarget, Commands, EventsArgs, PermissionAnswerArgs, PromptArgs,
    SessionCommand, SessionNewArgs, WatchArgs,
};

// ---------------------------------------------------------------------------
// Global options and connection resolution
// ---------------------------------------------------------------------------

/// Global flags plus the config-file location they resolve to.
struct GlobalArgs {
    config_path: Option<PathBuf>,
    server: Option<String>,
    api_key: Option<String>,
    pretty: bool,
}

impl Cli {
    /// Split the parsed command line into global options and the subcommand.
    fn split(self) -> (GlobalArgs, Commands) {
        (
            GlobalArgs {
                config_path: self.config,
                server: self.server,
                api_key: self.key,
                pretty: self.pretty,
            },
            self.command,
        )
    }
}

impl GlobalArgs {
    fn overrides(&self) -> ClientOverrides {
        ClientOverrides {
            config_path: self.config_path.clone(),
            server: self.server.clone(),
            api_key: self.api_key.clone(),
        }
    }

    /// Resolve server URL and API key through the shared precedence chain.
    fn resolve(&self) -> Result<ResolvedConnection, CliError> {
        config::resolve_connection(&self.overrides())
    }

    /// Client for public endpoints (`ping`).
    fn client(&self) -> Result<SchedulerClient, CliError> {
        let connection = self.resolve()?;
        SchedulerClient::new(connection.server, connection.api_key)
    }

    /// Client for `/v1/*` endpoints, failing early when no API key is known.
    fn authenticated_client(&self) -> Result<SchedulerClient, CliError> {
        let connection = self.resolve()?;
        connection.require_api_key()?;
        SchedulerClient::new(connection.server, connection.api_key)
    }

    /// Config file used by `client set` / `client show`.
    fn config_path(&self) -> PathBuf {
        self.config_path
            .clone()
            .unwrap_or_else(config::default_config_path)
    }
}

// ---------------------------------------------------------------------------
// Execution entry points
// ---------------------------------------------------------------------------

/// Parse `args` and run one `eucli-as` invocation, writing stdout to `out`.
pub async fn execute(
    args: impl IntoIterator<Item = impl Into<OsString> + Clone>,
    out: &mut impl Write,
) -> ExitCode {
    let cli = match Cli::try_parse_from(args) {
        Ok(cli) => cli,
        Err(err) => return render_parse_error(&err, out),
    };

    let (global, command) = cli.split();
    let pretty = global.pretty;
    match run(command, &global, out).await {
        Ok(code) => ExitCode::from(code),
        Err(err) => {
            let _ = write_json(out, &err.to_error_json(), pretty);
            ExitCode::from(err.exit_code())
        }
    }
}

/// Run `eucli-as` from the process environment, writing to stdout.
pub async fn run_from_env() -> ExitCode {
    let mut stdout = std::io::stdout();
    execute(std::env::args_os(), &mut stdout).await
}

/// Map a `clap` failure onto the CLI contract: help and version pass through
/// as plain text, everything else becomes a JSON error with exit code `1`.
fn render_parse_error(err: &clap::Error, out: &mut impl Write) -> ExitCode {
    match err.kind() {
        ErrorKind::DisplayHelp | ErrorKind::DisplayVersion => {
            let _ = out.write_all(err.render().to_string().as_bytes());
            let _ = out.flush();
            ExitCode::SUCCESS
        }
        _ => {
            let error = CliError::InvalidArgument(err.render().to_string().trim_end().to_string());
            let _ = write_json(out, &error.to_error_json(), false);
            ExitCode::from(error.exit_code())
        }
    }
}

async fn run(command: Commands, global: &GlobalArgs, out: &mut impl Write) -> Result<u8, CliError> {
    match command {
        Commands::Client { command } => run_client(global, command, out),
        Commands::Ping => run_ping(global, out).await,
        Commands::Agents => run_agents(global, out).await,
        Commands::Session { command } => run_session(global, command, out).await,
        Commands::Prompt(args) => run_prompt(global, args, out).await,
        Commands::Cancel { session_id } => run_cancel(global, &session_id, out).await,
        Commands::Approve(args) => run_permission_answer(global, args, true, out).await,
        Commands::Deny(args) => run_permission_answer(global, args, false, out).await,
        Commands::Events(args) => run_events(global, args, out).await,
        Commands::Watch(args) => run_watch(global, args, out).await,
    }
}

// ---------------------------------------------------------------------------
// Local configuration commands
// ---------------------------------------------------------------------------

fn run_client(
    global: &GlobalArgs,
    command: ClientCommand,
    out: &mut impl Write,
) -> Result<u8, CliError> {
    let path = global.config_path();
    let cfg = match command {
        ClientCommand::Set { target } => {
            let mut cfg = config::load_config_file(&path)?;
            match target {
                ClientTarget::Server { url } => {
                    cfg.server = Some(config::normalize_server_url(&url)?);
                }
                ClientTarget::Key { key } => {
                    let key = key.trim();
                    if key.is_empty() {
                        return Err(CliError::InvalidArgument(
                            "API key must not be empty".to_string(),
                        ));
                    }
                    cfg.api_key = Some(key.to_string());
                }
            }
            config::save_config_file(&path, &cfg)?;
            cfg
        }
        ClientCommand::Show => config::load_config_file(&path)?,
    };

    let view = config::build_config_view(path, &cfg);
    write_json(out, &view, global.pretty)?;
    Ok(EXIT_OK)
}

// ---------------------------------------------------------------------------
// Server commands
// ---------------------------------------------------------------------------

async fn run_ping(global: &GlobalArgs, out: &mut impl Write) -> Result<u8, CliError> {
    let health = global.client()?.health().await?;
    write_json(out, &health, global.pretty)?;
    Ok(EXIT_OK)
}

async fn run_agents(global: &GlobalArgs, out: &mut impl Write) -> Result<u8, CliError> {
    let agents = global.authenticated_client()?.list_agents().await?;
    write_json(out, &agents, global.pretty)?;
    Ok(EXIT_OK)
}

async fn run_session(
    global: &GlobalArgs,
    command: SessionCommand,
    out: &mut impl Write,
) -> Result<u8, CliError> {
    match command {
        SessionCommand::New(args) => {
            // Parse the request body before touching the network so malformed
            // arguments fail fast, even without usable credentials.
            let params = args.into_params()?;
            let detail = global
                .authenticated_client()?
                .create_session(&params)
                .await?;
            write_json(out, &detail, global.pretty)?;
        }
        SessionCommand::List { state } => {
            let sessions = global.authenticated_client()?.list_sessions(state).await?;
            write_json(out, &sessions, global.pretty)?;
        }
        SessionCommand::Show { id } => {
            let detail = global.authenticated_client()?.get_session(&id).await?;
            write_json(out, &detail, global.pretty)?;
        }
        SessionCommand::Stop { id, purge } => {
            let result = global
                .authenticated_client()?
                .delete_session(&id, purge)
                .await?;
            write_json(out, &result, global.pretty)?;
        }
    }
    Ok(EXIT_OK)
}

impl SessionNewArgs {
    fn into_params(self) -> Result<CreateSessionParams, CliError> {
        let env = parse_env_pairs(self.env)?;
        Ok(CreateSessionParams {
            agent: self.agent,
            cwd: self.cwd,
            name: self.name,
            model: self.model,
            effort: self.effort,
            mode: self.mode,
            permission_policy: self.policy,
            idle_ttl_secs: self.idle_ttl,
            env,
        })
    }
}

/// Split repeated `--env KEY=VALUE` pairs at the first `=`.
fn parse_env_pairs(pairs: Vec<String>) -> Result<BTreeMap<String, String>, CliError> {
    let mut env = BTreeMap::new();
    for pair in pairs {
        let Some((key, value)) = pair.split_once('=') else {
            return Err(CliError::InvalidArgument(format!(
                "invalid --env value '{pair}': expected KEY=VALUE"
            )));
        };
        let key = key.trim();
        if key.is_empty() {
            return Err(CliError::InvalidArgument(format!(
                "invalid --env value '{pair}': key must not be empty"
            )));
        }
        env.insert(key.to_string(), value.to_string());
    }
    Ok(env)
}

async fn run_prompt(
    global: &GlobalArgs,
    args: PromptArgs,
    out: &mut impl Write,
) -> Result<u8, CliError> {
    let client = global.authenticated_client()?;
    let queue = !args.no_queue;

    if !args.wait {
        let enqueued = client
            .send_prompt(&args.session_id, &args.text, queue)
            .await?;
        write_json(out, &enqueued, global.pretty)?;
        return Ok(EXIT_OK);
    }

    // Record the cursor before sending so the wait cannot mix in events from
    // earlier turns, and capture the turn id assigned to this prompt.
    let after_seq = client.get_session(&args.session_id).await?.record.last_seq;
    let enqueued = client
        .send_prompt(&args.session_id, &args.text, queue)
        .await?;
    wait_for_turn(
        &client,
        &args.session_id,
        enqueued.turn,
        after_seq,
        args.timeout,
        global.pretty,
        out,
    )
    .await
}

/// Follow the event stream until `target_turn` terminates.
async fn wait_for_turn(
    client: &SchedulerClient,
    session_id: &str,
    target_turn: u64,
    after_seq: u64,
    timeout_secs: u64,
    pretty: bool,
    out: &mut impl Write,
) -> Result<u8, CliError> {
    let response = client.open_event_stream(session_id, after_seq).await?;
    let mut events = Box::pin(sse::sse_event_stream(Box::pin(response.bytes_stream())));

    let waited = tokio::time::timeout(Duration::from_secs(timeout_secs), async {
        while let Some(item) = events.next().await {
            let event = item?;
            match &event.body {
                EventBody::TurnFinished { stop_reason, usage }
                    if event.turn == Some(target_turn) =>
                {
                    let session = client.get_session(session_id).await.ok();
                    write_json(
                        out,
                        &json!({
                            "turn": target_turn,
                            "stop_reason": stop_reason,
                            "usage": usage,
                            "last_seq": event.seq,
                            "session": session,
                        }),
                        pretty,
                    )?;
                    return if *stop_reason == StopReason::Cancelled {
                        Err(CliError::WaitFailed {
                            code: "turn_cancelled".to_string(),
                            message: format!("turn {target_turn} was cancelled"),
                        })
                    } else {
                        Ok(EXIT_OK)
                    };
                }
                EventBody::TurnFailed { error, .. } if event.turn == Some(target_turn) => {
                    return Err(CliError::WaitFailed {
                        code: "turn_failed".to_string(),
                        message: error.clone(),
                    });
                }
                EventBody::SessionStopped { reason } => {
                    return Err(CliError::WaitFailed {
                        code: "session_stopped".to_string(),
                        message: reason.clone(),
                    });
                }
                EventBody::SessionError { error } => {
                    return Err(CliError::WaitFailed {
                        code: "session_error".to_string(),
                        message: error.clone(),
                    });
                }
                _ => {}
            }
        }
        Err(CliError::WaitFailed {
            code: "stream_closed".to_string(),
            message: "event stream ended before the turn finished".to_string(),
        })
    })
    .await;

    match waited {
        Ok(result) => result,
        Err(_) => Err(CliError::WaitFailed {
            code: "wait_timeout".to_string(),
            message: format!("turn {target_turn} did not finish within {timeout_secs}s"),
        }),
    }
}

async fn run_cancel(
    global: &GlobalArgs,
    session_id: &str,
    out: &mut impl Write,
) -> Result<u8, CliError> {
    let cancelled = global
        .authenticated_client()?
        .cancel_session(session_id)
        .await?;
    write_json(out, &cancelled, global.pretty)?;
    Ok(EXIT_OK)
}

async fn run_permission_answer(
    global: &GlobalArgs,
    args: PermissionAnswerArgs,
    allow: bool,
    out: &mut impl Write,
) -> Result<u8, CliError> {
    let decision = PermissionDecision {
        allow,
        option_id: args.option,
    };
    let answered = global
        .authenticated_client()?
        .answer_permission(&args.session_id, &args.req_id, &decision)
        .await?;
    write_json(out, &answered, global.pretty)?;
    Ok(EXIT_OK)
}

async fn run_events(
    global: &GlobalArgs,
    args: EventsArgs,
    out: &mut impl Write,
) -> Result<u8, CliError> {
    let events = global
        .authenticated_client()?
        .list_events(&args.session_id, args.after_seq, args.limit, args.raw)
        .await?;
    write_json(out, &events, global.pretty)?;
    Ok(EXIT_OK)
}

async fn run_watch(
    global: &GlobalArgs,
    args: WatchArgs,
    out: &mut impl Write,
) -> Result<u8, CliError> {
    let client = global.authenticated_client()?;
    let response = client
        .open_event_stream(&args.session_id, args.after_seq)
        .await?;
    let events = Box::pin(sse::sse_event_stream(Box::pin(response.bytes_stream())));
    let watch = write_watch_events(events, args.until_idle, out);

    match args.timeout {
        Some(secs) => match tokio::time::timeout(Duration::from_secs(secs), watch).await {
            Ok(result) => result,
            Err(_) => Err(CliError::WaitFailed {
                code: "wait_timeout".to_string(),
                message: format!("watch timed out after {secs}s without a terminal event"),
            }),
        },
        None => watch.await,
    }
}

/// Emit every event as one compact JSON line until EOF or a terminal event.
///
/// `TurnFailed` / `SessionError` end the watch with exit code `2`;
/// `TurnFinished` / `SessionStopped` and a plain EOF end it with `0`.
async fn write_watch_events<S>(
    mut events: S,
    until_idle: bool,
    out: &mut impl Write,
) -> Result<u8, CliError>
where
    S: Stream<Item = Result<Event, CliError>> + Unpin,
{
    while let Some(item) = events.next().await {
        let event = item?;
        write_json(out, &event, false)?;
        if until_idle && sse::is_turn_terminal(&event) {
            return Ok(watch_exit_code(&event));
        }
    }
    Ok(EXIT_OK)
}

/// Exit code for a terminal event observed by `watch --until-idle`.
fn watch_exit_code(event: &Event) -> u8 {
    match &event.body {
        EventBody::TurnFailed { .. } | EventBody::SessionError { .. } => EXIT_WAIT_FAILED,
        _ => EXIT_OK,
    }
}
