//! End-to-end tests for `eucli-as key`, `eucli-as workflow` (`wf`), and
//! `eucli-as guide` against a real HTTP/SSE scheduler server and the compiled
//! `mock_agent_plugin` binary.

use std::collections::HashSet;
use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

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
use eucli_agent_scheduler::plugin::store_index::StoreIndexClient;
use eucli_agent_scheduler::plugin::{DrainSessionsHook, HostLifecycleHooks};
use eucli_agent_scheduler::store::Store;
use eucli_agent_scheduler::{AppState, build_router};
use serde_json::{Value, json};
use tempfile::{TempDir, tempdir};
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;
use tokio::process::Command;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use zip::ZipWriter;
use zip::write::SimpleFileOptions;

const CLI_CMD_TIMEOUT: Duration = Duration::from_secs(60);
const ISOLATED_ENV_VARS: [&str; 3] = ["EUCLI_AS_CONFIG", "EUCLI_AS_SERVER", "EUCLI_AS_KEY"];

fn path_arg(path: &Path) -> &str {
    path.to_str()
        .expect("temporary directory paths must be valid UTF-8")
}

fn target_binary_rel() -> &'static str {
    if cfg!(windows) {
        "bin/mock_agent_plugin.exe"
    } else {
        "bin/mock_agent_plugin"
    }
}

fn build_mock_plugin_zip(id: &str) -> Vec<u8> {
    let manifest = PluginManifest {
        protocol_version: PLUGIN_PROTOCOL_VERSION,
        id: id.to_string(),
        name: format!("Mock Workflow Plugin {id}"),
        description: "CLI workflow & multi-key E2E plugin".to_string(),
        version: "0.1.0".to_string(),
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
            path: target_binary_rel().to_string(),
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

    let bin_bytes = std::fs::read(PathBuf::from(env!("CARGO_BIN_EXE_mock_agent_plugin")))
        .expect("read compiled mock_agent_plugin binary");
    let mut cursor = Cursor::new(Vec::new());
    {
        let mut zip = ZipWriter::new(&mut cursor);
        let file_opts = SimpleFileOptions::default().unix_permissions(0o644);
        let exec_opts = SimpleFileOptions::default().unix_permissions(0o755);

        zip.start_file("manifest.json", file_opts).unwrap();
        zip.write_all(&serde_json::to_vec_pretty(&manifest).unwrap())
            .unwrap();
        zip.start_file("config.json", file_opts).unwrap();
        zip.write_all(b"{}").unwrap();
        zip.start_file(target_binary_rel(), exec_opts).unwrap();
        zip.write_all(&bin_bytes).unwrap();
        zip.finish().unwrap();
    }
    cursor.into_inner()
}

fn program_write_spec(cwd: &Path, text: &str) -> (String, Vec<String>) {
    if cfg!(windows) {
        let escaped = text.replace('\'', "''");
        (
            "powershell".to_string(),
            vec![
                "-NoProfile".to_string(),
                "-Command".to_string(),
                format!(
                    "[Console]::OutputEncoding = [System.Text.Encoding]::UTF8; \
                     [Console]::Out.Write('{escaped}')"
                ),
            ],
        )
    } else {
        let _ = cwd;
        let escaped = text.replace('\'', "'\\''");
        (
            "sh".to_string(),
            vec!["-c".to_string(), format!("printf '%s' '{escaped}'")],
        )
    }
}

fn program_echo_env_stdin_spec(env_key: &str) -> (String, Vec<String>) {
    if cfg!(windows) {
        (
            "powershell".to_string(),
            vec![
                "-NoProfile".to_string(),
                "-Command".to_string(),
                format!(
                    "[Console]::InputEncoding = [System.Text.Encoding]::UTF8; \
                     [Console]::OutputEncoding = [System.Text.Encoding]::UTF8; \
                     $s = [Console]::In.ReadToEnd(); \
                     [Console]::Out.Write('ENV=' + $env:{env_key} + '|STDIN=' + $s)"
                ),
            ],
        )
    } else {
        (
            "sh".to_string(),
            vec![
                "-c".to_string(),
                format!("s=$(cat); printf 'ENV=%s|STDIN=%s' \"${env_key}\" \"$s\""),
            ],
        )
    }
}

fn program_sleep_spec() -> (String, Vec<String>) {
    if cfg!(windows) {
        (
            "powershell".to_string(),
            vec![
                "-NoProfile".to_string(),
                "-Command".to_string(),
                "Start-Sleep -Seconds 30".to_string(),
            ],
        )
    } else {
        (
            "sh".to_string(),
            vec!["-c".to_string(), "sleep 30".to_string()],
        )
    }
}

// ---------------------------------------------------------------------------
// Subprocess & Server harnesses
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
                "`eucli-as {}` expected single JSON on stdout (exit {}, err: {err})\nstdout: {}\nstderr: {}",
                self.invocation, self.code, self.stdout, self.stderr
            )
        })
    }

    fn stdout_ndjson(&self) -> Vec<Value> {
        self.stdout
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| {
                serde_json::from_str::<Value>(line).unwrap_or_else(|err| {
                    panic!(
                        "`eucli-as {}` invalid NDJSON line ({err}): {line}\nstderr: {}",
                        self.invocation, self.stderr
                    )
                })
            })
            .collect()
    }

    fn stderr_json(&self) -> Value {
        serde_json::from_str(self.stderr.trim()).unwrap_or_else(|err| {
            panic!(
                "`eucli-as {}` expected structured JSON on stderr (exit {}, err: {err})\nstdout: {}\nstderr: {}",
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
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_eucli-as"));
        cmd.arg("--config").arg(&self.config_path);
        for var in ISOLATED_ENV_VARS {
            cmd.env_remove(var);
        }
        cmd.args(args);
        cmd.kill_on_drop(true);
        cmd
    }

    async fn run(&self, args: &[&str]) -> CliOutput {
        let mut cmd = self.command(args);
        let invocation = args.join(" ");
        let output = tokio::time::timeout(CLI_CMD_TIMEOUT, cmd.output())
            .await
            .unwrap_or_else(|_| panic!("`eucli-as {invocation}` timed out"))
            .unwrap_or_else(|err| panic!("failed to spawn `eucli-as {invocation}`: {err}"));
        CliOutput {
            invocation,
            code: output.status.code().expect("numeric exit code"),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        }
    }

    async fn run_with_stdin(&self, args: &[&str], stdin_payload: &str) -> CliOutput {
        let mut cmd = self.command(args);
        let invocation = args.join(" ");
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd
            .spawn()
            .unwrap_or_else(|err| panic!("failed to spawn `eucli-as {invocation}`: {err}"));
        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(stdin_payload.as_bytes()).await.unwrap();
            stdin.shutdown().await.unwrap();
        }
        let output = tokio::time::timeout(CLI_CMD_TIMEOUT, child.wait_with_output())
            .await
            .unwrap_or_else(|_| panic!("`eucli-as {invocation}` timed out"))
            .unwrap_or_else(|err| panic!("failed waiting on `eucli-as {invocation}`: {err}"));
        CliOutput {
            invocation,
            code: output.status.code().expect("numeric exit code"),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        }
    }
}

struct TestServer {
    data_dir: TempDir,
    workspace_dir: TempDir,
    client_dir: TempDir,
    config_path: PathBuf,
    port: u16,
    api_key: String,
    state: Arc<AppState>,
    shutdown_tx: oneshot::Sender<()>,
    server_task: JoinHandle<std::io::Result<()>>,
}

impl TestServer {
    async fn start() -> Self {
        let data_dir = tempdir().expect("create data_dir");
        let workspace_dir = tempdir().expect("create workspace_dir");
        let client_dir = tempdir().expect("create client_dir");
        let config_path = client_dir.path().join("client.json");

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind TCP");
        let addr = listener.local_addr().unwrap();

        let config = ServerConfig {
            host: "127.0.0.1".to_string(),
            port: addr.port(),
            data_dir: data_dir.path().to_path_buf(),
            instance_suffix: Some("cli-wf-e2e".to_string()),
            api_key: None,
            default_idle_ttl_secs: 300,
            default_permission_timeout_secs: 30,
            default_elicitation_timeout_secs: 30,
            ..ServerConfig::default()
        };
        let auth = AuthConfig::load_or_init(
            &config.data_dir,
            config.port,
            config.port_override,
            config.api_key.as_deref(),
        )
        .expect("init auth");
        let api_key = auth.api_key().to_string();
        let store = Store::open(config.data_dir.join("scheduler.db")).expect("open sqlite");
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
        let drain_mgr = manager.clone();
        let drain_hook: DrainSessionsHook = Arc::new(move |plugin_id: String| {
            let mgr = drain_mgr.clone();
            Box::pin(async move {
                mgr.drain_sessions_for_plugin(&plugin_id)
                    .await
                    .map(|_| ())
                    .map_err(|err| err.to_string())
            })
        });
        let store_client = StoreIndexClient::new(
            config.plugin_store_index_url.clone(),
            config.plugin_store_allowed_hosts.clone(),
        );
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
        let state = Arc::new(AppState::new(config, auth, manager, plugin_host, lifecycle));
        let app = build_router(Arc::clone(&state));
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
            state,
            shutdown_tx,
            server_task,
        }
    }

    fn base_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    async fn configure_master_cli(&self) -> CliHarness {
        let cli = CliHarness::new(self.config_path.clone());
        cli.run(&["client", "set", "server", &self.base_url()])
            .await
            .expect_success();
        cli.run(&["client", "set", "key", &self.api_key])
            .await
            .expect_success();
        cli
    }

    async fn import_mock_plugin(&self, cli: &CliHarness, plugin_id: &str) {
        let zip_path = self.workspace_dir.path().join(format!("{plugin_id}.zip"));
        std::fs::write(&zip_path, build_mock_plugin_zip(plugin_id)).unwrap();
        let imported = cli
            .run(&["plugin", "import", path_arg(&zip_path)])
            .await
            .expect_success();
        assert_eq!(imported["plugin"]["id"], plugin_id);
    }

    async fn close(self) {
        let _ = self.shutdown_tx.send(());
        let _ = tokio::time::timeout(CLI_CMD_TIMEOUT, self.server_task).await;
        self.state.workflows.shutdown().await;
        self.state.manager.shutdown().await;
        self.state.plugin_host.shutdown_all().await;
        drop(self.state);
        self.data_dir.close().expect("close data_dir");
        self.workspace_dir.close().expect("close workspace_dir");
        self.client_dir.close().expect("close client_dir");
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cli_multikey_lifecycle_rbac_isolation_and_revocation() {
    let server = TestServer::start().await;
    let cli = server.configure_master_cli().await;
    server.import_mock_plugin(&cli, "mock-wf-a").await;
    server.import_mock_plugin(&cli, "mock-wf-b").await;

    // Issue two scoped client keys via `eucli-as key create`.
    let created_a = cli
        .run(&[
            "key",
            "create",
            "--name",
            "client-a",
            "--scope",
            "own_sessions",
            "--allow-plugin",
            "mock-wf-a",
        ])
        .await
        .expect_success();
    let key_a_secret = created_a["key"].as_str().unwrap().to_string();
    let key_a_id = created_a["record"]["id"].as_str().unwrap().to_string();
    assert!(key_a_secret.starts_with("eas_"));
    assert_eq!(created_a["record"]["scopes"], json!(["own_sessions"]));
    assert_eq!(created_a["record"]["allowed_plugins"], json!(["mock-wf-a"]));

    let created_b = cli
        .run(&[
            "key",
            "create",
            "--name",
            "client-b",
            "--scope",
            "own_sessions",
        ])
        .await
        .expect_success();
    let key_b_secret = created_b["key"].as_str().unwrap().to_string();

    // `key list` and `key get` never expose plaintext secrets.
    let listed = cli.run(&["key", "list"]).await.expect_success();
    assert_eq!(listed["keys"].as_array().unwrap().len(), 2);
    assert!(!listed.to_string().contains(&key_a_secret));

    let fetched_a = cli.run(&["key", "get", &key_a_id]).await.expect_success();
    assert_eq!(fetched_a["record"]["name"], "client-a");

    // Client key A cannot manage keys (403 forbidden).
    let forbidden_keys = cli
        .run(&["--key", &key_a_secret, "key", "list"])
        .await
        .expect_failure(1);
    assert_eq!(forbidden_keys["http_status"], 403);
    assert_eq!(forbidden_keys["code"], "forbidden");

    // Client key A creates a workflow owned by key A.
    let wf_file = server.workspace_dir.path().join("key_a_wf.json");
    let wf_json = json!({
        "name": "Key A Workflow",
        "nodes": [{
            "id": "a1",
            "kind": "agent",
            "plugin_id": "mock-wf-a",
            "cwd": path_arg(server.workspace_dir.path()),
            "prompt": "hello from key A"
        }]
    });
    std::fs::write(&wf_file, serde_json::to_string_pretty(&wf_json).unwrap()).unwrap();

    let created_wf = cli
        .run(&[
            "--key",
            &key_a_secret,
            "workflow",
            "create",
            "--file",
            path_arg(&wf_file),
        ])
        .await
        .expect_success();
    let wf_a_id = created_wf["workflow"]["id"].as_str().unwrap().to_string();
    assert_eq!(created_wf["workflow"]["owner_key_id"], key_a_id);

    // Client key A is blocked from running disallowed plugin `mock-wf-b`.
    let disallowed_file = server.workspace_dir.path().join("disallowed_wf.json");
    std::fs::write(
        &disallowed_file,
        serde_json::to_string_pretty(&json!({
            "name": "Disallowed Plugin WF",
            "nodes": [{
                "id": "b1",
                "kind": "agent",
                "plugin_id": "mock-wf-b",
                "cwd": path_arg(server.workspace_dir.path()),
                "prompt": "should fail"
            }]
        }))
        .unwrap(),
    )
    .unwrap();
    let bad_wf = cli
        .run(&[
            "--key",
            &key_a_secret,
            "workflow",
            "create",
            "--file",
            path_arg(&disallowed_file),
        ])
        .await
        .expect_success();
    let bad_wf_id = bad_wf["workflow"]["id"].as_str().unwrap();
    let plugin_denied = cli
        .run(&["--key", &key_a_secret, "workflow", "run", bad_wf_id])
        .await
        .expect_failure(1);
    assert_eq!(plugin_denied["http_status"], 403);
    assert_eq!(plugin_denied["code"], "forbidden");
    assert_eq!(plugin_denied["errors"][0]["code"], "plugin_forbidden");

    // Cross-key isolation: client key B sees zero workflows and gets 403 on key A's workflow.
    let list_b = cli
        .run(&["--key", &key_b_secret, "workflow", "list"])
        .await
        .expect_success();
    assert_eq!(list_b["workflows"], json!([]));

    let cross_get = cli
        .run(&["--key", &key_b_secret, "workflow", "get", &wf_a_id])
        .await
        .expect_failure(1);
    assert_eq!(cross_get["http_status"], 403);
    assert_eq!(cross_get["code"], "forbidden");

    // Revoke key A -> subsequent requests using key A immediately fail with 401 unauthorized.
    let revoked = cli
        .run(&["key", "revoke", &key_a_id])
        .await
        .expect_success();
    assert_eq!(revoked["revoked"], true);
    assert!(revoked["record"]["revoked_at"].as_str().is_some());

    let after_revoke = cli
        .run(&["--key", &key_a_secret, "workflow", "list"])
        .await
        .expect_failure(1);
    assert_eq!(after_revoke["http_status"], 401);
    assert_eq!(after_revoke["code"], "unauthorized");

    server.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cli_workflow_import_validate_direct_edit_replace_and_delete() {
    let server = TestServer::start().await;
    let cli = server.configure_master_cli().await;
    server.import_mock_plugin(&cli, "mock-editor").await;
    let cwd = path_arg(server.workspace_dir.path());

    // 1. Import via `--file <path.json>` and validate.
    let wf_file = server.workspace_dir.path().join("base.json");
    let (cmd, args) = program_write_spec(server.workspace_dir.path(), "seed");
    std::fs::write(
        &wf_file,
        serde_json::to_string_pretty(&json!({
            "name": "Initial Pipeline",
            "description": "from file",
            "literal_placeholder_allowlist": ["keep_old"],
            "nodes": [{
                "id": "p_seed",
                "name": "Seed Program",
                "kind": "program",
                "command": cmd,
                "args": args,
                "cwd": cwd,
                "register_output_as": "种子输出"
            }]
        }))
        .unwrap(),
    )
    .unwrap();

    let created = cli
        .run(&["workflow", "create", "--file", path_arg(&wf_file)])
        .await
        .expect_success();
    let wf_id = created["workflow"]["id"].as_str().unwrap().to_string();

    let report = cli
        .run(&["workflow", "validate", &wf_id])
        .await
        .expect_success();
    assert_eq!(report["valid"], true);
    assert_eq!(report["errors"], json!([]));

    // 2. Directly add/update Agent & Program nodes and patch allowlist without rewriting JSON.
    let with_agent = cli
        .run(&[
            "workflow",
            "node",
            "set-agent",
            &wf_id,
            "--id",
            "a_review",
            "--name",
            "Reviewer",
            "--plugin",
            "mock-editor",
            "--cwd",
            cwd,
            "--dep",
            "p_seed",
            "--prompt",
            "Review {{种子输出}} with {{node_lit}}",
            "--register-output",
            "review_out",
            "--allow-placeholder",
            "node_lit",
            "--permission-policy",
            "auto_approve",
            "--option",
            "model=mock-v2",
            "--env",
            "REVIEW_MODE=strict",
        ])
        .await
        .expect_success();
    assert_eq!(with_agent["workflow"]["nodes"].as_array().unwrap().len(), 2);

    let (echo_cmd, echo_args) = program_echo_env_stdin_spec("STAGE_IN");
    let mut set_prog_args = vec![
        "workflow",
        "node",
        "set-program",
        &wf_id,
        "--id",
        "p_temp",
        "--name",
        "Temp Postprocessor",
        "--command",
        &echo_cmd,
        "--cwd",
        cwd,
        "--dep",
        "a_review",
        "--stdin",
        "{{review_out}}",
        "--env",
        "STAGE_IN={{种子输出}}",
        "--register-output",
        "temp_out",
    ];
    for arg in &echo_args {
        set_prog_args.push("--arg");
        set_prog_args.push(arg);
    }
    let with_prog = cli.run(&set_prog_args).await.expect_success();
    assert_eq!(with_prog["workflow"]["nodes"].as_array().unwrap().len(), 3);

    let edited = cli
        .run(&[
            "workflow",
            "edit",
            &wf_id,
            "--name",
            "Refined Pipeline",
            "--description",
            "edited via CLI",
            "--add-allowlist",
            "{{wf_lit}}",
            "--remove-allowlist",
            "keep_old",
        ])
        .await
        .expect_success();
    assert_eq!(edited["workflow"]["name"], "Refined Pipeline");
    assert_eq!(edited["workflow"]["description"], "edited via CLI");
    assert_eq!(
        edited["workflow"]["literal_placeholder_allowlist"],
        json!(["wf_lit"])
    );

    // Remove the temporary node and verify readback + validation.
    let removed_node = cli
        .run(&["workflow", "node", "remove", &wf_id, "p_temp"])
        .await
        .expect_success();
    let node_ids: Vec<&str> = removed_node["workflow"]["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| n["id"].as_str().unwrap())
        .collect();
    assert_eq!(node_ids, vec!["p_seed", "a_review"]);

    let valid_after_edits = cli
        .run(&["workflow", "validate", &wf_id])
        .await
        .expect_success();
    assert_eq!(valid_after_edits["valid"], true);

    // 3. Stdin import (`--file -`), replace, and delete.
    let stdin_wf = json!({
        "name": "From Stdin",
        "nodes": [{
            "id": "only",
            "kind": "program",
            "command": cmd,
            "args": args,
            "cwd": cwd
        }]
    });
    let from_stdin = cli
        .run_with_stdin(&["wf", "create", "--file", "-"], &stdin_wf.to_string())
        .await
        .expect_success();
    let stdin_wf_id = from_stdin["workflow"]["id"].as_str().unwrap().to_string();
    assert_eq!(from_stdin["workflow"]["name"], "From Stdin");

    let replaced_file = server.workspace_dir.path().join("replaced.json");
    std::fs::write(
        &replaced_file,
        serde_json::to_string_pretty(&json!({
            "name": "Replaced Workflow",
            "nodes": [{
                "id": "r1",
                "kind": "program",
                "command": cmd,
                "args": args,
                "cwd": cwd
            }]
        }))
        .unwrap(),
    )
    .unwrap();
    let replaced = cli
        .run(&[
            "workflow",
            "replace",
            &stdin_wf_id,
            "--file",
            path_arg(&replaced_file),
        ])
        .await
        .expect_success();
    assert_eq!(replaced["workflow"]["name"], "Replaced Workflow");

    let deleted = cli
        .run(&["workflow", "delete", &stdin_wf_id])
        .await
        .expect_success();
    assert_eq!(deleted["deleted"], true);
    let gone = cli
        .run(&["workflow", "get", &stdin_wf_id])
        .await
        .expect_failure(1);
    assert_eq!(gone["http_status"], 404);

    server.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cli_workflow_mixed_agent_program_watch_placeholders_and_cancel() {
    let server = TestServer::start().await;
    let cli = server.configure_master_cli().await;
    server.import_mock_plugin(&cli, "mock-mixed").await;
    let cwd = path_arg(server.workspace_dir.path());

    let (p1_cmd, p1_args) = program_write_spec(server.workspace_dir.path(), "中文初始产物-42");
    let (p2_cmd, p2_args) = program_echo_env_stdin_spec("ORIG_REPORT");

    let wf_path = server.workspace_dir.path().join("mixed.json");
    std::fs::write(
        &wf_path,
        serde_json::to_string_pretty(&json!({
            "name": "Mixed Agent + Program DAG",
            "literal_placeholder_allowlist": ["保留字面"],
            "nodes": [
                {
                    "id": "prog_root",
                    "kind": "program",
                    "command": p1_cmd,
                    "args": p1_args,
                    "cwd": cwd,
                    "register_output_as": "初始报告"
                },
                {
                    "id": "agent_mid",
                    "kind": "agent",
                    "depends_on": ["prog_root"],
                    "plugin_id": "mock-mixed",
                    "cwd": cwd,
                    "prompt": "汇总={{初始报告}}|字面={{保留字面}}",
                    "permission_policy": "auto_approve",
                    "register_output_as": "agent_summary"
                },
                {
                    "id": "prog_leaf",
                    "kind": "program",
                    "depends_on": ["agent_mid"],
                    "command": p2_cmd,
                    "args": p2_args,
                    "cwd": cwd,
                    "stdin": "{{agent_summary}}",
                    "env": { "ORIG_REPORT": "{{初始报告}}" },
                    "register_output_as": "最终结果"
                }
            ]
        }))
        .unwrap(),
    )
    .unwrap();

    let created = cli
        .run(&["workflow", "create", "--file", path_arg(&wf_path)])
        .await
        .expect_success();
    let wf_id = created["workflow"]["id"].as_str().unwrap().to_string();

    // Run with `--watch` via short alias `wf` and verify live NDJSON stream.
    let watched = cli.run(&["wf", "run", &wf_id, "--watch"]).await;
    assert_eq!(
        watched.code, 0,
        "wf run --watch must exit 0\nstdout: {}\nstderr: {}",
        watched.stdout, watched.stderr
    );
    assert!(watched.stderr.trim().is_empty());

    let events = watched.stdout_ndjson();
    assert!(
        events.len() >= 5,
        "expected rich lifecycle NDJSON events, got: {events:?}"
    );
    let mut prev_seq = 0u64;
    let mut types = Vec::new();
    for ev in &events {
        let seq = ev["seq"].as_u64().unwrap();
        assert!(seq > prev_seq, "event seq must strictly increase");
        prev_seq = seq;
        types.push(ev["type"].as_str().unwrap().to_string());
    }
    assert_eq!(
        types.first().map(String::as_str),
        Some("workflow.run.started")
    );
    assert_eq!(
        types.last().map(String::as_str),
        Some("workflow.run.completed")
    );
    assert!(types.iter().any(|t| t == "workflow.node.output"));

    let run_id = events[0]["run_id"].as_str().unwrap().to_string();

    // Inspect runs & run detail and verify exact Chinese/English placeholder propagation.
    let runs = cli
        .run(&["workflow", "runs", &wf_id])
        .await
        .expect_success();
    assert_eq!(runs["runs"].as_array().unwrap().len(), 1);

    let detail = cli
        .run(&["workflow", "run-get", &run_id])
        .await
        .expect_success();
    assert_eq!(detail["run"]["status"], "completed");
    assert_eq!(detail["run"]["placeholders"]["初始报告"], "中文初始产物-42");
    let agent_out = detail["run"]["placeholders"]["agent_summary"]
        .as_str()
        .unwrap();
    assert!(agent_out.contains("中文初始产物-42"));
    assert!(agent_out.contains("{{保留字面}}"));
    let final_out = detail["run"]["placeholders"]["最终结果"].as_str().unwrap();
    assert!(final_out.starts_with("ENV=中文初始产物-42|STDIN="));
    assert!(final_out.contains("{{保留字面}}"));

    // Replay completed run via `workflow run-watch`.
    let replayed = cli
        .run(&["workflow", "run-watch", &run_id, "--after-seq", "0"])
        .await;
    assert_eq!(replayed.code, 0);
    assert_eq!(replayed.stdout_ndjson().len(), events.len());

    // One-shot `workflow create --file <json> --watch` creates and streams to completion.
    let oneshot = cli
        .run(&[
            "workflow",
            "create",
            "--file",
            path_arg(&wf_path),
            "--watch",
        ])
        .await;
    assert_eq!(oneshot.code, 0);
    let oneshot_events = oneshot.stdout_ndjson();
    assert_eq!(
        oneshot_events.last().unwrap()["type"],
        "workflow.run.completed"
    );

    // Launch a slow program workflow and cancel it via `workflow run-cancel`.
    let (sleep_cmd, sleep_args) = program_sleep_spec();
    let slow_path = server.workspace_dir.path().join("slow.json");
    std::fs::write(
        &slow_path,
        serde_json::to_string_pretty(&json!({
            "name": "Slow Program",
            "nodes": [{
                "id": "sleeper",
                "kind": "program",
                "command": sleep_cmd,
                "args": sleep_args,
                "cwd": cwd
            }]
        }))
        .unwrap(),
    )
    .unwrap();
    let slow_started = cli
        .run(&[
            "workflow",
            "create",
            "--file",
            path_arg(&slow_path),
            "--run",
        ])
        .await
        .expect_success();
    let slow_run_id = slow_started["run"]["id"].as_str().unwrap();
    let cancelled = cli
        .run(&["workflow", "run-cancel", slow_run_id])
        .await
        .expect_success();
    assert_eq!(cancelled["cancelled"], true);
    assert_eq!(cancelled["run"]["status"], "cancelled");

    server.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cli_workflow_preflight_errors_and_guide_contract() {
    let server = TestServer::start().await;
    let cli = server.configure_master_cli().await;
    server.import_mock_plugin(&cli, "mock-check").await;
    let cwd = path_arg(server.workspace_dir.path());

    // Create a workflow with an unregistered `{{拼错占位符}}` AND an empty-input agent node.
    let bad_path = server.workspace_dir.path().join("invalid_wf.json");
    std::fs::write(
        &bad_path,
        serde_json::to_string_pretty(&json!({
            "name": "Broken Workflow",
            "nodes": [
                {
                    "id": "bad_placeholder",
                    "kind": "agent",
                    "plugin_id": "mock-check",
                    "cwd": cwd,
                    "prompt": "请处理 {{拼错占位符}}"
                },
                {
                    "id": "empty_agent",
                    "kind": "agent",
                    "plugin_id": "mock-check",
                    "cwd": cwd,
                    "prompt": "   "
                }
            ]
        }))
        .unwrap(),
    )
    .unwrap();

    let created = cli
        .run(&["workflow", "create", "--file", path_arg(&bad_path)])
        .await
        .expect_success();
    let wf_id = created["workflow"]["id"].as_str().unwrap();

    // `validate` returns structured errors with exit code 0.
    let report = cli
        .run(&["workflow", "validate", wf_id])
        .await
        .expect_success();
    assert_eq!(report["valid"], false);
    let report_codes: HashSet<&str> = report["errors"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["code"].as_str().unwrap())
        .collect();
    assert!(report_codes.contains("unregistered_placeholder"));
    assert!(report_codes.contains("empty_agent_input"));

    // `run` fails fast with non-zero exit code (1) and structured `errors` array on stderr.
    let run_err = cli.run(&["workflow", "run", wf_id]).await.expect_failure(1);
    assert_eq!(run_err["status"], "failed");
    assert_eq!(run_err["http_status"], 400);
    assert_eq!(run_err["code"], "workflow_validation_failed");
    let err_codes: HashSet<&str> = run_err["errors"]
        .as_array()
        .expect("workflow run failure must expose structured errors array")
        .iter()
        .map(|e| e["code"].as_str().unwrap())
        .collect();
    assert!(err_codes.contains("unregistered_placeholder"));
    assert!(err_codes.contains("empty_agent_input"));

    // Verify `eucli-as guide` covers `key` and `workflow` and fails fast on unknown topics.
    let guide_index = cli.run(&["guide"]).await;
    assert_eq!(guide_index.code, 0);
    assert!(guide_index.stderr.is_empty());
    assert!(guide_index.stdout.contains("key"));
    assert!(guide_index.stdout.contains("workflow"));

    let guide_key = cli.run(&["guide", "key"]).await;
    assert_eq!(guide_key.code, 0);
    assert!(guide_key.stdout.contains("own_sessions"));

    let guide_wf_json = cli
        .run(&["guide", "--json", "workflow"])
        .await
        .expect_success();
    assert_eq!(guide_wf_json["topic"], "workflow");
    assert!(
        guide_wf_json["content"]
            .as_str()
            .unwrap()
            .contains("literal_placeholder_allowlist")
    );

    let guide_unknown = cli.run(&["guide", "no-such-topic"]).await.expect_failure(1);
    assert_eq!(guide_unknown["code"], "invalid_argument");

    server.close().await;
}
