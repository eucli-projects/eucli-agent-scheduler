//! `clap` command-line grammar definitions for `eucli-as`.

use std::path::PathBuf;

use clap::{Args, Parser, Subcommand};

use crate::event::{PermissionPolicy, SessionState};

/// Default upper bound for `prompt --wait`, in seconds.
pub(super) const DEFAULT_WAIT_TIMEOUT_SECS: u64 = 300;
/// Default page size for `events`.
pub(super) const DEFAULT_EVENTS_LIMIT: usize = 200;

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
    pub(super) config: Option<PathBuf>,
    /// Scheduler base URL, e.g. http://127.0.0.1:9380.
    #[arg(long, global = true, value_name = "URL")]
    pub(super) server: Option<String>,
    /// Bearer API key.
    #[arg(long, global = true, value_name = "KEY")]
    pub(super) key: Option<String>,
    /// Indent JSON output (watch always emits compact NDJSON).
    #[arg(long, global = true)]
    pub(super) pretty: bool,
    #[command(subcommand)]
    pub(super) command: Commands,
}

/// Top-level subcommands.
#[derive(Debug, Subcommand)]
pub(super) enum Commands {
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
pub(super) enum ClientCommand {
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
pub(super) enum ClientTarget {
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
pub(super) enum SessionCommand {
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
pub(super) struct SessionNewArgs {
    /// Registered agent id.
    #[arg(long, value_name = "AGENT")]
    pub(super) agent: String,
    /// Working directory for the agent process.
    #[arg(long, value_name = "PATH")]
    pub(super) cwd: PathBuf,
    #[arg(long, value_name = "NAME")]
    pub(super) name: Option<String>,
    #[arg(long, value_name = "MODEL")]
    pub(super) model: Option<String>,
    #[arg(long, value_name = "EFFORT")]
    pub(super) effort: Option<String>,
    #[arg(long, value_name = "MODE")]
    pub(super) mode: Option<String>,
    /// Permission policy for tool calls.
    #[arg(long, value_name = "POLICY", value_parser = parse_permission_policy)]
    pub(super) policy: Option<PermissionPolicy>,
    #[arg(long, value_name = "SECS")]
    pub(super) idle_ttl: Option<u64>,
    /// Extra environment variable for the agent process (repeatable).
    #[arg(long = "env", value_name = "KEY=VALUE")]
    pub(super) env: Vec<String>,
}

/// Arguments of `prompt`.
#[derive(Debug, Args)]
pub(super) struct PromptArgs {
    #[arg(value_name = "SESSION_ID")]
    pub(super) session_id: String,
    #[arg(value_name = "TEXT")]
    pub(super) text: String,
    /// Reject the prompt instead of queueing it while the session is busy.
    #[arg(long)]
    pub(super) no_queue: bool,
    /// Block until the prompted turn finishes.
    #[arg(long)]
    pub(super) wait: bool,
    /// Seconds to wait for that turn.
    #[arg(long, value_name = "SECS", default_value_t = DEFAULT_WAIT_TIMEOUT_SECS)]
    pub(super) timeout: u64,
}

/// Arguments shared by `approve` and `deny`.
#[derive(Debug, Args)]
pub(super) struct PermissionAnswerArgs {
    #[arg(value_name = "SESSION_ID")]
    pub(super) session_id: String,
    #[arg(value_name = "REQ_ID")]
    pub(super) req_id: String,
    /// Permission option id reported by the server.
    #[arg(long, value_name = "OPTION_ID")]
    pub(super) option: Option<String>,
}

/// Arguments of `events`.
#[derive(Debug, Args)]
pub(super) struct EventsArgs {
    #[arg(value_name = "SESSION_ID")]
    pub(super) session_id: String,
    #[arg(long, value_name = "N", default_value_t = 0)]
    pub(super) after_seq: u64,
    #[arg(long, value_name = "N", default_value_t = DEFAULT_EVENTS_LIMIT)]
    pub(super) limit: usize,
    /// Include raw ACP payloads.
    #[arg(long)]
    pub(super) raw: bool,
}

/// Arguments of `watch`.
#[derive(Debug, Args)]
pub(super) struct WatchArgs {
    #[arg(value_name = "SESSION_ID")]
    pub(super) session_id: String,
    #[arg(long, value_name = "N", default_value_t = 0)]
    pub(super) after_seq: u64,
    /// Exit as soon as the turn or session terminates.
    #[arg(long)]
    pub(super) until_idle: bool,
    /// Exit with code 2 after this many seconds without a terminal event.
    #[arg(long, value_name = "SECS")]
    pub(super) timeout: Option<u64>,
}

fn parse_session_state(raw: &str) -> Result<SessionState, String> {
    raw.parse()
}

fn parse_permission_policy(raw: &str) -> Result<PermissionPolicy, String> {
    raw.parse()
}
