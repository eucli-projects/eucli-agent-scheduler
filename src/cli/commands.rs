//! Top-level `eucli-as` command dispatcher, global flags, and local client commands.
//!
//! Success emits strictly one JSON document on stdout (except `session watch`,
//! which streams compact NDJSON); every error emits structured JSON on stderr.

use std::ffi::OsString;
use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;

use clap::error::ErrorKind;
use clap::{Parser, Subcommand};
use serde_json::json;

use super::config::{self, ClientOverrides, ResolvedConnection};
use super::guide::{self, GuideArgs};
use super::http::SchedulerClient;
use super::key_cmd::{self, KeyCommand};
use super::plugin_cmd::{self, PluginCommand, StoreCommand};
use super::session_cmd::{self, ElicitationCommand, PermissionCommand, SessionCommand};
use super::workflow_cmd::{self, WorkflowCommand};
use super::{CliError, EXIT_OK, write_json};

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
    /// Indent JSON output (streaming `watch` commands always emit compact NDJSON).
    #[arg(long, global = true)]
    pretty: bool,
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Manage the local client config file (never contacts the server).
    Client {
        #[command(subcommand)]
        command: ClientCommand,
    },
    /// Read topic-oriented system guides (`eucli-as guide [TOPIC]`).
    Guide(GuideArgs),
    /// Check server health without requiring an API key.
    Ping,
    /// Issue, list, inspect, and revoke scoped client API keys.
    Key {
        #[command(subcommand)]
        command: KeyCommand,
    },
    /// Import, edit, validate, run, and watch declarative JSON workflows.
    #[command(visible_alias = "wf")]
    Workflow {
        #[command(subcommand)]
        command: WorkflowCommand,
    },
    /// Manage installed plugins and activation lifecycle.
    Plugin {
        #[command(subcommand)]
        command: PluginCommand,
    },
    /// Inspect the configured plugin store catalog.
    Store {
        #[command(subcommand)]
        command: StoreCommand,
    },
    /// Create, resume, prompt, steer, inspect, watch, and stop sessions.
    Session {
        #[command(subcommand)]
        command: SessionCommand,
    },
    /// Approve or deny pending session permission requests.
    Permission {
        #[command(subcommand)]
        command: PermissionCommand,
    },
    /// Submit or cancel pending session elicitation forms.
    Elicitation {
        #[command(subcommand)]
        command: ElicitationCommand,
    },
}

#[derive(Debug, Subcommand)]
enum ClientCommand {
    /// Persist a value in the local client config file.
    Set {
        #[command(subcommand)]
        target: ClientTarget,
    },
    /// Show the local client config with the API key masked.
    Show,
    /// Print the resolved local client config file path.
    Path,
}

#[derive(Debug, Subcommand)]
enum ClientTarget {
    Server {
        #[arg(value_name = "URL")]
        url: String,
    },
    Key {
        #[arg(value_name = "KEY")]
        key: String,
    },
}

/// Shared global flags passed to command handlers.
pub(crate) struct GlobalArgs {
    config_path: Option<PathBuf>,
    server: Option<String>,
    api_key: Option<String>,
    pub(crate) pretty: bool,
}

impl GlobalArgs {
    fn resolve(&self) -> Result<ResolvedConnection, CliError> {
        config::resolve_connection(&ClientOverrides {
            config_path: self.config_path.clone(),
            server: self.server.clone(),
            api_key: self.api_key.clone(),
        })
    }

    pub(crate) fn client(&self) -> Result<SchedulerClient, CliError> {
        let conn = self.resolve()?;
        SchedulerClient::new(conn.server, conn.api_key)
    }

    pub(crate) fn authenticated_client(&self) -> Result<SchedulerClient, CliError> {
        let conn = self.resolve()?;
        conn.require_api_key()?;
        SchedulerClient::new(conn.server, conn.api_key)
    }

    pub(crate) fn config_path(&self) -> PathBuf {
        self.config_path
            .clone()
            .unwrap_or_else(config::default_config_path)
    }
}

/// Parse `args` and run one `eucli-as` invocation, routing JSON results to `out`
/// and structured error objects to `err_out`.
pub async fn execute(
    args: impl IntoIterator<Item = impl Into<OsString> + Clone>,
    out: &mut impl Write,
    err_out: &mut impl Write,
) -> ExitCode {
    let cli = match Cli::try_parse_from(args) {
        Ok(cli) => cli,
        Err(err) => return render_parse_error(&err, out, err_out),
    };
    let global = GlobalArgs {
        config_path: cli.config,
        server: cli.server,
        api_key: cli.key,
        pretty: cli.pretty,
    };
    match run(cli.command, &global, out).await {
        Ok(code) => ExitCode::from(code),
        Err(err) => {
            let _ = write_json(err_out, &err.to_error_json(), global.pretty);
            ExitCode::from(err.exit_code())
        }
    }
}

/// Run `eucli-as` from the process environment.
pub async fn run_from_env() -> ExitCode {
    execute(
        std::env::args_os(),
        &mut std::io::stdout(),
        &mut std::io::stderr(),
    )
    .await
}

fn render_parse_error(
    err: &clap::Error,
    out: &mut impl Write,
    err_out: &mut impl Write,
) -> ExitCode {
    if matches!(
        err.kind(),
        ErrorKind::DisplayHelp | ErrorKind::DisplayVersion
    ) {
        let _ = out.write_all(err.render().to_string().as_bytes());
        let _ = out.flush();
        return ExitCode::SUCCESS;
    }
    let error = CliError::InvalidArgument(err.render().to_string().trim_end().to_string());
    let _ = write_json(err_out, &error.to_error_json(), false);
    ExitCode::from(error.exit_code())
}

async fn run(command: Commands, global: &GlobalArgs, out: &mut impl Write) -> Result<u8, CliError> {
    match command {
        Commands::Client { command } => run_client(global, command, out),
        Commands::Guide(args) => guide::run_guide(args, global.pretty, out),
        Commands::Ping => {
            write_json(out, &global.client()?.health().await?, global.pretty)?;
            Ok(EXIT_OK)
        }
        Commands::Key { command } => key_cmd::run_key(global, command, out).await,
        Commands::Workflow { command } => workflow_cmd::run_workflow(global, command, out).await,
        Commands::Plugin { command } => plugin_cmd::run_plugin(global, command, out).await,
        Commands::Store { command } => plugin_cmd::run_store(global, command, out).await,
        Commands::Session { command } => session_cmd::run_session(global, command, out).await,
        Commands::Permission { command } => session_cmd::run_permission(global, command, out).await,
        Commands::Elicitation { command } => {
            session_cmd::run_elicitation(global, command, out).await
        }
    }
}

fn run_client(
    global: &GlobalArgs,
    command: ClientCommand,
    out: &mut impl Write,
) -> Result<u8, CliError> {
    let path = global.config_path();
    let cfg = match command {
        ClientCommand::Path => {
            write_json(out, &json!({ "config_path": path }), global.pretty)?;
            return Ok(EXIT_OK);
        }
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
    write_json(out, &config::build_config_view(path, &cfg), global.pretty)?;
    Ok(EXIT_OK)
}

#[cfg(test)]
mod tests {
    use serde_json::Value;
    use tempfile::TempDir;

    use super::*;
    use crate::cli::EXIT_ERROR;

    async fn run_cli(line: &str) -> (ExitCode, String, String) {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = execute(line.split_whitespace(), &mut out, &mut err).await;
        (
            code,
            String::from_utf8(out).unwrap(),
            String::from_utf8(err).unwrap(),
        )
    }

    #[test]
    fn rejects_removed_legacy_commands_and_flags() {
        for cmd in [
            "eucli-as agents",
            "eucli-as serve",
            "eucli-as --profile service-profile.json ping",
            "eucli-as client set profile p.json",
        ] {
            assert!(Cli::try_parse_from(cmd.split_whitespace()).is_err());
        }
    }

    #[tokio::test]
    async fn client_commands_and_stderr_error_routing() {
        let tmp = TempDir::new().unwrap();
        let cfg = tmp
            .path()
            .join("client.json")
            .to_string_lossy()
            .into_owned();

        let (code, out, err) = run_cli(&format!("eucli-as --config {cfg} client path")).await;
        assert_eq!(code, ExitCode::SUCCESS);
        assert!(err.is_empty());
        assert_eq!(
            serde_json::from_str::<Value>(&out).unwrap()["config_path"],
            cfg
        );

        let (code, out, err) = run_cli(&format!(
            "eucli-as --config {cfg} client set server http://127.0.0.1:9380/"
        ))
        .await;
        assert_eq!(code, ExitCode::SUCCESS);
        assert!(err.is_empty());
        assert_eq!(
            serde_json::from_str::<Value>(&out).unwrap()["server"],
            "http://127.0.0.1:9380"
        );

        let (code, out, err) = run_cli(&format!(
            "eucli-as --config {cfg} client set key super-secret-key"
        ))
        .await;
        assert_eq!(code, ExitCode::SUCCESS);
        assert!(err.is_empty() && !out.contains("super-secret-key"));

        let (code, out, err) = run_cli(&format!("eucli-as --config {cfg} client show")).await;
        assert_eq!(code, ExitCode::SUCCESS);
        assert!(err.is_empty());
        assert_eq!(
            serde_json::from_str::<Value>(&out).unwrap()["api_key_preview"],
            "supe...-key"
        );

        let empty = tmp.path().join("empty.json").to_string_lossy().into_owned();
        for (cmd, expected_code) in [
            (format!("eucli-as --config {empty} ping"), "config_error"),
            (
                format!("eucli-as --config {empty} --server http://127.0.0.1:9 plugin list"),
                "config_error",
            ),
            ("eucli-as ping --bad-flag".to_string(), "invalid_argument"),
        ] {
            let (code, out, err) = run_cli(&cmd).await;
            assert_eq!(code, ExitCode::from(EXIT_ERROR));
            assert!(out.is_empty(), "errors must not pollute stdout: {cmd}");
            assert_eq!(
                serde_json::from_str::<Value>(&err).unwrap()["code"],
                expected_code
            );
        }

        let (code, out, err) = run_cli("eucli-as --help").await;
        assert_eq!(code, ExitCode::SUCCESS);
        assert!(err.is_empty() && out.contains("Usage"));
    }
}
