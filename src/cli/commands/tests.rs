use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::Parser;
use tempfile::TempDir;

use crate::cli::{EXIT_ERROR, EXIT_OK, EXIT_WAIT_FAILED};
use crate::event::{Event, EventBody, PermissionPolicy, SessionState, StopReason};

use super::args::{
    ClientCommand, ClientTarget, Commands, DEFAULT_EVENTS_LIMIT, DEFAULT_WAIT_TIMEOUT_SECS,
    SessionCommand,
};
use super::{Cli, CliError, config, execute, parse_env_pairs, write_watch_events};

fn parse(args: &[&str]) -> Cli {
    Cli::try_parse_from(args).expect("arguments must parse")
}

#[test]
fn parses_global_flags_and_client_subcommands() {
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
            command:
                ClientCommand::Set {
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
}

#[test]
fn parses_session_new_subcommand() {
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
}

#[test]
fn parses_session_list_show_stop_subcommands() {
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
}

#[test]
fn parses_turn_and_permission_subcommands() {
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
    let cli = parse(&[
        "eucli-as", "approve", "sess-1", "req-1", "--option", "allow",
    ]);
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
}

#[test]
fn parses_event_watch_and_rejects_invalid_flags() {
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
        "eucli-as",
        "events",
        "sess-1",
        "--after-seq",
        "7",
        "--limit",
        "5",
        "--raw",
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
            "eucli-as", "session", "new", "--agent", "a", "--cwd", ".", "--policy", "bogus",
        ])
        .is_err()
    );
    assert!(Cli::try_parse_from(["eucli-as", "session", "list", "--state", "bogus"]).is_err());

    // The service-profile coupling is gone from the grammar: `--profile`
    // and `client set profile` are no longer accepted.
    assert!(Cli::try_parse_from(["eucli-as", "--profile", "profile.json", "ping"]).is_err());
    assert!(Cli::try_parse_from(["eucli-as", "client", "set", "profile", "profile.json"]).is_err());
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
            "eucli-as", "session", "new", "--agent", "mock-acp", "--cwd", ".", "--env", "BROKEN",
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
            "eucli-as", "--config", config_arg, "client", "set", "key", "   ",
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
        error["reason"].as_str().unwrap().contains("--not-a-flag"),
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
        stream::iter(vec![
            Ok(delta.clone()),
            Ok(finished.clone()),
            Ok(failed.clone()),
        ]),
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
        stream::iter(vec![Err::<Event, _>(CliError::Stream(
            "bad frame".to_string(),
        ))]),
        true,
        &mut out,
    )
    .await
    .unwrap_err();
    assert_eq!(err.exit_code(), EXIT_ERROR);
    assert_eq!(err.code(), "stream_error");
    assert!(out.is_empty());
}
