//! End-to-end tests for the compiled `eucli-as` binary against a real HTTP/SSE
//! scheduler server, the real `mock_agent_plugin` child binary, and a real
//! local mock static plugin store server.
//!
//! Every `eucli-as` invocation is pinned to `--config <temp>/client.json` with
//! `EUCLI_AS_CONFIG`, `EUCLI_AS_SERVER`, and `EUCLI_AS_KEY` stripped so tests
//! never read or mutate the host user's real configuration.

use std::collections::BTreeMap;
use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Path as AxumPath, State};
use axum::http::StatusCode;
use axum::routing::get;
use axum::{Json, Router};
use eucli_agent_scheduler::attachments::AttachmentStore;
use eucli_agent_scheduler::auth::AuthConfig;
use eucli_agent_scheduler::config::ServerConfig;
use eucli_agent_scheduler::manager::SessionManager;
use eucli_agent_scheduler::plugin::driver::PluginAgentDriver;
use eucli_agent_scheduler::plugin::host::PluginHost;
use eucli_agent_scheduler::plugin::lifecycle::PluginLifecycleManager;
use eucli_agent_scheduler::plugin::manifest::{
    BinarySpec, HostingSpec, PLUGIN_PROTOCOL_VERSION, PluginCapabilities, PluginManifest,
    RestartPolicy, StartPolicy,
};
use eucli_agent_scheduler::plugin::store_index::{
    STORE_CATALOG_SCHEMA_VERSION, StoreArtifact, StoreCatalog, StoreIndexClient, StorePluginEntry,
    StorePluginVersion, sha256_hex,
};
use eucli_agent_scheduler::plugin::{DrainSessionsHook, HostLifecycleHooks};
use eucli_agent_scheduler::store::Store;
use eucli_agent_scheduler::{AppState, build_router};
use serde_json::{Value, json};
use tempfile::{TempDir, tempdir};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::net::TcpListener;
use tokio::process::{Child, Command};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use zip::ZipWriter;
use zip::write::SimpleFileOptions;

const CLI_TIMEOUT: Duration = Duration::from_secs(60);
const POLL_DEADLINE: Duration = Duration::from_secs(30);
const POLL_INTERVAL: Duration = Duration::from_millis(50);
const WATCH_TIMEOUT: Duration = Duration::from_secs(30);
const ISOLATED_ENV_VARS: [&str; 3] = ["EUCLI_AS_CONFIG", "EUCLI_AS_SERVER", "EUCLI_AS_KEY"];

fn path_arg(path: &Path) -> &str {
    path.to_str()
        .expect("temporary directory paths must be valid UTF-8")
}

fn mock_plugin_bin_path() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_mock_agent_plugin"))
}

fn current_target_binary_rel() -> &'static str {
    if cfg!(windows) {
        "bin/mock_agent_plugin.exe"
    } else {
        "bin/mock_agent_plugin"
    }
}

/// Build a real signed plugin ZIP package containing `manifest.json`,
/// `config.json`, and the compiled `mock_agent_plugin` binary.
fn build_mock_plugin_zip(id: &str, version: &str, default_config: Value) -> Vec<u8> {
    let manifest = PluginManifest {
        protocol_version: PLUGIN_PROTOCOL_VERSION,
        id: id.to_string(),
        name: format!("Mock Plugin {id}"),
        description: "End-to-end mock agent plugin".to_string(),
        version: version.to_string(),
        scheduler_compatibility: ">=0.2.0, <1.0.0".to_string(),
        hosting: HostingSpec {
            resident: true,
            start: StartPolicy::Lazy,
            restart: RestartPolicy::OnFailure,
            stop_timeout_ms: 5_000,
        },
        binaries: vec![BinarySpec {
            os: std::env::consts::OS.to_string(),
            arch: std::env::consts::ARCH.to_string(),
            path: current_target_binary_rel().to_string(),
        }],
        capabilities: PluginCapabilities {
            resume: true,
            multimodal_image: true,
            steering: true,
            elicitation: true,
            config_options: true,
            commands: true,
            plan: true,
            usage: true,
        },
        upstream_compatibility: None,
        config_schema: None,
    };

    let bin_bytes =
        std::fs::read(mock_plugin_bin_path()).expect("read compiled mock_agent_plugin binary");
    let mut cursor = Cursor::new(Vec::new());
    {
        let mut zip = ZipWriter::new(&mut cursor);
        let opts = SimpleFileOptions::default();

        zip.start_file("manifest.json", opts).unwrap();
        zip.write_all(&serde_json::to_vec_pretty(&manifest).unwrap())
            .unwrap();

        zip.start_file("config.json", opts).unwrap();
        zip.write_all(&serde_json::to_vec_pretty(&default_config).unwrap())
            .unwrap();

        zip.start_file(current_target_binary_rel(), opts).unwrap();
        zip.write_all(&bin_bytes).unwrap();
        zip.finish().unwrap();
    }
    cursor.into_inner()
}

// ---------------------------------------------------------------------------
// Local static plugin store HTTP server fixture
// ---------------------------------------------------------------------------

struct MockStoreState {
    catalog: StoreCatalog,
    artifacts: BTreeMap<String, Vec<u8>>,
}

struct MockStoreServer {
    index_url: String,
    shutdown_tx: oneshot::Sender<()>,
    task: JoinHandle<std::io::Result<()>>,
}

impl MockStoreServer {
    async fn start(plugin_id: &str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock store listener");
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://{addr}");

        let zip_v1 = build_mock_plugin_zip(plugin_id, "0.1.0", json!({ "echoConfig": false }));
        let zip_v2 = build_mock_plugin_zip(plugin_id, "0.2.0", json!({ "echoConfig": true }));

        let version_entry = |ver: &str, bytes: &[u8]| StorePluginVersion {
            version: ver.to_string(),
            published_at: "2026-12-27T00:00:00Z".to_string(),
            scheduler_compatibility: ">=0.2.0, <1.0.0".to_string(),
            protocol_version: PLUGIN_PROTOCOL_VERSION,
            capabilities: PluginCapabilities {
                resume: true,
                multimodal_image: true,
                steering: true,
                elicitation: true,
                config_options: true,
                commands: true,
                plan: true,
                usage: true,
            },
            upstream_compatibility: None,
            artifacts: vec![StoreArtifact {
                os: std::env::consts::OS.to_string(),
                arch: std::env::consts::ARCH.to_string(),
                url: format!("{base_url}/artifacts/{ver}.zip"),
                sha256: sha256_hex(bytes),
                size_bytes: bytes.len() as u64,
            }],
        };

        let catalog = StoreCatalog {
            schema_version: STORE_CATALOG_SCHEMA_VERSION,
            updated_at: "2026-12-27T00:00:00Z".to_string(),
            plugins: vec![StorePluginEntry {
                id: plugin_id.to_string(),
                name: format!("Store Plugin {plugin_id}"),
                description: "Published in local mock store".to_string(),
                homepage: Some("https://example.com/plugin".to_string()),
                versions: vec![
                    version_entry("0.1.0", &zip_v1),
                    version_entry("0.2.0", &zip_v2),
                ],
            }],
        };

        let artifacts = BTreeMap::from([
            ("0.1.0.zip".to_string(), zip_v1),
            ("0.2.0.zip".to_string(), zip_v2),
        ]);
        let state = Arc::new(MockStoreState { catalog, artifacts });

        let app = Router::new()
            .route(
                "/plugins.json",
                get(|State(st): State<Arc<MockStoreState>>| async move {
                    Json(st.catalog.clone())
                }),
            )
            .route(
                "/artifacts/{name}",
                get(
                    |State(st): State<Arc<MockStoreState>>, AxumPath(name): AxumPath<String>| async move {
                        match st.artifacts.get(&name) {
                            Some(bytes) => Ok((
                                [(axum::http::header::CONTENT_TYPE, "application/zip")],
                                bytes.clone(),
                            )),
                            None => Err(StatusCode::NOT_FOUND),
                        }
                    },
                ),
            )
            .with_state(state);

        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
        let task = tokio::spawn(async move {
            axum::serve(listener, app)
                .with_graceful_shutdown(async {
                    let _ = shutdown_rx.await;
                })
                .await
        });

        Self {
            index_url: format!("{base_url}/plugins.json"),
            shutdown_tx,
            task,
        }
    }

    async fn close(self) {
        let _ = self.shutdown_tx.send(());
        let _ = tokio::time::timeout(CLI_TIMEOUT, self.task).await;
    }
}

// ---------------------------------------------------------------------------
// `eucli-as` subprocess harness
// ---------------------------------------------------------------------------

struct CliOutput {
    invocation: String,
    code: i32,
    stdout: String,
    stderr: String,
}

impl CliOutput {
    fn stdout_json(&self) -> Value {
        serde_json::from_str(self.stdout.trim()).unwrap_or_else(|err| {
            panic!(
                "`eucli-as {}` must print one JSON document to stdout (exit {}, parse error: {err})\n\
                 stdout: {}\nstderr: {}",
                self.invocation, self.code, self.stdout, self.stderr
            )
        })
    }

    fn stderr_json(&self) -> Value {
        serde_json::from_str(self.stderr.trim()).unwrap_or_else(|err| {
            panic!(
                "`eucli-as {}` must print structured JSON error to stderr (exit {}, parse error: {err})\n\
                 stdout: {}\nstderr: {}",
                self.invocation, self.code, self.stdout, self.stderr
            )
        })
    }

    fn expect_success(self) -> Value {
        assert_eq!(
            self.code, 0,
            "`eucli-as {}` must succeed\nstdout: {}\nstderr: {}",
            self.invocation, self.stdout, self.stderr
        );
        assert!(
            self.stderr.trim().is_empty(),
            "`eucli-as {}` must keep stderr empty on success\nstderr: {}",
            self.invocation,
            self.stderr
        );
        self.stdout_json()
    }

    fn expect_failure(self, expected_code: i32) -> Value {
        assert_eq!(
            self.code, expected_code,
            "`eucli-as {}` must exit with {expected_code}\nstdout: {}\nstderr: {}",
            self.invocation, self.stdout, self.stderr
        );
        assert!(
            self.stdout.trim().is_empty(),
            "`eucli-as {}` must keep stdout empty on failure\nstdout: {}",
            self.invocation,
            self.stdout
        );
        self.stderr_json()
    }
}

struct CliHarness {
    config_path: PathBuf,
}

impl CliHarness {
    fn new(config_path: PathBuf) -> Self {
        Self { config_path }
    }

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

    fn spawn_watch(&self, session_id: &str, after_seq: u64) -> Child {
        let after_seq_arg = after_seq.to_string();
        let mut command = self.command(&[
            "session",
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
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn `eucli-as session watch`")
    }
}

struct WatchOutcome {
    status: ExitStatus,
    lines: Vec<String>,
}

async fn collect_watch(mut child: Child) -> WatchOutcome {
    let stdout = child.stdout.take().expect("watch stdout must be piped");
    let mut lines = BufReader::new(stdout).lines();

    let read_stdout = async move {
        let mut collected = Vec::new();
        while let Some(line) = lines
            .next_line()
            .await
            .expect("read `eucli-as session watch` stdout")
        {
            collected.push(line);
        }
        collected
    };

    let wait_child = async move {
        match tokio::time::timeout(WATCH_TIMEOUT, child.wait()).await {
            Ok(result) => result.expect("wait for `eucli-as session watch`"),
            Err(_) => {
                let _ = child.kill().await;
                panic!("`eucli-as session watch` did not exit within {WATCH_TIMEOUT:?}");
            }
        }
    };

    let (status, lines) = tokio::join!(wait_child, read_stdout);
    WatchOutcome { status, lines }
}

// ---------------------------------------------------------------------------
// In-process scheduler fixture
// ---------------------------------------------------------------------------

struct TestServer {
    data_dir: TempDir,
    workspace_dir: TempDir,
    client_dir: TempDir,
    config_path: PathBuf,
    port: u16,
    api_key: String,
    manager: SessionManager,
    plugin_host: PluginHost,
    shutdown_tx: oneshot::Sender<()>,
    server_task: JoinHandle<std::io::Result<()>>,
}

impl TestServer {
    async fn start(store_index_url: Option<String>) -> Self {
        let data_dir = tempdir().expect("create temporary data_dir");
        let workspace_dir = tempdir().expect("create temporary workspace cwd");
        let client_dir = tempdir().expect("create temporary client config dir");
        let config_path = client_dir.path().join("client.json");

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind real TCP listener");
        let addr = listener.local_addr().unwrap();

        let config = ServerConfig {
            host: "127.0.0.1".to_string(),
            port: addr.port(),
            data_dir: data_dir.path().to_path_buf(),
            instance_suffix: Some("cli-e2e".to_string()),
            api_key: None,
            max_concurrent_sessions: 4,
            default_idle_ttl_secs: 300,
            default_permission_timeout_secs: 30,
            default_elicitation_timeout_secs: 30,
            plugin_store_index_url: store_index_url,
            plugin_store_allowed_hosts: vec!["127.0.0.1".to_string(), "localhost".to_string()],
            ..ServerConfig::default()
        };

        let auth = AuthConfig::load_or_init(
            &config.data_dir,
            config.port,
            config.port_override,
            config.api_key.as_deref(),
        )
        .expect("initialize AuthConfig");

        let api_key = auth.api_key().to_string();
        let store = Store::open(config.data_dir.join("scheduler.db")).expect("open SQLite store");
        let attachments = AttachmentStore::from_data_dir_with_limit(
            &config.data_dir,
            config.max_attachment_bytes,
        );
        let host_version = env!("CARGO_PKG_VERSION").to_string();
        let plugin_host = PluginHost::new(
            config.data_dir.clone(),
            host_version.clone(),
            Duration::from_secs(config.plugin_heartbeat_interval_secs),
            Duration::from_secs(config.plugin_heartbeat_timeout_secs),
        )
        .expect("create PluginHost");

        let driver = Arc::new(PluginAgentDriver::new(plugin_host.clone()));
        let manager = SessionManager::new(
            config.clone(),
            plugin_host.clone(),
            attachments,
            store,
            driver,
        )
        .expect("create SessionManager");

        let store_client = StoreIndexClient::new(
            config.plugin_store_index_url.clone(),
            config.plugin_store_allowed_hosts.clone(),
        );
        let drain_manager = manager.clone();
        let drain_hook: DrainSessionsHook = Arc::new(move |plugin_id: String| {
            let mgr = drain_manager.clone();
            Box::pin(async move {
                mgr.drain_sessions_for_plugin(&plugin_id)
                    .await
                    .map(|_| ())
                    .map_err(|err| err.to_string())
            })
        });
        let hooks = Arc::new(HostLifecycleHooks::new(
            plugin_host.clone(),
            Some(drain_hook),
        ));
        let lifecycle = Arc::new(PluginLifecycleManager::new(
            config.data_dir.clone(),
            host_version,
            store_client,
            hooks,
        ));

        let app = build_router(Arc::new(AppState::new(
            config,
            auth,
            manager.clone(),
            plugin_host.clone(),
            lifecycle,
        )));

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
            plugin_host,
            shutdown_tx,
            server_task,
        }
    }

    fn base_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    async fn close(self) {
        let TestServer {
            data_dir,
            workspace_dir,
            client_dir,
            manager,
            plugin_host,
            shutdown_tx,
            server_task,
            ..
        } = self;

        let _ = shutdown_tx.send(());
        let serve_result = tokio::time::timeout(CLI_TIMEOUT, server_task)
            .await
            .expect("timed out waiting for HTTP server shutdown")
            .expect("HTTP server task panicked");
        serve_result.expect("HTTP server exited with error");

        manager.shutdown().await;
        plugin_host.shutdown_all().await;
        drop(manager);
        drop(plugin_host);

        data_dir.close().expect("close temporary data_dir");
        workspace_dir
            .close()
            .expect("close temporary workspace_dir");
        client_dir.close().expect("close temporary client_dir");
    }
}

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
async fn cli_binary_explicit_config_fail_fast_ping_and_auth() {
    let server = TestServer::start(None).await;
    let cli = CliHarness::new(server.config_path.clone());
    let server_url = server.base_url();

    // Missing server URL fails fast with `config_error` on stderr.
    let err = cli.run(&["ping"]).await.expect_failure(1);
    assert_eq!(err["status"], "failed");
    assert_eq!(err["code"], "config_error");
    assert!(
        err["reason"]
            .as_str()
            .unwrap()
            .contains("missing server URL")
    );

    // `client path` reports the resolved config path.
    let path_view = cli.run(&["client", "path"]).await.expect_success();
    assert_eq!(
        path_view["config_path"],
        json!(path_arg(&server.config_path))
    );

    // `client set server` persists the URL; `ping` works without an API key.
    let view = cli
        .run(&["client", "set", "server", &server_url])
        .await
        .expect_success();
    assert_eq!(view["server"], json!(server_url));
    assert_eq!(view["has_api_key"], false);

    let health = cli.run(&["ping"]).await.expect_success();
    assert_eq!(health["status"], "ok");
    assert_eq!(health["service"], "eucli-agent-scheduler");
    assert_eq!(health["instance_suffix"], "cli-e2e");
    assert_eq!(health["active_sessions"], 0);

    // Authenticated `/v1/*` command without an API key fails locally before network.
    let err = cli.run(&["plugin", "list"]).await.expect_failure(1);
    assert_eq!(err["code"], "config_error");
    assert!(err["reason"].as_str().unwrap().contains("missing API key"));

    // `client set key` & `client show` store and mask the key without leaking it.
    let set_key = cli.run(&["client", "set", "key", &server.api_key]).await;
    assert!(!set_key.stdout.contains(server.api_key.as_str()));
    let key_view = set_key.expect_success();
    assert_eq!(key_view["has_api_key"], true);

    let shown = cli.run(&["client", "show"]).await;
    assert!(!shown.stdout.contains(server.api_key.as_str()));
    let shown_json = shown.expect_success();
    assert_eq!(shown_json["server"], json!(server_url));
    assert_eq!(shown_json["has_api_key"], true);

    // Wrong `--key` override surfaces HTTP 401 on stderr.
    let unauth = cli
        .run(&["--key", "wrong-key", "plugin", "list"])
        .await
        .expect_failure(1);
    assert_eq!(unauth["status"], "failed");
    assert_eq!(unauth["code"], "unauthorized");
    assert_eq!(unauth["http_status"], 401);

    // Valid configured key lists empty plugins.
    let plugins = cli.run(&["plugin", "list"]).await.expect_success();
    assert_eq!(plugins["plugins"], json!([]));

    server.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cli_binary_plugin_import_manage_store_and_remove() {
    let mock_store = MockStoreServer::start("store-mock").await;
    let server = TestServer::start(Some(mock_store.index_url.clone())).await;
    let cli = CliHarness::new(server.config_path.clone());

    cli.run(&["client", "set", "server", &server.base_url()])
        .await
        .expect_success();
    cli.run(&["client", "set", "key", &server.api_key])
        .await
        .expect_success();

    // Import a local plugin ZIP archive.
    let zip_path = server.workspace_dir.path().join("mock-imported.zip");
    std::fs::write(
        &zip_path,
        build_mock_plugin_zip("mock-imported", "0.1.0", json!({ "echoConfig": false })),
    )
    .unwrap();
    let imported = cli
        .run(&["plugin", "import", path_arg(&zip_path)])
        .await
        .expect_success();
    assert_eq!(imported["plugin"]["id"], "mock-imported");
    assert_eq!(imported["plugin"]["version"], "0.1.0");
    assert_eq!(imported["plugin"]["enabled"], true);

    // List and show with live option probing.
    let listed = cli.run(&["plugin", "list"]).await.expect_success();
    assert!(
        listed["plugins"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["id"] == "mock-imported")
    );

    let shown = cli
        .run(&[
            "plugin",
            "show",
            "mock-imported",
            "--probe-options",
            "--cwd",
            path_arg(server.workspace_dir.path()),
        ])
        .await
        .expect_success();
    assert_eq!(shown["plugin"]["id"], "mock-imported");
    assert!(
        shown["options"]
            .as_array()
            .unwrap()
            .iter()
            .any(|opt| opt["id"] == "model")
    );

    // Update user config, disable, re-enable, and inspect install state.
    let configured = cli
        .run(&[
            "plugin",
            "config",
            "mock-imported",
            "--json",
            r#"{"echoConfig":true}"#,
        ])
        .await
        .expect_success();
    assert_eq!(configured["plugin"]["user_config"]["echoConfig"], true);

    let disabled = cli
        .run(&["plugin", "disable", "mock-imported"])
        .await
        .expect_success();
    assert_eq!(disabled["plugin"]["enabled"], false);

    let enabled = cli
        .run(&["plugin", "enable", "mock-imported"])
        .await
        .expect_success();
    assert_eq!(enabled["plugin"]["enabled"], true);

    let state = cli
        .run(&["plugin", "install-state", "mock-imported"])
        .await
        .expect_success();
    assert_eq!(state["install_state"]["pluginId"], "mock-imported");

    // Store catalog listing, versioned install, and update.
    let store = cli.run(&["store", "list"]).await.expect_success();
    assert_eq!(store["catalog"]["schemaVersion"], 1);
    assert!(
        store["plugins"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["id"] == "store-mock")
    );

    let installed = cli
        .run(&["plugin", "install", "store-mock", "--version", "0.1.0"])
        .await
        .expect_success();
    assert_eq!(installed["plugin"]["version"], "0.1.0");

    let updated = cli
        .run(&["plugin", "update", "store-mock"])
        .await
        .expect_success();
    assert_eq!(updated["plugin"]["version"], "0.2.0");

    // Remove plugin with `--purge-data` and verify 404 afterwards.
    let removed = cli
        .run(&["plugin", "remove", "mock-imported", "--purge-data"])
        .await
        .expect_success();
    assert_eq!(
        removed,
        json!({ "removed": true, "plugin_id": "mock-imported", "purged_data": true })
    );

    let missing = cli
        .run(&["plugin", "show", "mock-imported"])
        .await
        .expect_failure(1);
    assert_eq!(missing["http_status"], 404);
    assert_eq!(missing["code"], "not_found");

    server.close().await;
    mock_store.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cli_binary_session_multimodal_steer_permission_elicitation_resume_and_watch() {
    let server = TestServer::start(None).await;
    let cli = CliHarness::new(server.config_path.clone());

    cli.run(&["client", "set", "server", &server.base_url()])
        .await
        .expect_success();
    cli.run(&["client", "set", "key", &server.api_key])
        .await
        .expect_success();

    // Import the full-capability mock plugin.
    let zip_path = server.workspace_dir.path().join("mock-e2e.zip");
    std::fs::write(
        &zip_path,
        build_mock_plugin_zip("mock-e2e", "0.1.0", json!({})),
    )
    .unwrap();
    cli.run(&["plugin", "import", path_arg(&zip_path)])
        .await
        .expect_success();

    // Create session with options and wait for initial idle.
    let created = cli
        .run(&[
            "session",
            "new",
            "--plugin",
            "mock-e2e",
            "--cwd",
            path_arg(server.workspace_dir.path()),
            "--option",
            "temperature=0.5",
            "--model",
            "mock-fast",
        ])
        .await
        .expect_success();
    let session_id = created["record"]["id"].as_str().unwrap().to_string();
    assert_eq!(created["record"]["plugin_id"], "mock-e2e");

    poll_session_detail(&cli, &session_id, "initial idle", |d| {
        d["record"]["state"] == "idle"
    })
    .await;

    // Multimodal prompt with `--image` and `--wait`.
    let image_path = server.workspace_dir.path().join("diagram.png");
    std::fs::write(&image_path, b"\x89PNG\r\n\x1a\nfake-cli-image").unwrap();
    let waited = cli
        .run(&[
            "session",
            "prompt",
            &session_id,
            "inspect image",
            "--image",
            path_arg(&image_path),
            "--wait",
            "--timeout",
            "30",
        ])
        .await
        .expect_success();
    assert_eq!(waited["status"], "completed");
    assert_eq!(waited["stop_reason"], "end_turn");
    assert_eq!(waited["turn"], 1);
    assert!(
        waited["session"]["snapshot"]["assistant_text_preview"]
            .as_str()
            .unwrap()
            .contains("images=1 mimes=image/png")
    );

    // Mid-turn steering (`SLOW_STEER`).
    cli.run(&["session", "prompt", &session_id, "SLOW_STEER running"])
        .await
        .expect_success();
    poll_session_detail(&cli, &session_id, "running for steer", |d| {
        d["record"]["state"] == "running"
    })
    .await;
    let steered = cli
        .run(&["session", "steer", &session_id, "pivot now"])
        .await
        .expect_success();
    assert_eq!(steered["outcome"], "injected");
    let after_steer = poll_session_detail(&cli, &session_id, "idle after steer", |d| {
        d["record"]["state"] == "idle"
    })
    .await;
    assert!(
        after_steer["snapshot"]["assistant_text_preview"]
            .as_str()
            .unwrap()
            .contains("steered(injected):pivot now")
    );

    // Permission approval via non-hanging `prompt --wait` (`waiting_permission`).
    let perm_wait = cli
        .run(&[
            "session",
            "prompt",
            &session_id,
            "ASK_PERMISSION approve flow",
            "--wait",
            "--timeout",
            "30",
        ])
        .await
        .expect_success();
    assert_eq!(perm_wait["status"], "waiting_permission");
    let perm_req_id = perm_wait["permission"]["request_id"]
        .as_str()
        .expect("waiting_permission must expose request_id")
        .to_string();

    let approved = cli
        .run(&[
            "permission",
            "approve",
            &session_id,
            &perm_req_id,
            "--option-id",
            "allow_once",
            "--reason",
            "approved by cli test",
        ])
        .await
        .expect_success();
    assert_eq!(approved["answered"], true);
    poll_session_detail(&cli, &session_id, "idle after approve", |d| {
        d["record"]["state"] == "idle"
    })
    .await;

    // Permission denial via `prompt --wait`.
    let deny_wait = cli
        .run(&[
            "session",
            "prompt",
            &session_id,
            "ASK_PERMISSION deny flow",
            "--wait",
            "--timeout",
            "30",
        ])
        .await
        .expect_success();
    assert_eq!(deny_wait["status"], "waiting_permission");
    let deny_req_id = deny_wait["permission"]["request_id"]
        .as_str()
        .unwrap()
        .to_string();
    let denied = cli
        .run(&[
            "permission",
            "deny",
            &session_id,
            &deny_req_id,
            "--reason",
            "denied by cli test",
        ])
        .await
        .expect_success();
    assert_eq!(denied["answered"], true);
    poll_session_detail(&cli, &session_id, "idle after deny", |d| {
        d["record"]["state"] == "idle"
    })
    .await;

    // Elicitation submit via non-hanging `prompt --wait` (`waiting_input`).
    let form_wait = cli
        .run(&[
            "session",
            "prompt",
            &session_id,
            "ASK_FORM submit flow",
            "--wait",
            "--timeout",
            "30",
        ])
        .await
        .expect_success();
    assert_eq!(form_wait["status"], "waiting_input");
    let elic_req_id = form_wait["elicitation"]["request_id"]
        .as_str()
        .expect("waiting_input must expose elicitation.request_id")
        .to_string();
    let submitted = cli
        .run(&[
            "elicitation",
            "submit",
            &session_id,
            &elic_req_id,
            "--field",
            "project_name=alpha",
            "--field",
            "env=prod",
            "--field",
            "confirm=true",
        ])
        .await
        .expect_success();
    assert_eq!(submitted["answered"], true);
    assert_eq!(submitted["status"], "submitted");
    let after_submit =
        poll_session_detail(&cli, &session_id, "idle after elicitation submit", |d| {
            d["record"]["state"] == "idle"
        })
        .await;
    assert!(
        after_submit["snapshot"]["assistant_text_preview"]
            .as_str()
            .unwrap()
            .contains("form=submitted")
    );

    // Elicitation cancel via `prompt --wait`.
    let cancel_form_wait = cli
        .run(&[
            "session",
            "prompt",
            &session_id,
            "ASK_FORM cancel flow",
            "--wait",
            "--timeout",
            "30",
        ])
        .await
        .expect_success();
    assert_eq!(cancel_form_wait["status"], "waiting_input");
    let cancel_elic_id = cancel_form_wait["elicitation"]["request_id"]
        .as_str()
        .unwrap()
        .to_string();
    let cancelled_elic = cli
        .run(&["elicitation", "cancel", &session_id, &cancel_elic_id])
        .await
        .expect_success();
    assert_eq!(cancelled_elic["answered"], true);
    assert_eq!(cancelled_elic["status"], "cancelled");
    let after_cancel_elic =
        poll_session_detail(&cli, &session_id, "idle after elicitation cancel", |d| {
            d["record"]["state"] == "idle"
        })
        .await;
    let last_seq = after_cancel_elic["record"]["last_seq"].as_u64().unwrap();

    // Live NDJSON streaming via `session watch --until-idle`.
    let watch_child = cli.spawn_watch(&session_id, last_seq);
    let watch_task = tokio::spawn(collect_watch(watch_child));

    cli.run(&["session", "prompt", &session_id, "hello watch"])
        .await
        .expect_success();
    let watch = tokio::time::timeout(WATCH_TIMEOUT + CLI_TIMEOUT, watch_task)
        .await
        .expect("watch finished in time")
        .expect("watch collector task succeeded");
    assert_eq!(watch.status.code(), Some(0));
    let mut saw_delta = false;
    let mut saw_finished = false;
    for line in &watch.lines {
        let ev: Value = serde_json::from_str(line).expect("NDJSON line must parse as JSON");
        match ev["type"].as_str() {
            Some("message.delta") => saw_delta = true,
            Some("turn.finished") => saw_finished = true,
            _ => {}
        }
    }
    assert!(saw_delta && saw_finished, "watch lines: {:#?}", watch.lines);

    // Persisted events check.
    let events_json = cli
        .run(&[
            "session",
            "events",
            &session_id,
            "--after-seq",
            "0",
            "--limit",
            "200",
        ])
        .await
        .expect_success();
    let types: Vec<&str> = events_json["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["type"].as_str())
        .collect();
    for expected in [
        "session.started",
        "turn.started",
        "steer.submitted",
        "steer.applied",
        "permission.requested",
        "elicitation.pending",
        "elicitation.resolved",
        "turn.finished",
    ] {
        assert!(types.contains(&expected), "missing {expected} in {types:?}");
    }

    // Cancel an in-flight turn.
    cli.run(&["session", "prompt", &session_id, "SLOW_STEER cancel me"])
        .await
        .expect_success();
    poll_session_detail(&cli, &session_id, "running before cancel", |d| {
        d["record"]["state"] == "running"
    })
    .await;
    let cancelled = cli
        .run(&["session", "cancel", &session_id])
        .await
        .expect_success();
    assert_eq!(cancelled["cancelled"], true);
    poll_session_detail(&cli, &session_id, "idle after cancel", |d| {
        d["record"]["state"] == "idle"
    })
    .await;

    // Stop, resume, run a post-resume prompt, then purge.
    let stopped = cli
        .run(&["session", "stop", &session_id])
        .await
        .expect_success();
    assert_eq!(stopped, json!({ "stopped": true, "purged": false }));

    let resumed = cli
        .run(&["session", "resume", &session_id, "--option", "mode=plan"])
        .await
        .expect_success();
    assert_eq!(resumed["record"]["id"], session_id);
    let resumed_idle = poll_session_detail(&cli, &session_id, "idle after resume", |d| {
        d["record"]["state"] == "idle" && d["record"]["resume_count"].as_u64().unwrap_or(0) >= 1
    })
    .await;
    assert_eq!(resumed_idle["record"]["resume_count"], 1);

    let after_resume_turn = cli
        .run(&[
            "session",
            "prompt",
            &session_id,
            "after resume",
            "--wait",
            "--timeout",
            "30",
        ])
        .await
        .expect_success();
    assert_eq!(after_resume_turn["status"], "completed");

    let purged = cli
        .run(&["session", "stop", &session_id, "--purge"])
        .await
        .expect_success();
    assert_eq!(purged, json!({ "stopped": true, "purged": true }));

    let gone = cli
        .run(&["session", "show", &session_id])
        .await
        .expect_failure(1);
    assert_eq!(gone["http_status"], 404);
    assert_eq!(gone["code"], "not_found");

    server.close().await;
}
