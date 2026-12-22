//! End-to-end regression tests for the compiled `eucli-as` binary.
//!
//! Every test boots the real scheduler in-process — a real TCP listener, the
//! real [`AcpDriver`], and the real `mock_acp_agent` child binary — and drives
//! it exclusively through `eucli-as` processes resolved by Cargo through
//! `CARGO_BIN_EXE_eucli-as`.
//!
//! Isolation rules enforced by this harness:
//! * every invocation is pinned to `--config <temp>/client.json`, and
//! * every configuration environment variable is stripped from the child,
//!
//! so the tests can never read or write the developer's real `HOME`/`APPDATA`
//! configuration.
//!
//! Children are spawned through [`tokio::process::Command`]. Waiting on a
//! [`std::process::Command`] directly from a Tokio worker would block the
//! co-hosted `axum::serve` task and deadlock the test.

use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::Arc;
use std::time::Duration;

use eucli_agent_scheduler::acp_driver::AcpDriver;
use eucli_agent_scheduler::agents::AgentRegistry;
use eucli_agent_scheduler::auth::AuthConfig;
use eucli_agent_scheduler::config::ServerConfig;
use eucli_agent_scheduler::manager::SessionManager;
use eucli_agent_scheduler::store::Store;
use eucli_agent_scheduler::{AppState, build_router};
use serde_json::{Value, json};
use tempfile::{TempDir, tempdir};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::net::TcpListener;
use tokio::process::{Child, Command};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

/// Maximum time a single `eucli-as` invocation may take.
const CLI_TIMEOUT: Duration = Duration::from_secs(60);
/// Maximum time to wait for an asynchronous session state transition.
const POLL_DEADLINE: Duration = Duration::from_secs(30);
/// Delay between two `session show` polls.
const POLL_INTERVAL: Duration = Duration::from_millis(50);
/// Maximum time a `watch --until-idle` child may run before it is killed.
const WATCH_TIMEOUT: Duration = Duration::from_secs(30);

/// Configuration environment variables that must never leak into a child.
///
/// `eucli-as` resolves its server URL and API key through a precedence chain
/// that includes these variables; clearing them keeps every invocation bound to
/// the isolated temporary config file.
const ISOLATED_ENV_VARS: [&str; 3] = ["EUCLI_AS_CONFIG", "EUCLI_AS_SERVER", "EUCLI_AS_KEY"];

/// Borrow a temporary path as a command-line argument.
fn path_arg(path: &Path) -> &str {
    path.to_str()
        .expect("temporary directory paths must be valid UTF-8")
}

// ---------------------------------------------------------------------------
// `eucli-as` subprocess harness
// ---------------------------------------------------------------------------

/// One completed `eucli-as` invocation.
struct CliOutput {
    invocation: String,
    code: i32,
    stdout: String,
    stderr: String,
}

impl CliOutput {
    /// Parse stdout as the single JSON document the command must print.
    fn json(&self) -> Value {
        serde_json::from_str(self.stdout.trim()).unwrap_or_else(|err| {
            panic!(
                "`eucli-as {}` must print a JSON document (exit {}, parse error: {err})\n\
                 stdout: {}\nstderr: {}",
                self.invocation, self.code, self.stdout, self.stderr
            )
        })
    }

    /// Assert exit code `0` and return the parsed JSON document.
    fn expect_success(self) -> Value {
        assert_eq!(
            self.code, 0,
            "`eucli-as {}` must succeed\nstdout: {}\nstderr: {}",
            self.invocation, self.stdout, self.stderr
        );
        self.json()
    }

    /// Assert the given exit code and return the parsed JSON error document.
    fn expect_failure(self, expected_code: i32) -> Value {
        assert_eq!(
            self.code, expected_code,
            "`eucli-as {}` must exit with {expected_code}\nstdout: {}\nstderr: {}",
            self.invocation, self.stdout, self.stderr
        );
        self.json()
    }
}

/// Runs the compiled `eucli-as` binary against one isolated client config.
struct CliHarness {
    config_path: PathBuf,
}

impl CliHarness {
    fn new(config_path: PathBuf) -> Self {
        Self { config_path }
    }

    /// Build a child command pre-wired with the isolated config and a clean
    /// configuration environment.
    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_eucli-as"));
        command.arg("--config").arg(&self.config_path);
        for var in ISOLATED_ENV_VARS {
            command.env_remove(var);
        }
        command.args(args);
        command.kill_on_drop(true);
        command
    }

    /// Run one command to completion and capture its output.
    async fn run(&self, args: &[&str]) -> CliOutput {
        let mut command = self.command(args);
        let invocation = args.join(" ");
        let output = tokio::time::timeout(CLI_TIMEOUT, command.output())
            .await
            .unwrap_or_else(|_| {
                panic!("`eucli-as {invocation}` did not finish within {CLI_TIMEOUT:?}")
            })
            .unwrap_or_else(|err| panic!("failed to spawn `eucli-as {invocation}`: {err}"));
        CliOutput {
            invocation,
            code: output
                .status
                .code()
                .expect("eucli-as must exit with a numeric code"),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        }
    }

    /// Spawn `watch --until-idle` in the background so a prompt can run
    /// concurrently while it streams.
    fn spawn_watch(&self, session_id: &str, after_seq: u64) -> Child {
        let after_seq_arg = after_seq.to_string();
        let mut command = self.command(&[
            "watch",
            session_id,
            "--after-seq",
            after_seq_arg.as_str(),
            "--until-idle",
            "--timeout",
            "30",
        ]);
        command
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn `eucli-as watch`")
    }
}

/// Result of a background `watch --until-idle` invocation.
struct WatchOutcome {
    status: ExitStatus,
    lines: Vec<String>,
}

/// Drain a `watch` child's NDJSON stdout to EOF and wait for its exit.
async fn collect_watch(mut child: Child) -> WatchOutcome {
    let stdout = child.stdout.take().expect("watch stdout must be piped");
    let mut lines = BufReader::new(stdout).lines();

    let read_stdout = async move {
        let mut collected = Vec::new();
        while let Some(line) = lines
            .next_line()
            .await
            .expect("read `eucli-as watch` stdout")
        {
            collected.push(line);
        }
        collected
    };

    let wait_child = async move {
        match tokio::time::timeout(WATCH_TIMEOUT, child.wait()).await {
            Ok(result) => result.expect("wait for `eucli-as watch`"),
            Err(_) => {
                let _ = child.kill().await;
                panic!("`eucli-as watch` did not exit within {WATCH_TIMEOUT:?}");
            }
        }
    };

    let (status, lines) = tokio::join!(wait_child, read_stdout);
    WatchOutcome { status, lines }
}

// ---------------------------------------------------------------------------
// In-process scheduler fixture
// ---------------------------------------------------------------------------

/// Real HTTP/SSE scheduler backed by a temporary data directory.
struct TestServer {
    data_dir: TempDir,
    workspace_dir: TempDir,
    client_dir: TempDir,
    config_path: PathBuf,
    port: u16,
    api_key: String,
    manager: SessionManager,
    shutdown_tx: oneshot::Sender<()>,
    server_task: JoinHandle<std::io::Result<()>>,
}

impl TestServer {
    /// Boot the scheduler on an ephemeral port with the `mock-acp` agent
    /// registered, exactly like the production server but fully isolated.
    async fn start() -> Self {
        let data_dir = tempdir().expect("create temporary data_dir");
        let workspace_dir = tempdir().expect("create temporary workspace cwd");
        let client_dir = tempdir().expect("create temporary client config dir");
        let config_path = client_dir.path().join("client.json");

        let agents_toml_path = data_dir.path().join("test-agents.toml");
        write_mock_agents_toml(&agents_toml_path, env!("CARGO_BIN_EXE_mock_acp_agent"));

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind a real TCP listener");
        let addr = listener.local_addr().expect("read the bound address");

        let config = ServerConfig {
            host: "127.0.0.1".to_string(),
            port: addr.port(),
            data_dir: data_dir.path().to_path_buf(),
            instance_suffix: Some("cli-e2e".to_string()),
            api_key: None,
            max_concurrent_sessions: 4,
            default_idle_ttl_secs: 300,
            default_permission_timeout_secs: 30,
            agents_file: Some(agents_toml_path.clone()),
        };

        let registry = AgentRegistry::load(Some(&config.data_dir), Some(&agents_toml_path))
            .expect("load the agent registry with the temporary agents.toml");
        let auth = AuthConfig::load_or_init(
            &config.data_dir,
            config.port,
            config.instance_suffix.clone(),
            config.api_key.as_deref(),
        )
        .expect("initialize AuthConfig");

        // The server still publishes its generated Bearer key; the harness
        // feeds it to `eucli-as` explicitly, exactly like an operator would.
        let profile_raw = std::fs::read_to_string(config.data_dir.join("service-profile.json"))
            .expect("the server must generate service-profile.json on startup");
        let profile: Value =
            serde_json::from_str(&profile_raw).expect("parse service-profile.json");
        let api_key = profile["api_key"]
            .as_str()
            .expect("service-profile.json must carry an api_key")
            .to_string();
        assert_eq!(profile["port"].as_u64(), Some(u64::from(addr.port())));

        let store =
            Store::open(config.data_dir.join("scheduler.db")).expect("open the SQLite WAL store");
        let manager = SessionManager::new(config.clone(), registry, store, Arc::new(AcpDriver))
            .expect("create SessionManager with AcpDriver");
        let app = build_router(Arc::new(AppState::new(config, auth, manager.clone())));

        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
        let server_task = tokio::spawn(async move {
            axum::serve(listener, app)
                .with_graceful_shutdown(async {
                    let _ = shutdown_rx.await;
                })
                .await
        });

        Self {
            data_dir,
            workspace_dir,
            client_dir,
            config_path,
            port: addr.port(),
            api_key,
            manager,
            shutdown_tx,
            server_task,
        }
    }

    /// Explicit base URL for the running instance.
    fn base_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    /// Stop the HTTP server gracefully, release every SQLite handle, and delete
    /// the temporary directories so Windows keeps no locked files behind.
    async fn close(self) {
        let TestServer {
            data_dir,
            workspace_dir,
            client_dir,
            manager,
            shutdown_tx,
            server_task,
            ..
        } = self;

        let _ = shutdown_tx.send(());
        let serve_result = tokio::time::timeout(CLI_TIMEOUT, server_task)
            .await
            .expect("timed out waiting for the HTTP server to shut down gracefully")
            .expect("the HTTP server task panicked");
        serve_result.expect("the HTTP server exited with an error");

        manager.shutdown().await;
        // Drop the manager (and its SQLite handle) before deleting the data dir.
        drop(manager);

        data_dir
            .close()
            .expect("temporary data_dir should close cleanly after SQLite shutdown");
        workspace_dir
            .close()
            .expect("temporary workspace_dir should close cleanly");
        client_dir
            .close()
            .expect("temporary client_dir should close cleanly");
    }
}

/// Register the `mock-acp` agent executable discovered by Cargo.
fn write_mock_agents_toml(path: &Path, mock_bin: &str) {
    let mut agent_table = toml::Table::new();
    agent_table.insert("kind".to_string(), toml::Value::String("acp".to_string()));
    agent_table.insert(
        "command".to_string(),
        toml::Value::Array(vec![toml::Value::String(mock_bin.to_string())]),
    );

    let mut agents_map = toml::Table::new();
    agents_map.insert("mock-acp".to_string(), toml::Value::Table(agent_table));

    let mut root = toml::Table::new();
    root.insert("agents".to_string(), toml::Value::Table(agents_map));

    let rendered = toml::to_string(&root).expect("serialize the temporary agents.toml");
    std::fs::write(path, rendered).expect("write the temporary agents.toml");
}

/// Poll `eucli-as session show <id>` until `predicate` accepts the detail.
async fn poll_session_detail<F>(
    cli: &CliHarness,
    session_id: &str,
    what: &str,
    predicate: F,
) -> Value
where
    F: Fn(&Value) -> bool,
{
    let deadline = tokio::time::Instant::now() + POLL_DEADLINE;
    loop {
        let detail = cli
            .run(&["session", "show", session_id])
            .await
            .expect_success();
        if predicate(&detail) {
            return detail;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for session {session_id} to reach {what}; last detail: {detail}"
        );
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cli_binary_config_health_and_auth_flow() {
    let server = TestServer::start().await;
    let cli = CliHarness::new(server.config_path.clone());
    let server_url = server.base_url();

    // 1. `client set server` persists the explicit server URL.
    let set_output = cli.run(&["client", "set", "server", &server_url]).await;
    assert!(
        !set_output.stdout.contains(server.api_key.as_str()),
        "`client set server` must never print the service API key"
    );
    let view = set_output.expect_success();
    assert_eq!(view["config_path"], json!(path_arg(&server.config_path)));
    assert_eq!(view["server"], json!(server_url));
    assert_eq!(view["has_api_key"], false);
    assert!(
        view.get("api_key_preview").is_none(),
        "no API key is stored in the client config yet: {view}"
    );

    // 2. `client set key` stores the key and only ever prints it masked.
    let set_key_output = cli.run(&["client", "set", "key", &server.api_key]).await;
    assert!(
        !set_key_output.stdout.contains(server.api_key.as_str()),
        "`client set key` must never print the raw API key"
    );
    let view = set_key_output.expect_success();
    assert_eq!(view["has_api_key"], true);
    let preview = view["api_key_preview"]
        .as_str()
        .expect("a stored key must produce a preview")
        .to_string();
    // The generated key is hex, so byte slicing is char-safe here.
    let expected_preview = format!(
        "{}...{}",
        &server.api_key[..4],
        &server.api_key[server.api_key.len() - 4..]
    );
    assert_eq!(preview, expected_preview);
    assert!(!preview.contains(server.api_key.as_str()));

    // 3. `client show` reads the very same file back, still masked.
    let shown_output = cli.run(&["client", "show"]).await;
    assert!(
        !shown_output.stdout.contains(server.api_key.as_str()),
        "`client show` must never print the raw API key"
    );
    let shown = shown_output.expect_success();
    assert_eq!(shown["config_path"], json!(path_arg(&server.config_path)));
    assert_eq!(shown["server"], json!(server_url));
    assert_eq!(shown["has_api_key"], true);
    assert_eq!(shown["api_key_preview"], json!(preview));
    assert!(
        shown.get("profile_path").is_none(),
        "the client config view no longer exposes a profile path: {shown}"
    );

    // `ping` uses the explicitly configured server and needs no API key.
    let health = cli.run(&["ping"]).await.expect_success();
    assert_eq!(health["status"], "ok");
    assert_eq!(health["service"], "eucli-agent-scheduler");
    assert_eq!(health["instance_suffix"], "cli-e2e");
    assert_eq!(health["active_sessions"], 0);

    // A wrong `--key` surfaces the scheduler 401 envelope with exit code 1.
    let unauthorized = cli
        .run(&["--key", "wrong-key", "agents"])
        .await
        .expect_failure(1);
    assert_eq!(unauthorized["status"], "failed");
    assert_eq!(unauthorized["code"], "unauthorized");
    assert_eq!(unauthorized["http_status"], 401);

    // The configured key authenticates the same call and lists mock-acp.
    let agents = cli.run(&["agents"]).await.expect_success();
    let mock_agent = agents["agents"]
        .as_array()
        .expect("agents must be an array")
        .iter()
        .find(|agent| agent["id"] == "mock-acp")
        .expect("mock-acp must be registered");
    assert_eq!(mock_agent["kind"], "acp");
    assert_eq!(mock_agent["available"], true);

    server.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cli_binary_session_lifecycle_prompt_watch_permission_cancel_and_purge() {
    let server = TestServer::start().await;
    let cli = CliHarness::new(server.config_path.clone());
    cli.run(&["client", "set", "server", &server.base_url()])
        .await
        .expect_success();
    cli.run(&["client", "set", "key", &server.api_key])
        .await
        .expect_success();

    // --- Session creation and the initial idle transition ------------------
    let created = cli
        .run(&[
            "session",
            "new",
            "--agent",
            "mock-acp",
            "--cwd",
            path_arg(server.workspace_dir.path()),
        ])
        .await
        .expect_success();
    let session_id = created["record"]["id"]
        .as_str()
        .expect("session new must return record.id")
        .to_string();
    assert_eq!(created["record"]["agent"], "mock-acp");

    poll_session_detail(&cli, &session_id, "initial idle", |detail| {
        detail["record"]["state"] == "idle"
    })
    .await;

    let listed = cli.run(&["session", "list"]).await.expect_success();
    let listed_session = listed["sessions"]
        .as_array()
        .expect("sessions must be an array")
        .iter()
        .find(|detail| detail["record"]["id"] == session_id.as_str())
        .expect("session list must contain the created session");
    assert_eq!(listed_session["record"]["state"], "idle");

    // --- prompt --wait follows the SSE stream to turn completion ------------
    let waited = cli
        .run(&[
            "prompt",
            &session_id,
            "[plan] [tools] cli e2e",
            "--wait",
            "--timeout",
            "30",
        ])
        .await
        .expect_success();
    assert_eq!(waited["stop_reason"], "end_turn");
    assert_eq!(waited["turn"].as_u64(), Some(1));
    assert!(
        waited["last_seq"].as_u64().unwrap_or(0) > 0,
        "prompt --wait must report the terminal event seq: {waited}"
    );

    // --- events replays the persisted history in strict seq order -----------
    let events_body = cli
        .run(&["events", &session_id, "--after-seq", "0", "--limit", "100"])
        .await
        .expect_success();
    let events = events_body["events"]
        .as_array()
        .expect("events must be an array");
    assert!(!events.is_empty(), "the session must persist events");
    let event_types: Vec<&str> = events
        .iter()
        .filter_map(|event| event["type"].as_str())
        .collect();
    for expected in [
        "turn.started",
        "plan",
        "tool.started",
        "tool.finished",
        "turn.finished",
    ] {
        assert!(
            event_types.contains(&expected),
            "persisted events must include {expected}: {event_types:?}"
        );
    }
    let mut last_seq = 0;
    for event in events {
        let seq = event["seq"]
            .as_u64()
            .expect("every event must carry a numeric seq");
        assert!(
            seq > last_seq,
            "event seq must strictly increase ({last_seq} -> {seq})"
        );
        last_seq = seq;
    }

    // --- watch --until-idle streams NDJSON live while a prompt runs ---------
    let watch_child = cli.spawn_watch(&session_id, last_seq);
    let watch_task = tokio::spawn(collect_watch(watch_child));

    let prompt_body = cli
        .run(&["prompt", &session_id, "hello watch"])
        .await
        .expect_success();
    assert_eq!(prompt_body["queued"], false);

    let watch = tokio::time::timeout(WATCH_TIMEOUT + CLI_TIMEOUT, watch_task)
        .await
        .expect("watch did not finish within the allotted time")
        .expect("the watch collector task panicked");
    assert_eq!(
        watch.status.code(),
        Some(0),
        "watch must exit cleanly; stdout: {:#?}",
        watch.lines
    );
    assert!(
        !watch.lines.is_empty(),
        "watch must stream at least one event"
    );

    let mut saw_message_delta = false;
    let mut saw_turn_finished = false;
    let mut last_watch_seq = last_seq;
    for line in &watch.lines {
        let event: Value = serde_json::from_str(line).unwrap_or_else(|err| {
            panic!("watch must print one JSON event per line ({err}): {line}")
        });
        match event["type"].as_str() {
            Some("message.delta") => saw_message_delta = true,
            Some("turn.finished") => saw_turn_finished = true,
            _ => {}
        }
        let seq = event["seq"]
            .as_u64()
            .expect("watch events must carry a numeric seq");
        assert!(
            seq > last_watch_seq,
            "watch seq must strictly increase ({last_watch_seq} -> {seq})"
        );
        last_watch_seq = seq;
    }
    assert!(
        saw_message_delta && saw_turn_finished,
        "watch must stream message.delta and turn.finished: {:#?}",
        watch.lines
    );

    poll_session_detail(&cli, &session_id, "idle after watch", |detail| {
        detail["record"]["state"] == "idle"
    })
    .await;

    // --- permission approval ------------------------------------------------
    cli.run(&["prompt", &session_id, "[permission] need approval"])
        .await
        .expect_success();
    let waiting = poll_session_detail(&cli, &session_id, "waiting_permission", |detail| {
        detail["snapshot"]["state"] == "waiting_permission"
            && detail["snapshot"]["pending_permissions"]
                .as_array()
                .is_some_and(|pending| !pending.is_empty())
    })
    .await;
    let request_id = waiting["snapshot"]["pending_permissions"][0]["request_id"]
        .as_str()
        .expect("a pending permission must carry a request_id")
        .to_string();

    let approved = cli
        .run(&["approve", &session_id, &request_id])
        .await
        .expect_success();
    assert_eq!(approved["answered"], true);
    assert_eq!(approved["request_id"], request_id.as_str());

    poll_session_detail(&cli, &session_id, "idle after approve", |detail| {
        detail["record"]["state"] == "idle"
    })
    .await;

    // --- permission denial ---------------------------------------------------
    cli.run(&["prompt", &session_id, "[permission] please deny"])
        .await
        .expect_success();
    let waiting = poll_session_detail(&cli, &session_id, "waiting_permission again", |detail| {
        detail["snapshot"]["state"] == "waiting_permission"
            && detail["snapshot"]["pending_permissions"]
                .as_array()
                .is_some_and(|pending| !pending.is_empty())
    })
    .await;
    let deny_request_id = waiting["snapshot"]["pending_permissions"][0]["request_id"]
        .as_str()
        .expect("a pending permission must carry a request_id")
        .to_string();

    let denied = cli
        .run(&["deny", &session_id, &deny_request_id])
        .await
        .expect_success();
    assert_eq!(denied["answered"], true);

    poll_session_detail(&cli, &session_id, "idle after deny", |detail| {
        detail["record"]["state"] == "idle"
    })
    .await;

    // --- cancel a running turn ----------------------------------------------
    cli.run(&["prompt", &session_id, "[slow] wait cancel"])
        .await
        .expect_success();
    poll_session_detail(&cli, &session_id, "running", |detail| {
        detail["record"]["state"] == "running"
    })
    .await;
    tokio::time::sleep(Duration::from_millis(150)).await;

    let cancelled = cli.run(&["cancel", &session_id]).await.expect_success();
    assert_eq!(cancelled["cancelled"], true);

    poll_session_detail(&cli, &session_id, "idle after cancel", |detail| {
        detail["record"]["state"] == "idle"
    })
    .await;

    // --- stop, then purge ----------------------------------------------------
    let stopped = cli
        .run(&["session", "stop", &session_id])
        .await
        .expect_success();
    assert_eq!(stopped, json!({ "stopped": true, "purged": false }));

    let purged = cli
        .run(&["session", "stop", &session_id, "--purge"])
        .await
        .expect_success();
    assert_eq!(purged, json!({ "stopped": true, "purged": true }));

    let missing = cli
        .run(&["session", "show", &session_id])
        .await
        .expect_failure(1);
    assert_eq!(missing["status"], "failed");
    assert_eq!(missing["code"], "not_found");
    assert_eq!(missing["http_status"], 404);

    server.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cli_binary_missing_server_and_key_are_config_errors() {
    let client_dir = tempdir().expect("create temporary client config dir");
    let cli = CliHarness::new(client_dir.path().join("empty-client.json"));

    // A blank config file without `--server`: `ping` fails fast, no network I/O.
    let error = cli.run(&["ping"]).await.expect_failure(1);
    assert_eq!(error["status"], "failed");
    assert_eq!(error["code"], "config_error");
    let reason = error["reason"]
        .as_str()
        .expect("config errors must carry a reason");
    assert!(
        reason.contains("missing server URL"),
        "unexpected reason: {reason}"
    );

    // With an explicit server but no key, `/v1/*` commands fail before any
    // request is sent instead of surfacing a server-side 401.
    cli.run(&["client", "set", "server", "http://127.0.0.1:9"])
        .await
        .expect_success();
    let error = cli.run(&["agents"]).await.expect_failure(1);
    assert_eq!(error["status"], "failed");
    assert_eq!(error["code"], "config_error");
    let reason = error["reason"]
        .as_str()
        .expect("config errors must carry a reason");
    assert!(
        reason.contains("missing API key"),
        "unexpected reason: {reason}"
    );
}
