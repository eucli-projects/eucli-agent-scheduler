//! `eucli-as` command surface: `clap` definitions and command execution.
//!
//! [`execute`] is the single entry point shared by the binary and the unit
//! tests. Every command emits exactly one JSON document on stdout — except
//! `watch`, which streams one compact JSON event per line (NDJSON) — and every
//! failure is reported through the unified [`CliError`] error object with exit
//! code `1`, or `2` for wait failures.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use clap::error::ErrorKind;
use clap::{Args, Parser, Subcommand};
use futures_util::{Stream, StreamExt};
use serde_json::json;

use crate::driver::PermissionDecision;
use crate::event::{Event, EventBody, PermissionPolicy, SessionState, StopReason};
use crate::manager::CreateSessionParams;

use super::config::{self, ClientOverrides, ResolvedConnection};
use super::http::SchedulerClient;
use super::sse;
use super::{CliError, EXIT_OK, EXIT_WAIT_FAILED, write_json};

/// Default upper bound for `prompt --wait`, in seconds.
const DEFAULT_WAIT_TIMEOUT_SECS: u64 = 300;
/// Default page size for `events`.
const DEFAULT_EVENTS_LIMIT: usize = 200;

// ---------------------------------------------------------------------------
// Command-line grammar
// ---------------------------------------------------------------------------

/// `eucli-as` argument grammar.
#[derive(Debug, Parser)]
#[command(
    name = "eucli-as",
    version,
    about = "Command-line client for the eucli-agent-scheduler HTTP/SSE API",
    long_about = None
)]
pub struct Cli {
    /// Local client config file to read and write.
    #[arg(long, global = true, value_name = "PATH")]
    config: Option<PathBuf>,
    /// Scheduler base URL, e.g. http://127.0.0.1:9380.
    #[arg(long, global = true, value_name = "URL")]
    server: Option<String>,
    /// Bearer API key.
    #[arg(long, global = true, value_name = "KEY")]
    key: Option<String>,
    /// Indent JSON output (watch always emits compact NDJSON).
    #[arg(long, global = true)]
    pretty: bool,
    #[command(subcommand)]
    command: Commands,
}

/// Top-level subcommands.
#[derive(Debug, Subcommand)]
enum Commands {
    /// Manage the local config file (never contacts the server).
    Client {
        #[command(subcommand)]
        command: ClientCommand,
    },
    /// Check server health.
    Ping,
    /// List registered agents.
    Agents,
    /// Create, list, inspect, and stop sessions.
    Session {
        #[command(subcommand)]
        command: SessionCommand,
    },
    /// Send a prompt, optionally waiting for the prompted turn to finish.
    Prompt(PromptArgs),
    /// Cancel the running turn of a session.
    Cancel {
        #[arg(value_name = "SESSION_ID")]
        session_id: String,
    },
    /// Allow a pending permission request.
    Approve(PermissionAnswerArgs),
    /// Deny a pending permission request.
    Deny(PermissionAnswerArgs),
    /// Print persisted session events.
    Events(EventsArgs),
    /// Stream session events as NDJSON until EOF or a terminal event.
    Watch(WatchArgs),
}

/// `client` subcommands.
#[derive(Debug, Subcommand)]
enum ClientCommand {
    /// Persist one value in the local config file.
    Set {
        #[command(subcommand)]
        target: ClientTarget,
    },
    /// Show the local config with the API key masked.
    Show,
}

/// Fields writable through `client set`.
#[derive(Debug, Subcommand)]
enum ClientTarget {
    /// Set the scheduler base URL.
    Server {
        #[arg(value_name = "URL")]
        url: String,
    },
    /// Set the Bearer API key.
    Key {
        #[arg(value_name = "KEY")]
        key: String,
    },
}

/// `session` subcommands.
#[derive(Debug, Subcommand)]
enum SessionCommand {
    /// Create a session.
    New(SessionNewArgs),
    /// List sessions, optionally filtered by state.
    List {
        #[arg(long, value_name = "STATE", value_parser = parse_session_state)]
        state: Option<SessionState>,
    },
    /// Show one session's record, snapshot, and queue depth.
    Show {
        #[arg(value_name = "ID")]
        id: String,
    },
    /// Stop a session, optionally purging its stored events.
    Stop {
        #[arg(value_name = "ID")]
        id: String,
        /// Delete the session and its events instead of only stopping it.
        #[arg(long)]
        purge: bool,
    },
}

/// Arguments of `session new`.
#[derive(Debug, Args)]
struct SessionNewArgs {
    /// Registered agent id.
    #[arg(long, value_name = "AGENT")]
    agent: String,
    /// Working directory for the agent process.
    #[arg(long, value_name = "PATH")]
    cwd: PathBuf,
    #[arg(long, value_name = "NAME")]
    name: Option<String>,
    #[arg(long, value_name = "MODEL")]
    model: Option<String>,
    #[arg(long, value_name = "EFFORT")]
    effort: Option<String>,
    #[arg(long, value_name = "MODE")]
    mode: Option<String>,
    /// Permission policy for tool calls.
    #[arg(long, value_name = "POLICY", value_parser = parse_permission_policy)]
    policy: Option<PermissionPolicy>,
    #[arg(long, value_name = "SECS")]
    idle_ttl: Option<u64>,
    /// Extra environment variable for the agent process (repeatable).
    #[arg(long = "env", value_name = "KEY=VALUE")]
    env: Vec<String>,
}

/// Arguments of `prompt`.
#[derive(Debug, Args)]
struct PromptArgs {
    #[arg(value_name = "SESSION_ID")]
    session_id: String,
    #[arg(value_name = "TEXT")]
    text: String,
    /// Reject the prompt instead of queueing it while the session is busy.
    #[arg(long)]
    no_queue: bool,
    /// Block until the prompted turn finishes.
    #[arg(long)]
    wait: bool,
    /// Seconds to wait for that turn.
    #[arg(long, value_name = "SECS", default_value_t = DEFAULT_WAIT_TIMEOUT_SECS)]
    timeout: u64,
}

/// Arguments shared by `approve` and `deny`.
#[derive(Debug, Args)]
struct PermissionAnswerArgs {
    #[arg(value_name = "SESSION_ID")]
    session_id: String,
    #[arg(value_name = "REQ_ID")]
    req_id: String,
    /// Permission option id reported by the server.
    #[arg(long, value_name = "OPTION_ID")]
    option: Option<String>,
}

/// Arguments of `events`.
#[derive(Debug, Args)]
struct EventsArgs {
    #[arg(value_name = "SESSION_ID")]
    session_id: String,
    #[arg(long, value_name = "N", default_value_t = 0)]
    after_seq: u64,
    #[arg(long, value_name = "N", default_value_t = DEFAULT_EVENTS_LIMIT)]
    limit: usize,
    /// Include raw ACP payloads.
    #[arg(long)]
    raw: bool,
}

/// Arguments of `watch`.
#[derive(Debug, Args)]
struct WatchArgs {
    #[arg(value_name = "SESSION_ID")]
    session_id: String,
    #[arg(long, value_name = "N", default_value_t = 0)]
    after_seq: u64,
    /// Exit as soon as the turn or session terminates.
    #[arg(long)]
    until_idle: bool,
    /// Exit with code 2 after this many seconds without a terminal event.
    #[arg(long, value_name = "SECS")]
    timeout: Option<u64>,
}

fn parse_session_state(raw: &str) -> Result<SessionState, String> {
    raw.parse()
}

fn parse_permission_policy(raw: &str) -> Result<PermissionPolicy, String> {
    raw.parse()
}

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

async fn run(
    command: Commands,
    global: &GlobalArgs,
    out: &mut impl Write,
) -> Result<u8, CliError> {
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
                EventBody::TurnFinished {
                    stop_reason,
                    usage,
                } if event.turn == Some(target_turn) => {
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
    let response = client.open_event_stream(&args.session_id, args.after_seq).await?;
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

// ---------------------------------------------------------------------------
// Unit tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::path::Path;

    use tempfile::TempDir;

    use super::*;
    use crate::cli::{EXIT_ERROR, EXIT_WAIT_FAILED};

    fn parse(args: &[&str]) -> Cli {
        Cli::try_parse_from(args).expect("arguments must parse")
    }

    #[test]
    fn parses_all_subcommands_and_global_flags() {
        // Global flags before the subcommand.
        let cli = parse(&[
            "eucli-as",
            "--config",
            "client.json",
            "--server",
            "http://127.0.0.1:9380",
            "--key",
            "secret",
            "--pretty",
            "ping",
        ]);
        assert_eq!(cli.config.as_deref(), Some(Path::new("client.json")));
        assert_eq!(cli.server.as_deref(), Some("http://127.0.0.1:9380"));
        assert_eq!(cli.key.as_deref(), Some("secret"));
        assert!(cli.pretty);
        assert!(matches!(cli.command, Commands::Ping));

        // Global flags after the subcommand reach the same fields.
        let cli = parse(&[
            "eucli-as",
            "agents",
            "--pretty",
            "--server",
            "http://127.0.0.1:9380",
        ]);
        assert!(cli.pretty);
        assert_eq!(cli.server.as_deref(), Some("http://127.0.0.1:9380"));
        assert!(matches!(cli.command, Commands::Agents));

        // `client set server|key` and `client show`.
        let cli = parse(&[
            "eucli-as",
            "client",
            "set",
            "server",
            "https://scheduler.example",
        ]);
        match cli.command {
            Commands::Client {
                command: ClientCommand::Set {
                    target: ClientTarget::Server { url },
                },
            } => assert_eq!(url, "https://scheduler.example"),
            other => panic!("unexpected command: {other:?}"),
        }

        let cli = parse(&["eucli-as", "client", "set", "key", "abc123"]);
        match cli.command {
            Commands::Client {
                command:
                    ClientCommand::Set {
                        target: ClientTarget::Key { key },
                    },
            } => assert_eq!(key, "abc123"),
            other => panic!("unexpected command: {other:?}"),
        }

        let cli = parse(&["eucli-as", "client", "show"]);
        assert!(matches!(
            cli.command,
            Commands::Client {
                command: ClientCommand::Show
            }
        ));

        // `session new` with every optional flag.
        let cli = parse(&[
            "eucli-as",
            "session",
            "new",
            "--agent",
            "mock-acp",
            "--cwd",
            "/tmp/work",
            "--name",
            "demo",
            "--model",
            "gpt-5",
            "--effort",
            "high",
            "--mode",
            "accept_edits",
            "--policy",
            "auto_approve",
            "--idle-ttl",
            "30",
            "--env",
            "A=1",
            "--env",
            "B=2",
        ]);
        match cli.command {
            Commands::Session {
                command: SessionCommand::New(args),
            } => {
                assert_eq!(args.agent, "mock-acp");
                assert_eq!(args.cwd, PathBuf::from("/tmp/work"));
                assert_eq!(args.name.as_deref(), Some("demo"));
                assert_eq!(args.model.as_deref(), Some("gpt-5"));
                assert_eq!(args.effort.as_deref(), Some("high"));
                assert_eq!(args.mode.as_deref(), Some("accept_edits"));
                assert_eq!(args.policy, Some(PermissionPolicy::AutoApprove));
                assert_eq!(args.idle_ttl, Some(30));
                assert_eq!(args.env, vec!["A=1".to_string(), "B=2".to_string()]);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        // Defaults of `session new` stay empty.
        let cli = parse(&[
            "eucli-as", "session", "new", "--agent", "mock-acp", "--cwd", ".",
        ]);
        match cli.command {
            Commands::Session {
                command: SessionCommand::New(args),
            } => {
                assert_eq!(args.name, None);
                assert_eq!(args.model, None);
                assert_eq!(args.effort, None);
                assert_eq!(args.mode, None);
                assert_eq!(args.policy, None);
                assert_eq!(args.idle_ttl, None);
                assert!(args.env.is_empty());
            }
            other => panic!("unexpected command: {other:?}"),
        }

        // `session list|show|stop`.
        let cli = parse(&[
            "eucli-as",
            "session",
            "list",
            "--state",
            "waiting_permission",
        ]);
        match cli.command {
            Commands::Session {
                command: SessionCommand::List { state },
            } => assert_eq!(state, Some(SessionState::WaitingPermission)),
            other => panic!("unexpected command: {other:?}"),
        }
        let cli = parse(&["eucli-as", "session", "list"]);
        match cli.command {
            Commands::Session {
                command: SessionCommand::List { state },
            } => assert_eq!(state, None),
            other => panic!("unexpected command: {other:?}"),
        }

        let cli = parse(&["eucli-as", "session", "show", "sess-1"]);
        match cli.command {
            Commands::Session {
                command: SessionCommand::Show { id },
            } => assert_eq!(id, "sess-1"),
            other => panic!("unexpected command: {other:?}"),
        }

        let cli = parse(&["eucli-as", "session", "stop", "sess-1", "--purge"]);
        match cli.command {
            Commands::Session {
                command: SessionCommand::Stop { id, purge },
            } => {
                assert_eq!(id, "sess-1");
                assert!(purge);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        // `prompt` defaults to queueing with a 300s wait budget.
        let cli = parse(&["eucli-as", "prompt", "sess-1", "hello"]);
        match cli.command {
            Commands::Prompt(args) => {
                assert_eq!(args.session_id, "sess-1");
                assert_eq!(args.text, "hello");
                assert!(!args.no_queue);
                assert!(!args.wait);
                assert_eq!(args.timeout, DEFAULT_WAIT_TIMEOUT_SECS);
            }
            other => panic!("unexpected command: {other:?}"),
        }
        let cli = parse(&[
            "eucli-as",
            "prompt",
            "sess-1",
            "hello",
            "--no-queue",
            "--wait",
            "--timeout",
            "5",
        ]);
        match cli.command {
            Commands::Prompt(args) => {
                assert!(args.no_queue);
                assert!(args.wait);
                assert_eq!(args.timeout, 5);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        // `cancel`.
        let cli = parse(&["eucli-as", "cancel", "sess-1"]);
        match cli.command {
            Commands::Cancel { session_id } => assert_eq!(session_id, "sess-1"),
            other => panic!("unexpected command: {other:?}"),
        }

        // `approve` / `deny`.
        let cli = parse(&["eucli-as", "approve", "sess-1", "req-1", "--option", "allow"]);
        match cli.command {
            Commands::Approve(args) => {
                assert_eq!(args.session_id, "sess-1");
                assert_eq!(args.req_id, "req-1");
                assert_eq!(args.option.as_deref(), Some("allow"));
            }
            other => panic!("unexpected command: {other:?}"),
        }
        let cli = parse(&["eucli-as", "deny", "sess-1", "req-1"]);
        match cli.command {
            Commands::Deny(args) => {
                assert_eq!(args.session_id, "sess-1");
                assert_eq!(args.req_id, "req-1");
                assert_eq!(args.option, None);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        // `events` defaults.
        let cli = parse(&["eucli-as", "events", "sess-1"]);
        match cli.command {
            Commands::Events(args) => {
                assert_eq!(args.session_id, "sess-1");
                assert_eq!(args.after_seq, 0);
                assert_eq!(args.limit, DEFAULT_EVENTS_LIMIT);
                assert!(!args.raw);
            }
            other => panic!("unexpected command: {other:?}"),
        }
        let cli = parse(&[
            "eucli-as", "events", "sess-1", "--after-seq", "7", "--limit", "5", "--raw",
        ]);
        match cli.command {
            Commands::Events(args) => {
                assert_eq!(args.after_seq, 7);
                assert_eq!(args.limit, 5);
                assert!(args.raw);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        // `watch` defaults and flags.
        let cli = parse(&["eucli-as", "watch", "sess-1"]);
        match cli.command {
            Commands::Watch(args) => {
                assert_eq!(args.session_id, "sess-1");
                assert_eq!(args.after_seq, 0);
                assert!(!args.until_idle);
                assert_eq!(args.timeout, None);
            }
            other => panic!("unexpected command: {other:?}"),
        }
        let cli = parse(&[
            "eucli-as",
            "watch",
            "sess-1",
            "--after-seq",
            "3",
            "--until-idle",
            "--timeout",
            "9",
        ]);
        match cli.command {
            Commands::Watch(args) => {
                assert_eq!(args.after_seq, 3);
                assert!(args.until_idle);
                assert_eq!(args.timeout, Some(9));
            }
            other => panic!("unexpected command: {other:?}"),
        }

        // Unknown flag values are rejected by the value parsers.
        assert!(
            Cli::try_parse_from([
                "eucli-as",
                "session",
                "new",
                "--agent",
                "a",
                "--cwd",
                ".",
                "--policy",
                "bogus",
            ])
            .is_err()
        );
        assert!(
            Cli::try_parse_from(["eucli-as", "session", "list", "--state", "bogus"]).is_err()
        );

        // The service-profile coupling is gone from the grammar: `--profile`
        // and `client set profile` are no longer accepted.
        assert!(
            Cli::try_parse_from(["eucli-as", "--profile", "profile.json", "ping"]).is_err()
        );
        assert!(
            Cli::try_parse_from(["eucli-as", "client", "set", "profile", "profile.json"]).is_err()
        );
    }

    #[tokio::test]
    async fn rejects_malformed_env_kv_pairs() {
        assert!(parse_env_pairs(vec![]).unwrap().is_empty());

        assert!(matches!(
            parse_env_pairs(vec!["NO_EQUALS".to_string()]),
            Err(CliError::InvalidArgument(message)) if message.contains("KEY=VALUE")
        ));
        assert!(matches!(
            parse_env_pairs(vec!["=value".to_string()]),
            Err(CliError::InvalidArgument(message)) if message.contains("key must not be empty")
        ));
        assert!(matches!(
            parse_env_pairs(vec!["   =value".to_string()]),
            Err(CliError::InvalidArgument(_))
        ));

        // Values may contain further `=` and later duplicates win.
        let env = parse_env_pairs(vec![
            "A=1".to_string(),
            "B=x=y".to_string(),
            "A=2".to_string(),
        ])
        .unwrap();
        assert_eq!(env.len(), 2);
        assert_eq!(env["A"], "2");
        assert_eq!(env["B"], "x=y");

        // The same validation runs before any network access.
        let mut out = Vec::new();
        let code = execute(
            [
                "eucli-as",
                "session",
                "new",
                "--agent",
                "mock-acp",
                "--cwd",
                ".",
                "--env",
                "BROKEN",
            ],
            &mut out,
        )
        .await;
        assert_eq!(code, ExitCode::from(EXIT_ERROR));
        let error: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(error["status"], "failed");
        assert_eq!(error["code"], "invalid_argument");
    }

    #[tokio::test]
    async fn client_set_and_show_commands_output_masked_json() {
        let tmp = TempDir::new().unwrap();
        let config_path = tmp.path().join("client.json");
        let config_arg = config_path.to_str().unwrap();

        let mut out = Vec::new();
        let code = execute(
            [
                "eucli-as",
                "--config",
                config_arg,
                "client",
                "set",
                "server",
                "  http://127.0.0.1:9380/  ",
            ],
            &mut out,
        )
        .await;
        assert_eq!(code, ExitCode::SUCCESS);
        let view: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(view["server"], "http://127.0.0.1:9380");
        assert_eq!(view["has_api_key"], false);
        assert_eq!(view["config_path"], config_arg);
        assert!(view.get("api_key_preview").is_none());

        let mut out = Vec::new();
        let code = execute(
            [
                "eucli-as",
                "--config",
                config_arg,
                "client",
                "set",
                "key",
                "super-secret-key",
            ],
            &mut out,
        )
        .await;
        assert_eq!(code, ExitCode::SUCCESS);
        let view: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(view["has_api_key"], true);
        assert_eq!(view["api_key_preview"], "supe...-key");
        assert!(!String::from_utf8_lossy(&out).contains("super-secret-key"));

        // `client show` reflects everything persisted so far, still masked.
        let mut out = Vec::new();
        let code = execute(
            ["eucli-as", "--config", config_arg, "client", "show"],
            &mut out,
        )
        .await;
        assert_eq!(code, ExitCode::SUCCESS);
        let view: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(view["server"], "http://127.0.0.1:9380");
        assert_eq!(view["has_api_key"], true);
        assert_eq!(view["api_key_preview"], "supe...-key");
        assert!(!String::from_utf8_lossy(&out).contains("super-secret-key"));

        // The persisted file keeps the real key while the CLI never prints it.
        let stored = config::load_config_file(&config_path).unwrap();
        assert_eq!(stored.api_key.as_deref(), Some("super-secret-key"));

        // Blank keys and invalid URLs are rejected without touching the file.
        for args in [
            vec![
                "eucli-as",
                "--config",
                config_arg,
                "client",
                "set",
                "key",
                "   ",
            ],
            vec![
                "eucli-as",
                "--config",
                config_arg,
                "client",
                "set",
                "server",
                "127.0.0.1:9380",
            ],
        ] {
            let mut out = Vec::new();
            let code = execute(args, &mut out).await;
            assert_eq!(code, ExitCode::from(EXIT_ERROR));
            let error: serde_json::Value = serde_json::from_slice(&out).unwrap();
            assert_eq!(error["status"], "failed");
            assert_eq!(error["code"], "invalid_argument");
        }
        let unchanged = config::load_config_file(&config_path).unwrap();
        assert_eq!(unchanged, stored);
    }

    #[tokio::test]
    async fn missing_server_emits_config_error_json_with_exit_code_1() {
        let tmp = TempDir::new().unwrap();
        let config_path = tmp.path().join("empty-client.json");
        let config_arg = config_path.to_str().unwrap();

        // A blank config file with no `--server` fails before any network I/O.
        let mut out = Vec::new();
        let code = execute(["eucli-as", "--config", config_arg, "ping"], &mut out).await;
        assert_eq!(code, ExitCode::from(EXIT_ERROR));
        let error: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(error["status"], "failed");
        assert_eq!(error["code"], "config_error");
        assert!(
            error["reason"]
                .as_str()
                .unwrap()
                .contains("missing server URL"),
            "unexpected reason: {error}"
        );

        // With a server but no key, `/v1/*` commands fail early with an
        // actionable config error instead of a server-side 401.
        let mut out = Vec::new();
        let code = execute(
            [
                "eucli-as",
                "--config",
                config_arg,
                "--server",
                "http://127.0.0.1:9",
                "agents",
            ],
            &mut out,
        )
        .await;
        assert_eq!(code, ExitCode::from(EXIT_ERROR));
        let error: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(error["status"], "failed");
        assert_eq!(error["code"], "config_error");
        assert!(
            error["reason"]
                .as_str()
                .unwrap()
                .contains("missing API key"),
            "unexpected reason: {error}"
        );
    }

    #[tokio::test]
    async fn invalid_cli_args_emit_json_error_with_exit_code_1() {
        let mut out = Vec::new();
        let code = execute(["eucli-as", "ping", "--not-a-flag"], &mut out).await;
        assert_eq!(code, ExitCode::from(EXIT_ERROR));
        let error: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(error["status"], "failed");
        assert_eq!(error["code"], "invalid_argument");
        assert!(
            error["reason"]
                .as_str()
                .unwrap()
                .contains("--not-a-flag"),
            "unexpected reason: {error}"
        );

        // Missing required positionals fail the same way.
        let mut out = Vec::new();
        let code = execute(["eucli-as", "cancel"], &mut out).await;
        assert_eq!(code, ExitCode::from(EXIT_ERROR));
        let error: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(error["code"], "invalid_argument");

        // `--help` and `--version` stay plain text and succeed.
        let mut out = Vec::new();
        let code = execute(["eucli-as", "--help"], &mut out).await;
        assert_eq!(code, ExitCode::SUCCESS);
        let help = String::from_utf8(out).unwrap();
        assert!(help.contains("Usage"), "unexpected help: {help}");
        assert!(help.contains("eucli-as"));

        let mut out = Vec::new();
        let code = execute(["eucli-as", "--version"], &mut out).await;
        assert_eq!(code, ExitCode::SUCCESS);
        let version = String::from_utf8(out).unwrap();
        assert!(version.contains(env!("CARGO_PKG_VERSION")));
    }

    #[tokio::test]
    async fn watch_streams_ndjson_and_stops_on_terminal_events() {
        use futures_util::stream;

        fn event(seq: u64, turn: Option<u64>, body: EventBody) -> Event {
            Event {
                v: crate::event::EVENT_VERSION,
                seq,
                ts: "2026-11-25T00:00:00.000Z".to_string(),
                session_id: "sess-1".to_string(),
                turn,
                body,
                raw: None,
            }
        }

        let delta = event(
            1,
            Some(1),
            EventBody::MessageDelta {
                text: "hi".to_string(),
            },
        );
        let finished = event(
            2,
            Some(1),
            EventBody::TurnFinished {
                stop_reason: StopReason::EndTurn,
                usage: crate::event::Usage::default(),
            },
        );
        let failed = event(
            3,
            Some(1),
            EventBody::TurnFailed {
                error: "boom".to_string(),
                retryable: false,
            },
        );
        let error = event(
            4,
            Some(1),
            EventBody::SessionError {
                error: "crashed".to_string(),
            },
        );

        // A terminal turn.finished ends the watch with exit code 0 and emits
        // every event up to it as one compact JSON object per line.
        let mut out = Vec::new();
        let code = write_watch_events(
            stream::iter(vec![Ok(delta.clone()), Ok(finished.clone()), Ok(failed.clone())]),
            true,
            &mut out,
        )
        .await
        .unwrap();
        assert_eq!(code, EXIT_OK);
        let lines: Vec<&str> = std::str::from_utf8(&out).unwrap().lines().collect();
        assert_eq!(lines.len(), 2);
        let first: Event = serde_json::from_str(lines[0]).unwrap();
        let second: Event = serde_json::from_str(lines[1]).unwrap();
        assert_eq!(first, delta);
        assert_eq!(second, finished);
        assert!(
            !String::from_utf8_lossy(&out).contains("\n\n"),
            "events must be single-line NDJSON"
        );

        // A failed turn or session error ends the watch with exit code 2.
        let mut out = Vec::new();
        let code = write_watch_events(
            stream::iter(vec![Ok(delta.clone()), Ok(failed.clone())]),
            true,
            &mut out,
        )
        .await
        .unwrap();
        assert_eq!(code, EXIT_WAIT_FAILED);
        assert!(String::from_utf8(out).unwrap().contains("turn.failed"));

        let mut out = Vec::new();
        let code = write_watch_events(stream::iter(vec![Ok(error)]), true, &mut out)
            .await
            .unwrap();
        assert_eq!(code, EXIT_WAIT_FAILED);
        assert!(String::from_utf8(out).unwrap().contains("session.error"));

        // Without `--until-idle` the watch keeps streaming past terminal turns
        // and only EOF ends it.
        let mut out = Vec::new();
        let code = write_watch_events(
            stream::iter(vec![Ok(delta), Ok(finished), Ok(failed)]),
            false,
            &mut out,
        )
        .await
        .unwrap();
        assert_eq!(code, EXIT_OK);
        assert_eq!(std::str::from_utf8(&out).unwrap().lines().count(), 3);

        // Stream errors are reported through the unified error path.
        let mut out = Vec::new();
        let err = write_watch_events(
            stream::iter(vec![Err::<Event, _>(CliError::Stream("bad frame".to_string()))]),
            true,
            &mut out,
        )
        .await
        .unwrap_err();
        assert_eq!(err.exit_code(), EXIT_ERROR);
        assert_eq!(err.code(), "stream_error");
        assert!(out.is_empty());
    }
}
