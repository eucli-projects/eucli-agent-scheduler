use std::io::{Cursor, Write};
use std::net::SocketAddr;
use std::path::PathBuf;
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
    BinarySpec, HostingSpec, PLUGIN_PROTOCOL_VERSION, PluginCapabilities, PluginManifest,
    RestartPolicy, StartPolicy,
};
use eucli_agent_scheduler::plugin::store_index::StoreIndexClient;
use eucli_agent_scheduler::plugin::{DrainSessionsHook, HostLifecycleHooks};
use eucli_agent_scheduler::store::Store;
use eucli_agent_scheduler::{AppState, build_router};
use serde_json::{Value, json};
use tempfile::tempdir;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use zip::ZipWriter;
use zip::write::SimpleFileOptions;

const E2E_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug)]
struct HttpResponse {
    status: u16,
    content_type: String,
    body: Vec<u8>,
}

#[derive(Debug)]
struct SseFrame {
    id: Option<String>,
    event: Option<String>,
    data: Value,
}

fn current_target_binary_rel() -> String {
    if cfg!(windows) {
        "bin/mock_agent_plugin.exe".to_string()
    } else {
        "bin/mock_agent_plugin".to_string()
    }
}

fn build_mock_plugin_zip(id: &str, version: &str) -> Vec<u8> {
    let manifest = PluginManifest {
        protocol_version: PLUGIN_PROTOCOL_VERSION,
        id: id.to_string(),
        name: format!("E2E Mock Plugin {id}"),
        description: "Full-capability mock plugin for live E2E tests".to_string(),
        version: version.to_string(),
        scheduler_compatibility: ">=0.2.0, <1.0.0".to_string(),
        hosting: HostingSpec {
            resident: true,
            start: StartPolicy::Lazy,
            restart: RestartPolicy::OnFailure,
            stop_timeout_ms: 2_000,
        },
        binaries: vec![BinarySpec {
            os: std::env::consts::OS.to_string(),
            arch: std::env::consts::ARCH.to_string(),
            path: current_target_binary_rel(),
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
        zip.start_file(current_target_binary_rel(), exec_opts)
            .unwrap();
        zip.write_all(&bin_bytes).unwrap();
        zip.finish().unwrap();
    }
    cursor.into_inner()
}

async fn read_http_head(reader: &mut BufReader<TcpStream>) -> (u16, String, Option<usize>, bool) {
    let mut status_line = String::new();
    let n = tokio::time::timeout(E2E_TIMEOUT, reader.read_line(&mut status_line))
        .await
        .expect("timed out reading HTTP status line")
        .expect("failed reading HTTP status line");
    assert!(n > 0, "unexpected EOF while reading HTTP status line");

    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .unwrap_or_else(|| panic!("malformed HTTP status line: {status_line:?}"))
        .parse()
        .unwrap_or_else(|e| panic!("invalid HTTP status code in {status_line:?}: {e}"));

    let mut content_type = String::new();
    let mut content_length = None;
    let mut is_chunked = false;

    loop {
        let mut line = String::new();
        let n = tokio::time::timeout(E2E_TIMEOUT, reader.read_line(&mut line))
            .await
            .expect("timed out reading HTTP headers")
            .expect("failed reading HTTP header");
        if n == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            let name_lower = name.trim().to_ascii_lowercase();
            let value_trimmed = value.trim();
            match name_lower.as_str() {
                "content-type" => content_type = value_trimmed.to_string(),
                "content-length" => content_length = value_trimmed.parse::<usize>().ok(),
                "transfer-encoding" if value_trimmed.to_ascii_lowercase().contains("chunked") => {
                    is_chunked = true;
                }
                _ => {}
            }
        }
    }

    (status, content_type, content_length, is_chunked)
}

async fn read_chunked_body(reader: &mut BufReader<TcpStream>) -> Vec<u8> {
    let mut body = Vec::new();
    loop {
        let mut size_line = String::new();
        let n = tokio::time::timeout(E2E_TIMEOUT, reader.read_line(&mut size_line))
            .await
            .expect("timed out reading chunk size")
            .expect("failed reading chunk size");
        if n == 0 {
            break;
        }
        let hex_len = size_line.trim().split(';').next().unwrap_or("");
        let len = usize::from_str_radix(hex_len, 16)
            .unwrap_or_else(|e| panic!("invalid chunk size {size_line:?}: {e}"));
        if len == 0 {
            let mut trailer = String::new();
            let _ = reader.read_line(&mut trailer).await;
            break;
        }
        let mut chunk = vec![0u8; len];
        reader.read_exact(&mut chunk).await.expect("read chunk");
        body.extend_from_slice(&chunk);
        let mut crlf = [0u8; 2];
        reader
            .read_exact(&mut crlf)
            .await
            .expect("read chunk trailing CRLF");
    }
    body
}

async fn http_raw_request(
    addr: SocketAddr,
    method: &str,
    path: &str,
    token: Option<&str>,
    content_type: Option<&str>,
    body_bytes: Option<&[u8]>,
) -> HttpResponse {
    let mut stream = TcpStream::connect(addr)
        .await
        .expect("connect to test HTTP server");

    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n");
    if let Some(tok) = token {
        req.push_str(&format!("Authorization: Bearer {tok}\r\n"));
    }
    if let Some(ct) = content_type {
        req.push_str(&format!("Content-Type: {ct}\r\n"));
    }
    if let Some(bytes) = body_bytes {
        req.push_str(&format!("Content-Length: {}\r\n", bytes.len()));
    }
    req.push_str("\r\n");

    stream
        .write_all(req.as_bytes())
        .await
        .expect("write HTTP headers");
    if let Some(bytes) = body_bytes {
        stream.write_all(bytes).await.expect("write HTTP body");
    }
    stream.flush().await.expect("flush HTTP request");

    let mut reader = BufReader::new(stream);
    let (status, resp_ct, content_length, is_chunked) = read_http_head(&mut reader).await;

    let body = if is_chunked {
        read_chunked_body(&mut reader).await
    } else if let Some(len) = content_length {
        let mut buf = vec![0u8; len];
        tokio::time::timeout(E2E_TIMEOUT, reader.read_exact(&mut buf))
            .await
            .expect("timed out reading HTTP body")
            .expect("failed reading HTTP body");
        buf
    } else {
        let mut buf = Vec::new();
        tokio::time::timeout(E2E_TIMEOUT, reader.read_to_end(&mut buf))
            .await
            .expect("timed out reading HTTP EOF")
            .expect("failed reading HTTP EOF");
        buf
    };

    HttpResponse {
        status,
        content_type: resp_ct,
        body,
    }
}

async fn http_json(
    addr: SocketAddr,
    method: &str,
    path: &str,
    token: Option<&str>,
    json_body: Option<&Value>,
) -> (u16, Value) {
    let encoded = json_body.map(|v| serde_json::to_vec(v).expect("serialize JSON"));
    let resp = http_raw_request(
        addr,
        method,
        path,
        token,
        encoded.as_ref().map(|_| "application/json"),
        encoded.as_deref(),
    )
    .await;
    let body_json: Value = serde_json::from_slice(&resp.body).unwrap_or_else(|e| {
        panic!(
            "invalid JSON response from {method} {path} (status={}, ct={}): {e}\n{}",
            resp.status,
            resp.content_type,
            String::from_utf8_lossy(&resp.body)
        )
    });
    (resp.status, body_json)
}

struct SseClient {
    reader: BufReader<TcpStream>,
    is_chunked: bool,
    buf: Vec<u8>,
}

impl SseClient {
    async fn connect(addr: SocketAddr, path: &str, extra_headers: &[(&str, &str)]) -> Self {
        let mut stream = TcpStream::connect(addr)
            .await
            .expect("connect to SSE endpoint");
        let mut req = format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n");
        for (name, value) in extra_headers {
            req.push_str(&format!("{name}: {value}\r\n"));
        }
        req.push_str("\r\n");
        stream.write_all(req.as_bytes()).await.unwrap();
        stream.flush().await.unwrap();

        let mut reader = BufReader::new(stream);
        let (status, content_type, _, is_chunked) = read_http_head(&mut reader).await;
        assert_eq!(status, 200, "unexpected SSE status for {path}");
        assert!(
            content_type.starts_with("text/event-stream"),
            "unexpected SSE content-type: {content_type}"
        );

        Self {
            reader,
            is_chunked,
            buf: Vec::new(),
        }
    }

    async fn read_until<F>(mut self, mut stop_when: F, timeout: Duration) -> Vec<SseFrame>
    where
        F: FnMut(&SseFrame, &[SseFrame]) -> bool,
    {
        let mut frames = Vec::new();
        let deadline = tokio::time::Instant::now() + timeout;

        loop {
            while let Some(frame) = take_next_sse_frame(&mut self.buf) {
                let done = stop_when(&frame, &frames);
                frames.push(frame);
                if done {
                    return frames;
                }
            }

            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            assert!(
                !remaining.is_zero(),
                "timed out waiting for SSE frames (received {} so far)",
                frames.len()
            );

            let chunk = if self.is_chunked {
                let mut size_line = String::new();
                let n = tokio::time::timeout(remaining, self.reader.read_line(&mut size_line))
                    .await
                    .expect("timed out waiting for SSE chunk size")
                    .expect("failed reading SSE chunk size");
                if n == 0 {
                    break;
                }
                let hex_len = size_line.trim().split(';').next().unwrap_or("");
                let len = usize::from_str_radix(hex_len, 16)
                    .unwrap_or_else(|e| panic!("invalid SSE chunk size {size_line:?}: {e}"));
                if len == 0 {
                    break;
                }
                let mut raw = vec![0u8; len];
                self.reader.read_exact(&mut raw).await.unwrap();
                let mut crlf = [0u8; 2];
                let _ = self.reader.read_exact(&mut crlf).await;
                raw
            } else {
                let mut raw = vec![0u8; 4096];
                let n = tokio::time::timeout(remaining, self.reader.read(&mut raw))
                    .await
                    .expect("timed out waiting for SSE bytes")
                    .expect("failed reading SSE bytes");
                if n == 0 {
                    break;
                }
                raw.truncate(n);
                raw
            };

            for byte in chunk {
                if byte != b'\r' {
                    self.buf.push(byte);
                }
            }
        }

        frames
    }
}

fn take_next_sse_frame(buf: &mut Vec<u8>) -> Option<SseFrame> {
    loop {
        let pos = buf.windows(2).position(|w| w == b"\n\n")?;
        let raw_bytes: Vec<u8> = buf.drain(..pos + 2).collect();
        let raw = String::from_utf8_lossy(&raw_bytes[..pos]);
        if let Some(frame) = parse_sse_frame(&raw) {
            return Some(frame);
        }
    }
}

fn parse_sse_frame(raw: &str) -> Option<SseFrame> {
    let mut id = None;
    let mut event = None;
    let mut data_lines = Vec::new();
    for line in raw.lines() {
        if line.is_empty() || line.starts_with(':') {
            continue;
        }
        if let Some(val) = line.strip_prefix("id:") {
            id = Some(val.trim().to_string());
        } else if let Some(val) = line.strip_prefix("event:") {
            event = Some(val.trim().to_string());
        } else if let Some(val) = line.strip_prefix("data:") {
            data_lines.push(val.trim_start().to_string());
        }
    }
    if data_lines.is_empty() {
        return None;
    }
    let data: Value = serde_json::from_str(&data_lines.join("\n"))
        .unwrap_or_else(|e| panic!("invalid SSE JSON ({e}): {}", data_lines.join("\n")));
    Some(SseFrame { id, event, data })
}

async fn poll_session_until<F>(
    addr: SocketAddr,
    token: &str,
    session_id: &str,
    description: &str,
    mut predicate: F,
) -> Value
where
    F: FnMut(&Value) -> bool,
{
    let deadline = tokio::time::Instant::now() + E2E_TIMEOUT;
    let path = format!("/v1/sessions/{session_id}");
    loop {
        let (status, detail) = http_json(addr, "GET", &path, Some(token), None).await;
        assert_eq!(status, 200, "GET {path} failed while polling {description}");
        if predicate(&detail) {
            return detail;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for session {session_id} ({description}); last detail: {detail}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn e2e_plugin_scheduler_full_lifecycle_over_real_tcp() {
    let data_dir = tempdir().expect("create temp data_dir");
    let workspace_dir = tempdir().expect("create temp workspace");
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind real TCP listener");
    let addr = listener.local_addr().expect("read bound addr");

    let config = ServerConfig {
        host: "127.0.0.1".to_string(),
        port: addr.port(),
        data_dir: data_dir.path().to_path_buf(),
        instance_suffix: Some("e2e-plugin".to_string()),
        api_key: None,
        max_concurrent_sessions: 4,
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
    .expect("init AuthConfig");
    let api_key = auth.api_key().to_string();

    let store = Store::open(config.data_dir.join("scheduler.db")).expect("open SQLite store");
    let attachments =
        AttachmentStore::from_data_dir_with_limit(&config.data_dir, config.max_attachment_bytes);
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

    let state = Arc::new(AppState::new(
        config,
        auth,
        manager.clone(),
        plugin_host.clone(),
        lifecycle,
    ));
    let app = build_router(Arc::clone(&state));
    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    let server_task = tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async {
                let _ = shutdown_rx.await;
            })
            .await
    });

    // 1. Public /health & authenticated /v1/plugins import
    let (status, health) = http_json(addr, "GET", "/health", None, None).await;
    assert_eq!(status, 200);
    assert_eq!(health["status"], "ok");
    assert_eq!(health["instance_suffix"], "e2e-plugin");

    let (status, unauth) = http_json(addr, "GET", "/v1/plugins", None, None).await;
    assert_eq!(status, 401);
    assert_eq!(unauth["error"]["code"], "unauthorized");

    let zip_bytes = build_mock_plugin_zip("mock-e2e", "0.1.0");
    let import_resp = http_raw_request(
        addr,
        "POST",
        "/v1/plugins/import",
        Some(&api_key),
        Some("application/zip"),
        Some(&zip_bytes),
    )
    .await;
    assert_eq!(
        import_resp.status,
        200,
        "import failed: {}",
        String::from_utf8_lossy(&import_resp.body)
    );
    let imported: Value = serde_json::from_slice(&import_resp.body).unwrap();
    assert_eq!(imported["plugin"]["id"], "mock-e2e");
    assert_eq!(imported["plugin"]["health"]["status"], "ready");

    // Probe options on imported plugin
    let (status, probed) = http_json(
        addr,
        "GET",
        "/v1/plugins/mock-e2e?probe_options=true",
        Some(&api_key),
        None,
    )
    .await;
    assert_eq!(status, 200);
    assert!(
        probed["options"]
            .as_array()
            .unwrap()
            .iter()
            .any(|o| o["id"] == "model")
    );

    // 2. Create session with mock-e2e and wait until idle
    let (status, created) = http_json(
        addr,
        "POST",
        "/v1/sessions",
        Some(&api_key),
        Some(&json!({
            "plugin_id": "mock-e2e",
            "cwd": workspace_dir.path(),
            "options": { "model": "mock-fast" },
            "permission_policy": "manual"
        })),
    )
    .await;
    assert_eq!(status, 201);
    let session_id = created["record"]["id"].as_str().unwrap().to_string();

    let idle_detail = poll_session_until(addr, &api_key, &session_id, "initial idle", |d| {
        d["record"]["state"] == "idle"
    })
    .await;
    let seq_before_turn1 = idle_detail["snapshot"]["last_seq"].as_u64().unwrap();
    assert!(seq_before_turn1 >= 1);

    // 3. Multimodal text + inline PNG + resource prompt with live SSE streaming
    let auth_header = format!("Bearer {api_key}");
    let sse_stream = SseClient::connect(
        addr,
        &format!("/v1/sessions/{session_id}/stream?after_seq={seq_before_turn1}"),
        &[("Authorization", &auth_header)],
    )
    .await;
    let sse_handle = tokio::spawn(async move {
        sse_stream
            .read_until(
                |frame, _| frame.event.as_deref() == Some("turn.finished"),
                E2E_TIMEOUT,
            )
            .await
    });

    let png_bytes = b"\x89PNG\r\n\x1a\nmock-e2e-image-payload";
    let (status, prompt1) = http_json(
        addr,
        "POST",
        &format!("/v1/sessions/{session_id}/prompts"),
        Some(&api_key),
        Some(&json!({
            "blocks": [
                { "type": "text", "text": "inspect screenshot" },
                {
                    "type": "image",
                    "mime_type": "image/png",
                    "data_base64": BASE64.encode(png_bytes),
                    "filename": "screen.png"
                },
                { "type": "resource", "uri": "file:///README.md", "mime_type": "text/markdown" }
            ]
        })),
    )
    .await;
    assert_eq!(status, 202);
    assert_eq!(prompt1["turn"], 1);

    let sse_frames = sse_handle.await.expect("join SSE task");
    let sse_types: Vec<&str> = sse_frames
        .iter()
        .filter_map(|f| f.event.as_deref())
        .collect();
    for expected in [
        "prompt.received",
        "turn.started",
        "thought.delta",
        "plan",
        "tool.started",
        "tool.updated",
        "tool.finished",
        "message.delta",
        "usage",
        "turn.finished",
    ] {
        assert!(
            sse_types.contains(&expected),
            "SSE missing {expected}; got {sse_types:?}"
        );
    }

    let mut prev_seq = seq_before_turn1;
    for frame in &sse_frames {
        let seq = frame.data["seq"].as_u64().unwrap();
        assert!(seq > prev_seq, "SSE seq must increase strictly");
        assert_eq!(frame.id.as_deref(), Some(seq.to_string().as_str()));
        prev_seq = seq;
    }

    let after_turn1 = poll_session_until(addr, &api_key, &session_id, "turn 1 idle", |d| {
        d["record"]["state"] == "idle" && d["snapshot"]["last_seq"].as_u64().unwrap() >= prev_seq
    })
    .await;
    let preview = after_turn1["snapshot"]["assistant_text_preview"]
        .as_str()
        .unwrap_or("");
    assert!(
        preview.contains(&format!(
            "images=1 mimes=image/png bytes={}",
            png_bytes.len()
        )),
        "unexpected preview: {preview}"
    );
    assert!(
        preview.contains("resources=file:///README.md"),
        "unexpected preview: {preview}"
    );

    // Verify stored attachment_id & reuse via image_attachment
    let (_, all_ev_body) = http_json(
        addr,
        "GET",
        &format!("/v1/sessions/{session_id}/events?after_seq=0"),
        Some(&api_key),
        None,
    )
    .await;
    let all_events = all_ev_body["events"].as_array().unwrap();
    let prompt_ev = all_events
        .iter()
        .find(|e| e["type"] == "prompt.received")
        .unwrap();
    let att_id = prompt_ev["blocks"][1]["attachment_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(att_id.len(), 64);

    // Verify SSE resume via Last-Event-ID has zero gaps or duplicates
    let mid_seq = (all_events.len() / 2) as u64;
    let expected_tail = all_events.len() - mid_seq as usize;
    let sse_resume = SseClient::connect(
        addr,
        &format!("/v1/sessions/{session_id}/stream"),
        &[
            ("Authorization", &auth_header),
            ("Last-Event-ID", &mid_seq.to_string()),
        ],
    )
    .await;
    let resumed_frames = sse_resume
        .read_until(|_, acc| acc.len() + 1 >= expected_tail, E2E_TIMEOUT)
        .await;
    let resumed_seqs: Vec<u64> = resumed_frames
        .iter()
        .map(|f| f.data["seq"].as_u64().unwrap())
        .collect();
    let expected_seqs: Vec<u64> = (mid_seq + 1..=all_events.len() as u64).collect();
    assert_eq!(resumed_seqs, expected_seqs);

    // 4. SLOW_STEER mid-turn steer
    let seq_before_steer = all_events.last().unwrap()["seq"].as_u64().unwrap();
    let (status, prompt_steer) = http_json(
        addr,
        "POST",
        &format!("/v1/sessions/{session_id}/prompts"),
        Some(&api_key),
        Some(&json!({ "text": "SLOW_STEER" })),
    )
    .await;
    assert_eq!(status, 202);
    let steer_turn = prompt_steer["turn"].as_u64().unwrap();

    poll_session_until(
        addr,
        &api_key,
        &session_id,
        "running SLOW_STEER after slow-start",
        |d| {
            d["record"]["state"] == "running"
                && d["snapshot"]["assistant_text_preview"]
                    .as_str()
                    .unwrap_or("")
                    .contains("slow-start:")
        },
    )
    .await;

    let (status, steer_resp) = http_json(
        addr,
        "POST",
        &format!("/v1/sessions/{session_id}/steer"),
        Some(&api_key),
        Some(&json!({ "text": "prioritize unit tests" })),
    )
    .await;
    assert_eq!(status, 200, "steer failed: {steer_resp}");
    assert_eq!(steer_resp["turn"], steer_turn);
    assert_eq!(steer_resp["outcome"], "injected");

    let after_steer = poll_session_until(addr, &api_key, &session_id, "idle after steer", |d| {
        d["record"]["state"] == "idle"
    })
    .await;
    assert!(
        after_steer["snapshot"]["assistant_text_preview"]
            .as_str()
            .unwrap_or("")
            .contains("steered(injected):prioritize unit tests")
    );
    let (_, steer_evs) = http_json(
        addr,
        "GET",
        &format!("/v1/sessions/{session_id}/events?after_seq={seq_before_steer}"),
        Some(&api_key),
        None,
    )
    .await;
    assert!(
        steer_evs["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["type"] == "steer.applied" && e["outcome"] == "injected")
    );

    // 5. ASK_PERMISSION manual approval
    let (status, _) = http_json(
        addr,
        "POST",
        &format!("/v1/sessions/{session_id}/prompts"),
        Some(&api_key),
        Some(&json!({ "text": "ASK_PERMISSION" })),
    )
    .await;
    assert_eq!(status, 202);

    let waiting_perm = poll_session_until(addr, &api_key, &session_id, "waiting_permission", |d| {
        d["record"]["state"] == "waiting_permission"
            && !d["snapshot"]["pending_permissions"]
                .as_array()
                .is_none_or(Vec::is_empty)
    })
    .await;
    let perm_req_id = waiting_perm["snapshot"]["pending_permissions"][0]["request_id"]
        .as_str()
        .unwrap()
        .to_string();

    let (status, perm_resp) = http_json(
        addr,
        "POST",
        &format!("/v1/sessions/{session_id}/permissions/{perm_req_id}"),
        Some(&api_key),
        Some(&json!({ "allow": true, "option_id": "allow_once" })),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(perm_resp["answered"], true);

    let after_perm = poll_session_until(addr, &api_key, &session_id, "idle after perm", |d| {
        d["record"]["state"] == "idle"
    })
    .await;
    assert!(
        after_perm["snapshot"]["assistant_text_preview"]
            .as_str()
            .unwrap_or("")
            .contains("permission=allowed(option=allow_once)")
    );

    // 6. ASK_FORM elicitation validation error + valid submission
    let (status, _) = http_json(
        addr,
        "POST",
        &format!("/v1/sessions/{session_id}/prompts"),
        Some(&api_key),
        Some(&json!({ "text": "ASK_FORM" })),
    )
    .await;
    assert_eq!(status, 202);

    let waiting_form = poll_session_until(addr, &api_key, &session_id, "waiting_input", |d| {
        d["record"]["state"] == "waiting_input"
            && d["snapshot"]["pending_elicitation"]["request_id"].is_string()
    })
    .await;
    let elic_req_id = waiting_form["snapshot"]["pending_elicitation"]["request_id"]
        .as_str()
        .unwrap()
        .to_string();

    // Missing required field `project_name` -> 400 invalid_input
    let (status, invalid_form) = http_json(
        addr,
        "POST",
        &format!("/v1/sessions/{session_id}/elicitations/{elic_req_id}"),
        Some(&api_key),
        Some(&json!({ "status": "submitted", "answers": { "env": "prod" } })),
    )
    .await;
    assert_eq!(status, 400);
    assert_eq!(invalid_form["error"]["code"], "invalid_input");

    // Valid form submission -> 200
    let (status, ok_form) = http_json(
        addr,
        "POST",
        &format!("/v1/sessions/{session_id}/elicitations/{elic_req_id}"),
        Some(&api_key),
        Some(&json!({
            "status": "submitted",
            "answers": { "project_name": "eucli", "env": "prod", "confirm": true }
        })),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(
        ok_form,
        json!({ "answered": true, "request_id": elic_req_id, "status": "submitted" })
    );

    let after_form = poll_session_until(addr, &api_key, &session_id, "idle after form", |d| {
        d["record"]["state"] == "idle"
    })
    .await;
    assert!(
        after_form["snapshot"]["assistant_text_preview"]
            .as_str()
            .unwrap_or("")
            .contains("form=submitted:")
    );

    // 7. Stop session -> POST /v1/sessions/{id}/resume -> continue turn with reused attachment
    let (status, stop_resp) = http_json(
        addr,
        "DELETE",
        &format!("/v1/sessions/{session_id}?purge=false"),
        Some(&api_key),
        None,
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(stop_resp, json!({ "stopped": true, "purged": false }));

    let (status, health_stopped) = http_json(addr, "GET", "/health", None, None).await;
    assert_eq!(status, 200);
    assert_eq!(health_stopped["active_sessions"], 0);

    let (status, resumed_resp) = http_json(
        addr,
        "POST",
        &format!("/v1/sessions/{session_id}/resume"),
        Some(&api_key),
        Some(&json!({ "options": { "effort": "high" } })),
    )
    .await;
    assert_eq!(status, 200, "resume failed: {resumed_resp}");
    assert_eq!(resumed_resp["record"]["options"]["effort"], "high");

    let resumed_idle = poll_session_until(addr, &api_key, &session_id, "resumed idle", |d| {
        d["record"]["state"] == "idle" && d["record"]["resume_count"] == 1
    })
    .await;
    let seq_after_resume = resumed_idle["snapshot"]["last_seq"].as_u64().unwrap();

    let (status, post_resume_prompt) = http_json(
        addr,
        "POST",
        &format!("/v1/sessions/{session_id}/prompts"),
        Some(&api_key),
        Some(&json!({
            "blocks": [
                { "type": "text", "text": "after resume check" },
                { "type": "image_attachment", "attachment_id": att_id }
            ]
        })),
    )
    .await;
    assert_eq!(status, 202);
    assert!(post_resume_prompt["turn"].as_u64().unwrap() >= 5);

    let after_resume_turn = poll_session_until(
        addr,
        &api_key,
        &session_id,
        "idle after post-resume turn",
        |d| {
            d["record"]["state"] == "idle"
                && d["snapshot"]["last_seq"].as_u64().unwrap() > seq_after_resume + 2
        },
    )
    .await;
    assert!(
        after_resume_turn["snapshot"]["assistant_text_preview"]
            .as_str()
            .unwrap_or("")
            .contains("echo: after resume check")
    );

    // 8. Delete & purge session + uninstall plugin + graceful shutdown
    let (status, purge_resp) = http_json(
        addr,
        "DELETE",
        &format!("/v1/sessions/{session_id}?purge=true"),
        Some(&api_key),
        None,
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(purge_resp, json!({ "stopped": true, "purged": true }));

    let (status, missing_resp) = http_json(
        addr,
        "GET",
        &format!("/v1/sessions/{session_id}"),
        Some(&api_key),
        None,
    )
    .await;
    assert_eq!(status, 404);
    assert_eq!(missing_resp["error"]["code"], "not_found");

    let (status, uninstall_resp) = http_json(
        addr,
        "DELETE",
        "/v1/plugins/mock-e2e?purge_data=true",
        Some(&api_key),
        None,
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(
        uninstall_resp,
        json!({ "removed": true, "plugin_id": "mock-e2e", "purged_data": true })
    );

    let _ = shutdown_tx.send(());
    let serve_res = tokio::time::timeout(E2E_TIMEOUT, server_task)
        .await
        .expect("timed out waiting for HTTP server shutdown")
        .expect("HTTP server panicked");
    serve_res.expect("HTTP server exited with error");

    manager.shutdown().await;
    plugin_host.shutdown_all().await;
    drop(state);
    drop(manager);
    drop(plugin_host);

    data_dir
        .close()
        .expect("temp data_dir should close cleanly on Windows");
    workspace_dir
        .close()
        .expect("temp workspace_dir should close cleanly");
}
