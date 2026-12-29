use std::collections::HashSet;
use std::io::{Cursor, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use eucli_agent_scheduler::attachments::AttachmentStore;
use eucli_agent_scheduler::auth::AuthConfig;
use eucli_agent_scheduler::config::ServerConfig;
use eucli_agent_scheduler::manager::SessionManager;
use eucli_agent_scheduler::plugin::driver::PluginAgentDriver;
use eucli_agent_scheduler::plugin::host::PluginHost;
use eucli_agent_scheduler::plugin::lifecycle::PluginLifecycleManager;
use eucli_agent_scheduler::plugin::manifest::{
    PLUGIN_PROTOCOL_VERSION, PluginCapabilities, PluginManifest,
};
use eucli_agent_scheduler::plugin::store_index::StoreIndexClient;
use eucli_agent_scheduler::plugin::{DrainSessionsHook, HostLifecycleHooks};
use eucli_agent_scheduler::store::Store;
use eucli_agent_scheduler::{AppState, build_router};
use futures_util::StreamExt;
use reqwest::Client;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use zip::ZipWriter;
use zip::write::SimpleFileOptions;

const MASTER_TOKEN: &str = "test-master-token-workflow";
const POLL_TIMEOUT: Duration = Duration::from_secs(30);
const SSE_TIMEOUT: Duration = Duration::from_secs(25);

fn target_binary_rel() -> &'static str {
    if cfg!(windows) {
        "bin/mock_agent_plugin.exe"
    } else {
        "bin/mock_agent_plugin"
    }
}

fn build_mock_plugin_zip(id: &str, multimodal_image: bool) -> Vec<u8> {
    let caps: PluginCapabilities = serde_json::from_value(json!({
        "resume": true,
        "multimodalImage": multimodal_image,
        "steering": true,
        "elicitation": true,
        "configOptions": true,
        "commands": true,
        "plan": true,
        "usage": true
    }))
    .unwrap();
    let manifest: PluginManifest = serde_json::from_value(json!({
        "protocolVersion": PLUGIN_PROTOCOL_VERSION,
        "id": id,
        "name": format!("Mock Workflow Plugin {id}"),
        "description": "Workflow E2E plugin",
        "version": "0.1.0",
        "schedulerCompatibility": ">=0.2.0, <1.0.0",
        "hosting": { "resident": true, "start": "lazy", "restart": "on-failure", "stopTimeoutMs": 2000 },
        "binaries": [{ "os": std::env::consts::OS, "arch": std::env::consts::ARCH, "path": target_binary_rel() }],
        "capabilities": caps
    }))
    .unwrap();
    let bin_bytes = std::fs::read(PathBuf::from(env!("CARGO_BIN_EXE_mock_agent_plugin")))
        .expect("read mock_agent_plugin binary");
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

fn program_write_stdout(cwd: &Path, text: &str) -> Value {
    if cfg!(windows) {
        let escaped = text.replace('\'', "''");
        json!({
            "kind": "program",
            "command": "powershell",
            "args": [
                "-NoProfile",
                "-Command",
                format!("[Console]::OutputEncoding = [System.Text.Encoding]::UTF8; [Console]::Out.Write('{escaped}')")
            ],
            "cwd": cwd
        })
    } else {
        let escaped = text.replace('\'', "'\\''");
        json!({
            "kind": "program",
            "command": "sh",
            "args": ["-c", format!("printf '%s' '{escaped}'")],
            "cwd": cwd
        })
    }
}

fn program_emit_braced_tokens(cwd: &Path) -> Value {
    if cfg!(windows) {
        json!({
            "kind": "program",
            "command": "powershell",
            "args": [
                "-NoProfile",
                "-Command",
                "[Console]::OutputEncoding = [System.Text.Encoding]::UTF8; \
                 $l = '{' + '{'; $r = '}' + '}'; \
                 [Console]::Out.Write('ROOT_WITH_' + $l + 'apple' + $r + '_AND_' + $l + '未注册' + $r)"
            ],
            "cwd": cwd
        })
    } else {
        json!({
            "kind": "program",
            "command": "sh",
            "args": [
                "-c",
                "printf 'ROOT_WITH_%s%sapple%s%s_AND_%s%s未注册%s%s' '{' '{' '}' '}' '{' '{' '}' '}'"
            ],
            "cwd": cwd
        })
    }
}

fn program_echo_env_and_stdin(cwd: &Path, env_key: &str, env_val: &str, stdin_val: &str) -> Value {
    if cfg!(windows) {
        json!({
            "kind": "program",
            "command": "powershell",
            "args": [
                "-NoProfile",
                "-Command",
                format!(
                    "[Console]::InputEncoding = [System.Text.Encoding]::UTF8; \
                     [Console]::OutputEncoding = [System.Text.Encoding]::UTF8; \
                     $s = [Console]::In.ReadToEnd(); \
                     [Console]::Out.Write('ENV=' + $env:{env_key} + '|STDIN=' + $s)"
                )
            ],
            "cwd": cwd,
            "stdin": stdin_val,
            "env": { env_key: env_val }
        })
    } else {
        json!({
            "kind": "program",
            "command": "sh",
            "args": ["-c", format!("s=$(cat); printf 'ENV=%s|STDIN=%s' \"${env_key}\" \"$s\"")],
            "cwd": cwd,
            "stdin": stdin_val,
            "env": { env_key: env_val }
        })
    }
}

fn program_spawn_grandchild_sleeper(cwd: &Path, pid_file: &Path) -> Value {
    let pid_str = pid_file.to_string_lossy().into_owned();
    if cfg!(windows) {
        let escaped = pid_str.replace('\'', "''");
        let script = format!(
            "$p = Start-Process -FilePath powershell -ArgumentList '-NoProfile','-Command','Start-Sleep -Seconds 60' -PassThru -WindowStyle Hidden; \
             [System.IO.File]::WriteAllText('{escaped}', $p.Id.ToString()); \
             Start-Sleep -Seconds 60"
        );
        json!({
            "kind": "program",
            "command": "powershell",
            "args": ["-NoProfile", "-Command", script],
            "cwd": cwd
        })
    } else {
        let escaped = pid_str.replace('\'', "'\\''");
        let script = format!("sleep 60 & echo $! > '{escaped}'; wait");
        json!({
            "kind": "program",
            "command": "sh",
            "args": ["-c", script],
            "cwd": cwd
        })
    }
}

fn is_pid_alive(pid: u32) -> bool {
    #[cfg(windows)]
    {
        use std::ffi::c_void;
        const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
        const STILL_ACTIVE: u32 = 259;

        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn OpenProcess(
                dw_desired_access: u32,
                b_inherit_handle: i32,
                dw_process_id: u32,
            ) -> *mut c_void;
            fn GetExitCodeProcess(h_process: *mut c_void, lp_exit_code: *mut u32) -> i32;
            fn CloseHandle(h_object: *mut c_void) -> i32;
        }

        // SAFETY: Querying process status using standard Win32 kernel32 APIs and closing handle.
        unsafe {
            let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if handle.is_null() {
                return false;
            }
            let mut code: u32 = 0;
            let ok = GetExitCodeProcess(handle, &raw mut code);
            let _ = CloseHandle(handle);
            ok != 0 && code == STILL_ACTIVE
        }
    }

    #[cfg(unix)]
    {
        unsafe extern "C" {
            fn kill(pid: i32, sig: i32) -> i32;
        }
        let Ok(raw_pid) = i32::try_from(pid) else {
            return false;
        };
        // SAFETY: Signal 0 checks process existence without delivering a signal.
        unsafe { kill(raw_pid, 0) == 0 }
    }
}

struct WorkflowTestServer {
    _data_dir: TempDir,
    workspace: TempDir,
    addr: SocketAddr,
    client: Client,
    state: Arc<AppState>,
    shutdown_tx: Option<oneshot::Sender<()>>,
    server_task: Option<JoinHandle<std::io::Result<()>>>,
}

impl WorkflowTestServer {
    async fn start() -> Self {
        let data_dir = TempDir::new().unwrap();
        let workspace = TempDir::new().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let config = ServerConfig {
            host: "127.0.0.1".into(),
            port: addr.port(),
            data_dir: data_dir.path().to_path_buf(),
            instance_suffix: Some("wf-e2e".into()),
            api_key: Some(MASTER_TOKEN.into()),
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
        .unwrap();
        let host_version = env!("CARGO_PKG_VERSION").to_string();
        let plugin_host = PluginHost::new(
            config.data_dir.clone(),
            host_version.clone(),
            Duration::from_secs(config.plugin_heartbeat_interval_secs),
            Duration::from_secs(config.plugin_heartbeat_timeout_secs),
        )
        .unwrap();
        let attachments = AttachmentStore::from_data_dir_with_limit(
            &config.data_dir,
            config.max_attachment_bytes,
        );
        let store = Store::open(config.data_dir.join("scheduler.db")).unwrap();
        let driver = Arc::new(PluginAgentDriver::new(plugin_host.clone()));
        let manager = SessionManager::new(
            config.clone(),
            plugin_host.clone(),
            attachments,
            store,
            driver,
        )
        .unwrap();
        let drain_mgr = manager.clone();
        let drain_hook: DrainSessionsHook = Arc::new(move |plugin_id: String| {
            let mgr = drain_mgr.clone();
            Box::pin(async move {
                mgr.drain_sessions_for_plugin(&plugin_id)
                    .await
                    .map(|_| ())
                    .map_err(|e| e.to_string())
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
            _data_dir: data_dir,
            workspace,
            addr,
            client: Client::new(),
            state,
            shutdown_tx: Some(shutdown_tx),
            server_task: Some(server_task),
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.addr)
    }

    async fn import_plugin(&self, id: &str, multimodal_image: bool) {
        let zip = build_mock_plugin_zip(id, multimodal_image);
        let resp = self
            .client
            .post(self.url("/v1/plugins/import"))
            .bearer_auth(MASTER_TOKEN)
            .header("Content-Type", "application/zip")
            .body(zip)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 200);
    }

    async fn json_req(
        &self,
        method: reqwest::Method,
        path: &str,
        token: &str,
        body: Option<Value>,
    ) -> (u16, Value) {
        let mut req = self
            .client
            .request(method, self.url(path))
            .bearer_auth(token);
        if let Some(payload) = body {
            req = req.json(&payload);
        }
        let resp = req.send().await.unwrap();
        let status = resp.status().as_u16();
        let text = resp.text().await.unwrap();
        let parsed: Value = serde_json::from_str(&text)
            .unwrap_or_else(|e| panic!("invalid JSON ({e}) for {path} [{status}]: {text}"));
        (status, parsed)
    }

    async fn create_key(&self, payload: Value) -> (String, String) {
        let (status, body) = self
            .json_req(
                reqwest::Method::POST,
                "/v1/keys",
                MASTER_TOKEN,
                Some(payload),
            )
            .await;
        assert_eq!(status, 201, "create key failed: {body}");
        (
            body["record"]["id"].as_str().unwrap().to_string(),
            body["key"].as_str().unwrap().to_string(),
        )
    }

    async fn wait_run<F>(&self, token: &str, run_id: &str, label: &str, mut pred: F) -> Value
    where
        F: FnMut(&Value) -> bool,
    {
        let deadline = tokio::time::Instant::now() + POLL_TIMEOUT;
        let path = format!("/v1/workflow-runs/{run_id}");
        loop {
            let (status, detail) = self
                .json_req(reqwest::Method::GET, &path, token, None)
                .await;
            assert_eq!(
                status, 200,
                "GET {path} failed while waiting for {label}: {detail}"
            );
            if pred(&detail) {
                return detail;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for workflow run {run_id} ({label}); last detail: {detail}"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    async fn collect_sse_until_terminal(
        &self,
        token: &str,
        path: &str,
        last_event_id: Option<&str>,
    ) -> Vec<(u64, String, Value)> {
        let mut req = self.client.get(self.url(path)).bearer_auth(token);
        if let Some(id) = last_event_id {
            req = req.header("Last-Event-ID", id);
        }
        let resp = req.send().await.unwrap();
        assert_eq!(resp.status().as_u16(), 200);
        let mut stream = resp.bytes_stream();
        let mut buf = String::new();
        let mut frames = Vec::new();
        let _ = tokio::time::timeout(SSE_TIMEOUT, async {
            while let Some(Ok(chunk)) = stream.next().await {
                buf.push_str(&String::from_utf8_lossy(&chunk).replace("\r\n", "\n"));
                while let Some(pos) = buf.find("\n\n") {
                    let raw = buf[..pos].to_string();
                    buf.drain(..pos + 2);
                    if let Some((seq, ev_type, data)) = parse_sse_block(&raw) {
                        let is_done = matches!(
                            ev_type.as_str(),
                            "workflow.run.completed"
                                | "workflow.run.failed"
                                | "workflow.run.cancelled"
                        );
                        frames.push((seq, ev_type, data));
                        if is_done {
                            return;
                        }
                    }
                }
            }
        })
        .await;
        frames
    }

    async fn close(mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        if let Some(task) = self.server_task.take() {
            let _ = task.await;
        }
        self.state.workflows.shutdown().await;
        self.state.manager.shutdown().await;
        self.state.plugin_host.shutdown_all().await;
    }
}

fn parse_sse_block(raw: &str) -> Option<(u64, String, Value)> {
    let mut id: Option<u64> = None;
    let mut ev: Option<String> = None;
    let mut data_lines = Vec::new();
    for line in raw.lines() {
        if line.is_empty() || line.starts_with(':') {
            continue;
        }
        if let Some(val) = line.strip_prefix("id:") {
            id = val.trim().parse::<u64>().ok();
        } else if let Some(val) = line.strip_prefix("event:") {
            ev = Some(val.trim().to_string());
        } else if let Some(val) = line.strip_prefix("data:") {
            data_lines.push(val.trim_start().to_string());
        }
    }
    if data_lines.is_empty() {
        return None;
    }
    let data: Value = serde_json::from_str(&data_lines.join("\n")).ok()?;
    let seq = id.or_else(|| data["seq"].as_u64())?;
    let event_name = ev.or_else(|| data["type"].as_str().map(String::from))?;
    Some((seq, event_name, data))
}

fn find_node<'a>(detail: &'a Value, node_id: &str) -> &'a Value {
    detail["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["node_id"] == node_id)
        .unwrap_or_else(|| panic!("node '{node_id}' not found in {detail}"))
}

#[tokio::test]
async fn workflow_crud_patch_and_preflight_validation_fast_fail_zero_side_effects() {
    let srv = WorkflowTestServer::start().await;
    srv.import_plugin("wf-full", true).await;
    srv.import_plugin("wf-no-img", false).await;

    // 1. Create -> List -> Get -> PUT -> PATCH -> Validate
    let (status, created) = srv
        .json_req(
            reqwest::Method::POST,
            "/v1/workflows",
            MASTER_TOKEN,
            Some(json!({
                "name": "Draft Pipeline",
                "description": "Initial draft",
                "literal_placeholder_allowlist": ["keep_wf"],
                "nodes": []
            })),
        )
        .await;
    assert_eq!(status, 201, "create failed: {created}");
    let wf_id = created["workflow"]["id"].as_str().unwrap().to_string();

    // Empty workflow fails /validate and /runs with 400 and zero runs created.
    let (status, val_empty) = srv
        .json_req(
            reqwest::Method::POST,
            &format!("/v1/workflows/{wf_id}/validate"),
            MASTER_TOKEN,
            None,
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(val_empty["valid"], false);
    assert_eq!(val_empty["errors"][0]["code"], "empty_workflow");

    let (status, run_empty) = srv
        .json_req(
            reqwest::Method::POST,
            &format!("/v1/workflows/{wf_id}/runs"),
            MASTER_TOKEN,
            None,
        )
        .await;
    assert_eq!(status, 400);
    assert_eq!(run_empty["error"]["code"], "workflow_validation_failed");
    assert_eq!(
        srv.json_req(
            reqwest::Method::GET,
            &format!("/v1/workflows/{wf_id}/runs"),
            MASTER_TOKEN,
            None
        )
        .await
        .1["runs"]
            .as_array()
            .unwrap()
            .len(),
        0
    );

    // 2. PUT an intentionally broken graph hitting ALL validation rules at once -> collects ALL errors!
    let missing_dir = srv.workspace.path().join("does-not-exist-dir");
    let png_b64 = BASE64.encode(b"\x89PNG\r\n\x1a\nfake");
    let (status, _) = srv
        .json_req(
            reqwest::Method::PUT,
            &format!("/v1/workflows/{wf_id}"),
            MASTER_TOKEN,
            Some(json!({
                "name": "Broken Graph",
                "nodes": [
                    {
                        "id": "cyc_a",
                        "kind": "agent",
                        "depends_on": ["cyc_b"],
                        "register_output_as": "bad name",
                        "plugin_id": "wf-full",
                        "cwd": srv.workspace.path(),
                        "prompt": "   "
                    },
                    {
                        "id": "cyc_b",
                        "kind": "agent",
                        "depends_on": ["cyc_a"],
                        "register_output_as": "shared",
                        "plugin_id": "wf-no-img",
                        "cwd": &missing_dir,
                        "prompt": "Uses {{unregistered}}",
                        "blocks": [{ "type": "image", "mime_type": "image/png", "data_base64": png_b64 }]
                    },
                    {
                        "id": "sibling",
                        "kind": "agent",
                        "depends_on": [],
                        "register_output_as": "shared",
                        "plugin_id": "missing-plugin",
                        "cwd": srv.workspace.path(),
                        "prompt": "Sibling ref {{shared}}"
                    },
                    {
                        "id": "bad_prog",
                        "kind": "program",
                        "depends_on": [],
                        "command": "   ",
                        "args": [],
                        "cwd": srv.workspace.path()
                    }
                ]
            })),
        )
        .await;
    assert_eq!(status, 200);

    let (status, bad_run) = srv
        .json_req(
            reqwest::Method::POST,
            &format!("/v1/workflows/{wf_id}/runs"),
            MASTER_TOKEN,
            None,
        )
        .await;
    assert_eq!(status, 400);
    let codes: HashSet<&str> = bad_run["error"]["errors"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["code"].as_str())
        .collect();
    for expected in [
        "cycle_detected",
        "invalid_placeholder_name",
        "empty_agent_input",
        "unregistered_placeholder",
        "invalid_cwd",
        "unsupported_capability",
        "duplicate_placeholder",
        "unknown_plugin",
        "empty_command",
    ] {
        assert!(
            codes.contains(expected),
            "missing expected validation code '{expected}' in {codes:?}"
        );
    }

    // Zero side effects: 0 runs, 0 sessions!
    let (_, runs_after) = srv
        .json_req(
            reqwest::Method::GET,
            &format!("/v1/workflows/{wf_id}/runs"),
            MASTER_TOKEN,
            None,
        )
        .await;
    assert!(runs_after["runs"].as_array().unwrap().is_empty());
    let (_, sessions_after) = srv
        .json_req(reqwest::Method::GET, "/v1/sessions", MASTER_TOKEN, None)
        .await;
    assert!(sessions_after["sessions"].as_array().unwrap().is_empty());

    // 3. PATCH incrementally to fix the graph into a valid single-node workflow.
    let (status, patched) = srv
        .json_req(
            reqwest::Method::PATCH,
            &format!("/v1/workflows/{wf_id}"),
            MASTER_TOKEN,
            Some(json!({
                "name": "Patched Valid Workflow",
                "add_literal_placeholders": ["allow_lit"],
                "remove_node_ids": ["cyc_a", "cyc_b", "sibling", "bad_prog"],
                "add_nodes": [{
                    "id": "only",
                    "name": "Only Node",
                    "kind": "agent",
                    "plugin_id": "wf-full",
                    "cwd": srv.workspace.path(),
                    "prompt": "Keep literal {{allow_lit}}"
                }]
            })),
        )
        .await;
    assert_eq!(status, 200, "patch failed: {patched}");
    assert_eq!(patched["workflow"]["name"], "Patched Valid Workflow");
    assert_eq!(patched["workflow"]["nodes"].as_array().unwrap().len(), 1);

    let (status, valid_rep) = srv
        .json_req(
            reqwest::Method::POST,
            &format!("/v1/workflows/{wf_id}/validate"),
            MASTER_TOKEN,
            None,
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(valid_rep["valid"], true);

    // 4. Restricted client key (allowed_plugins = ["wf-no-img"]) trying to run a workflow using "wf-full" -> 403!
    let (_, restricted_key) = srv
        .create_key(json!({
            "name": "restricted-wf-client",
            "scopes": ["own_sessions"],
            "allowed_plugins": ["wf-no-img"]
        }))
        .await;
    let (_, client_wf) = srv
        .json_req(
            reqwest::Method::POST,
            "/v1/workflows",
            &restricted_key,
            Some(json!({
                "name": "Forbidden Plugin Workflow",
                "nodes": [{
                    "id": "a1",
                    "kind": "agent",
                    "plugin_id": "wf-full",
                    "cwd": srv.workspace.path(),
                    "prompt": "hello"
                }]
            })),
        )
        .await;
    let client_wf_id = client_wf["workflow"]["id"].as_str().unwrap();
    let (status, forbidden) = srv
        .json_req(
            reqwest::Method::POST,
            &format!("/v1/workflows/{client_wf_id}/runs"),
            &restricted_key,
            None,
        )
        .await;
    assert_eq!(
        status, 403,
        "expected 403 for disallowed plugin: {forbidden}"
    );
    assert_eq!(forbidden["error"]["code"], "forbidden");

    // 5. Delete workflow cleanly.
    let (status, del) = srv
        .json_req(
            reqwest::Method::DELETE,
            &format!("/v1/workflows/{wf_id}"),
            MASTER_TOKEN,
            None,
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(del["deleted"], true);

    srv.close().await;
}

#[tokio::test]
async fn workflow_runtime_empty_placeholder_substitution_fails_fast_without_spawning_agent() {
    let srv = WorkflowTestServer::start().await;
    srv.import_plugin("wf-agent", true).await;

    let mut prog_node = program_write_stdout(srv.workspace.path(), "   \t  ");
    prog_node["id"] = json!("produce_blank");
    prog_node["register_output_as"] = json!("空输出");

    let (status, created) = srv
        .json_req(
            reqwest::Method::POST,
            "/v1/workflows",
            MASTER_TOKEN,
            Some(json!({
                "name": "Empty Runtime Substitution Guard",
                "nodes": [
                    prog_node,
                    {
                        "id": "consume_blank",
                        "kind": "agent",
                        "depends_on": ["produce_blank"],
                        "plugin_id": "wf-agent",
                        "cwd": srv.workspace.path(),
                        "prompt": "{{空输出}}"
                    }
                ]
            })),
        )
        .await;
    assert_eq!(status, 201);
    let wf_id = created["workflow"]["id"].as_str().unwrap();

    let (status, started) = srv
        .json_req(
            reqwest::Method::POST,
            &format!("/v1/workflows/{wf_id}/runs"),
            MASTER_TOKEN,
            None,
        )
        .await;
    assert_eq!(status, 201, "expected preflight pass: {started}");
    let run_id = started["run"]["id"].as_str().unwrap();

    let done = srv
        .wait_run(MASTER_TOKEN, run_id, "failed run", |d| {
            d["run"]["status"] == "failed"
        })
        .await;
    assert_eq!(find_node(&done, "produce_blank")["status"], "completed");
    let consumer = find_node(&done, "consume_blank");
    assert_eq!(consumer["status"], "failed");
    assert!(
        consumer["session_id"].is_null(),
        "empty rendered input must fail fast BEFORE creating an Agent session: {consumer}"
    );
    assert!(
        consumer["error"]
            .as_str()
            .unwrap_or("")
            .contains("empty after placeholder substitution")
    );

    // Zero Agent sessions should have been created!
    let (_, sessions) = srv
        .json_req(reqwest::Method::GET, "/v1/sessions", MASTER_TOKEN, None)
        .await;
    assert!(sessions["sessions"].as_array().unwrap().is_empty());

    srv.close().await;
}

#[tokio::test]
async fn workflow_tree_fanout_mixed_agent_program_chinese_placeholders_allowlist_and_sse() {
    let srv = WorkflowTestServer::start().await;
    srv.import_plugin("wf-mixed", true).await;

    let mut root_prog = program_emit_braced_tokens(srv.workspace.path());
    root_prog["id"] = json!("root");
    root_prog["name"] = json!("Root Producer");
    root_prog["register_output_as"] = json!("根输出");

    let mut branch_prog = program_echo_env_and_stdin(
        srv.workspace.path(),
        "WF_ROOT_DATA",
        "{{根输出}}",
        "S:{{根输出}}|L:{{wf_lit}}",
    );
    branch_prog["id"] = json!("branch_prog");
    branch_prog["depends_on"] = json!(["root"]);
    branch_prog["register_output_as"] = json!("程序输出");

    let mut branch_unregistered_prog = program_write_stdout(srv.workspace.path(), "ignored-output");
    branch_unregistered_prog["id"] = json!("branch_opt_out");
    branch_unregistered_prog["depends_on"] = json!(["root"]);

    let (status, created) = srv
        .json_req(
            reqwest::Method::POST,
            "/v1/workflows",
            MASTER_TOKEN,
            Some(json!({
                "name": "Tree Fanout + Merge",
                "literal_placeholder_allowlist": ["wf_lit"],
                "nodes": [
                    root_prog,
                    {
                        "id": "branch_agent_review",
                        "kind": "agent",
                        "depends_on": ["root"],
                        "register_output_as": "审查报告",
                        "literal_placeholder_allowlist": ["node_lit"],
                        "plugin_id": "wf-mixed",
                        "cwd": srv.workspace.path(),
                        "prompt": "REVIEW={{根输出}}|WF={{wf_lit}}|NODE={{node_lit}}"
                    },
                    {
                        "id": "branch_agent_apple",
                        "kind": "agent",
                        "depends_on": ["root"],
                        "register_output_as": "apple",
                        "plugin_id": "wf-mixed",
                        "cwd": srv.workspace.path(),
                        "prompt": "APPLE_BRANCH={{根输出}}"
                    },
                    branch_prog,
                    branch_unregistered_prog,
                    {
                        "id": "merge",
                        "kind": "agent",
                        "depends_on": [
                            "branch_agent_review",
                            "branch_agent_apple",
                            "branch_prog",
                            "branch_opt_out"
                        ],
                        "register_output_as": "最终汇总",
                        "plugin_id": "wf-mixed",
                        "cwd": srv.workspace.path(),
                        "prompt": "MERGE[R={{审查报告}}][A={{apple}}][P={{程序输出}}][T={{根输出}}]"
                    }
                ]
            })),
        )
        .await;
    assert_eq!(status, 201, "create workflow failed: {created}");
    let wf_id = created["workflow"]["id"].as_str().unwrap();

    let (status, started) = srv
        .json_req(
            reqwest::Method::POST,
            &format!("/v1/workflows/{wf_id}/runs"),
            MASTER_TOKEN,
            None,
        )
        .await;
    assert_eq!(status, 201, "start run failed: {started}");
    let run_id = started["run"]["id"].as_str().unwrap().to_string();

    // Stream live SSE events until terminal.
    let sse_frames = srv
        .collect_sse_until_terminal(
            MASTER_TOKEN,
            &format!("/v1/workflow-runs/{run_id}/stream?after_seq=0"),
            None,
        )
        .await;
    let sse_types: HashSet<&str> = sse_frames.iter().map(|(_, t, _)| t.as_str()).collect();
    for expected in [
        "workflow.run.started",
        "workflow.node.started",
        "workflow.node.output",
        "workflow.node.completed",
        "workflow.run.completed",
    ] {
        assert!(
            sse_types.contains(expected),
            "SSE missing '{expected}'; received {sse_types:?}"
        );
    }

    // Verify strictly increasing seq + Last-Event-ID resume replay!
    let mut prev = 0;
    for (seq, _, _) in &sse_frames {
        assert!(*seq > prev, "SSE seq must strictly increase");
        prev = *seq;
    }
    let mid_seq = sse_frames[sse_frames.len() / 2].0;
    let replayed = srv
        .collect_sse_until_terminal(
            MASTER_TOKEN,
            &format!("/v1/workflow-runs/{run_id}/stream"),
            Some(&mid_seq.to_string()),
        )
        .await;
    let expected_tail: Vec<u64> = sse_frames
        .iter()
        .filter(|(seq, _, _)| *seq > mid_seq)
        .map(|(seq, _, _)| *seq)
        .collect();
    let actual_tail: Vec<u64> = replayed.iter().map(|(seq, _, _)| *seq).collect();
    assert_eq!(actual_tail, expected_tail);

    let done = srv
        .wait_run(MASTER_TOKEN, &run_id, "completed", |d| {
            d["run"]["status"] == "completed"
        })
        .await;

    // Opt-in registration: `branch_opt_out` MUST NOT appear in placeholders.
    let placeholders = done["run"]["placeholders"].as_object().unwrap();
    assert!(!placeholders.contains_key("branch_opt_out"));
    assert_eq!(placeholders["根输出"], "ROOT_WITH_{{apple}}_AND_{{未注册}}");

    // Non-recursive + allowlist verbatim verification in branch_agent_review & branch_prog!
    let review_out = placeholders["审查报告"].as_str().unwrap();
    assert_eq!(
        review_out,
        "echo: REVIEW=ROOT_WITH_{{apple}}_AND_{{未注册}}|WF={{wf_lit}}|NODE={{node_lit}}"
    );
    let prog_out = placeholders["程序输出"].as_str().unwrap();
    assert_eq!(
        prog_out,
        "ENV=ROOT_WITH_{{apple}}_AND_{{未注册}}|STDIN=S:ROOT_WITH_{{apple}}_AND_{{未注册}}|L:{{wf_lit}}"
    );

    // Merge node received outputs from both Agent & Program branches + transitive root!
    let final_out = placeholders["最终汇总"].as_str().unwrap();
    assert!(final_out.contains("REVIEW=ROOT_WITH_{{apple}}_AND_{{未注册}}"));
    assert!(final_out.contains("APPLE_BRANCH=ROOT_WITH_{{apple}}_AND_{{未注册}}"));
    assert!(final_out.contains("ENV=ROOT_WITH_{{apple}}_AND_{{未注册}}"));
    assert!(final_out.contains("[T=ROOT_WITH_{{apple}}_AND_{{未注册}}]"));

    srv.close().await;
}

#[tokio::test]
async fn workflow_key_isolation_wait_states_and_master_global_approval() {
    let srv = WorkflowTestServer::start().await;
    srv.import_plugin("wf-interact", true).await;

    let (key_a_id, key_a) = srv
        .create_key(json!({ "name": "wf-owner-a", "scopes": ["own_sessions"] }))
        .await;
    let (_, key_b) = srv
        .create_key(json!({ "name": "wf-other-b", "scopes": ["own_sessions"] }))
        .await;

    // Client A creates & runs an interactive workflow requiring manual permission + elicitation.
    let (status, created) = srv
        .json_req(
            reqwest::Method::POST,
            "/v1/workflows",
            &key_a,
            Some(json!({
                "name": "Interactive Approval Workflow",
                "nodes": [{
                    "id": "deploy",
                    "kind": "agent",
                    "register_output_as": "deploy_result",
                    "plugin_id": "wf-interact",
                    "cwd": srv.workspace.path(),
                    "permission_policy": "manual",
                    "prompt": "ASK_PERMISSION ASK_FORM"
                }]
            })),
        )
        .await;
    assert_eq!(status, 201);
    assert_eq!(created["workflow"]["owner_key_id"], key_a_id);
    let wf_id = created["workflow"]["id"].as_str().unwrap();

    // Client B cannot read, edit, or run Client A's workflow.
    assert_eq!(
        srv.json_req(
            reqwest::Method::GET,
            &format!("/v1/workflows/{wf_id}"),
            &key_b,
            None
        )
        .await
        .0,
        403
    );
    assert_eq!(
        srv.json_req(
            reqwest::Method::POST,
            &format!("/v1/workflows/{wf_id}/runs"),
            &key_b,
            None
        )
        .await
        .0,
        403
    );

    let (status, started) = srv
        .json_req(
            reqwest::Method::POST,
            &format!("/v1/workflows/{wf_id}/runs"),
            &key_a,
            None,
        )
        .await;
    assert_eq!(status, 201);
    let run_id = started["run"]["id"].as_str().unwrap();

    // Client B cannot inspect or cancel Client A's run.
    assert_eq!(
        srv.json_req(
            reqwest::Method::GET,
            &format!("/v1/workflow-runs/{run_id}"),
            &key_b,
            None
        )
        .await
        .0,
        403
    );

    // Wait for node to hit `waiting_permission`; Master Key inspects & globally approves!
    let wait_perm = srv
        .wait_run(MASTER_TOKEN, run_id, "waiting_permission", |d| {
            find_node(d, "deploy")["status"] == "waiting_permission"
        })
        .await;
    let sid = find_node(&wait_perm, "deploy")["session_id"]
        .as_str()
        .unwrap()
        .to_string();

    // Client B cannot touch the workflow-spawned Agent session either!
    assert_eq!(
        srv.json_req(
            reqwest::Method::GET,
            &format!("/v1/sessions/{sid}"),
            &key_b,
            None
        )
        .await
        .0,
        403
    );

    let (_, sess_detail) = srv
        .json_req(
            reqwest::Method::GET,
            &format!("/v1/sessions/{sid}"),
            MASTER_TOKEN,
            None,
        )
        .await;
    let perm_id = sess_detail["snapshot"]["pending_permissions"][0]["request_id"]
        .as_str()
        .unwrap()
        .to_string();

    let (status, _) = srv
        .json_req(
            reqwest::Method::POST,
            &format!("/v1/sessions/{sid}/permissions/{perm_id}"),
            MASTER_TOKEN,
            Some(json!({ "allow": true, "option_id": "allow_once" })),
        )
        .await;
    assert_eq!(status, 200);

    // Next wait for `waiting_input` and let Master Key submit the elicitation form!
    srv.wait_run(MASTER_TOKEN, run_id, "waiting_input", |d| {
        find_node(d, "deploy")["status"] == "waiting_input"
    })
    .await;

    let (_, sess_form) = srv
        .json_req(
            reqwest::Method::GET,
            &format!("/v1/sessions/{sid}"),
            MASTER_TOKEN,
            None,
        )
        .await;
    let elic_id = sess_form["snapshot"]["pending_elicitation"]["request_id"]
        .as_str()
        .unwrap()
        .to_string();
    let (status, _) = srv
        .json_req(
            reqwest::Method::POST,
            &format!("/v1/sessions/{sid}/elicitations/{elic_id}"),
            MASTER_TOKEN,
            Some(json!({
                "status": "submitted",
                "answers": { "project_name": "wf-approved", "env": "prod" }
            })),
        )
        .await;
    assert_eq!(status, 200);

    let done = srv
        .wait_run(&key_a, run_id, "completed", |d| {
            d["run"]["status"] == "completed"
        })
        .await;
    let out = done["run"]["placeholders"]["deploy_result"]
        .as_str()
        .unwrap();
    assert!(out.contains("permission=allowed"), "out: {out}");
    assert!(out.contains("wf-approved"), "out: {out}");

    srv.close().await;
}

#[tokio::test]
async fn workflow_cancel_terminates_agent_sessions_and_program_grandchild_process_tree() {
    let srv = WorkflowTestServer::start().await;
    srv.import_plugin("wf-cancel", true).await;

    let pid_file = srv.workspace.path().join("grandchild.pid");
    let mut tree_prog = program_spawn_grandchild_sleeper(srv.workspace.path(), &pid_file);
    tree_prog["id"] = json!("sleeper_tree");

    let (status, created) = srv
        .json_req(
            reqwest::Method::POST,
            "/v1/workflows",
            MASTER_TOKEN,
            Some(json!({
                "name": "Cancellable Process Tree + Agent Workflow",
                "nodes": [
                    tree_prog,
                    {
                        "id": "waiting_agent",
                        "kind": "agent",
                        "plugin_id": "wf-cancel",
                        "cwd": srv.workspace.path(),
                        "permission_policy": "manual",
                        "prompt": "ASK_PERMISSION"
                    },
                    {
                        "id": "never_runs",
                        "kind": "agent",
                        "depends_on": ["sleeper_tree", "waiting_agent"],
                        "plugin_id": "wf-cancel",
                        "cwd": srv.workspace.path(),
                        "prompt": "should never execute"
                    }
                ]
            })),
        )
        .await;
    assert_eq!(status, 201);
    let wf_id = created["workflow"]["id"].as_str().unwrap();

    let (status, started) = srv
        .json_req(
            reqwest::Method::POST,
            &format!("/v1/workflows/{wf_id}/runs"),
            MASTER_TOKEN,
            None,
        )
        .await;
    assert_eq!(status, 201);
    let run_id = started["run"]["id"].as_str().unwrap();

    // Wait until BOTH the Agent node has an active session AND the grandchild PID file is written!
    let wait_running = srv
        .wait_run(
            MASTER_TOKEN,
            run_id,
            "agent waiting + grandchild spawned",
            |d| {
                find_node(d, "waiting_agent")["status"] == "waiting_permission"
                    && pid_file.is_file()
                    && std::fs::read_to_string(&pid_file)
                        .ok()
                        .and_then(|s| s.trim().parse::<u32>().ok())
                        .is_some()
            },
        )
        .await;
    let agent_sid = find_node(&wait_running, "waiting_agent")["session_id"]
        .as_str()
        .unwrap()
        .to_string();
    let grandchild_pid: u32 = std::fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(
        is_pid_alive(grandchild_pid),
        "grandchild pid {grandchild_pid} must be alive before cancel"
    );

    // Cancel the workflow run!
    let (status, cancelled) = srv
        .json_req(
            reqwest::Method::POST,
            &format!("/v1/workflow-runs/{run_id}/cancel"),
            MASTER_TOKEN,
            None,
        )
        .await;
    assert_eq!(status, 200, "cancel failed: {cancelled}");
    assert_eq!(cancelled["cancelled"], true);
    assert_eq!(cancelled["run"]["status"], "cancelled");

    // Verify all nodes are cancelled and Agent session is stopped!
    let (_, final_run) = srv
        .json_req(
            reqwest::Method::GET,
            &format!("/v1/workflow-runs/{run_id}"),
            MASTER_TOKEN,
            None,
        )
        .await;
    for nid in ["sleeper_tree", "waiting_agent", "never_runs"] {
        assert_eq!(find_node(&final_run, nid)["status"], "cancelled");
    }

    let (_, sess_after) = srv
        .json_req(
            reqwest::Method::GET,
            &format!("/v1/sessions/{agent_sid}"),
            MASTER_TOKEN,
            None,
        )
        .await;
    assert_eq!(sess_after["record"]["state"], "stopped");

    // Verify grandchild OS process is completely dead (reclaimed via Job Object / process group)!
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while is_pid_alive(grandchild_pid) && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        !is_pid_alive(grandchild_pid),
        "grandchild process {grandchild_pid} survived workflow cancel!"
    );

    srv.close().await;
}
