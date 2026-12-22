use std::net::SocketAddr;
use std::path::Path;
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
use tempfile::tempdir;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;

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

    let rendered = toml::to_string(&root).expect("serialize temporary agents.toml");
    std::fs::write(path, rendered).expect("write temporary agents.toml");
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
                "content-length" => {
                    content_length = value_trimmed.parse::<usize>().ok();
                }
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
        reader
            .read_exact(&mut chunk)
            .await
            .expect("read chunk data");
        body.extend_from_slice(&chunk);
        let mut crlf = [0u8; 2];
        reader
            .read_exact(&mut crlf)
            .await
            .expect("read chunk trailing CRLF");
    }
    body
}

async fn http_request(
    addr: SocketAddr,
    method: &str,
    path: &str,
    token: Option<&str>,
    json_body: Option<&Value>,
) -> HttpResponse {
    let mut stream = TcpStream::connect(addr)
        .await
        .expect("connect to test HTTP server");

    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n");
    if let Some(tok) = token {
        req.push_str(&format!("Authorization: Bearer {tok}\r\n"));
    }
    let body_bytes = json_body.map(|val| {
        let bytes = serde_json::to_vec(val).expect("serialize request JSON");
        req.push_str("Content-Type: application/json\r\n");
        req.push_str(&format!("Content-Length: {}\r\n", bytes.len()));
        bytes
    });
    req.push_str("\r\n");

    stream
        .write_all(req.as_bytes())
        .await
        .expect("write HTTP request headers");
    if let Some(bytes) = body_bytes {
        stream
            .write_all(&bytes)
            .await
            .expect("write HTTP request body");
    }
    stream.flush().await.expect("flush HTTP request");

    let mut reader = BufReader::new(stream);
    let (status, content_type, content_length, is_chunked) = read_http_head(&mut reader).await;

    let body = if is_chunked {
        read_chunked_body(&mut reader).await
    } else if let Some(len) = content_length {
        let mut buf = vec![0u8; len];
        tokio::time::timeout(E2E_TIMEOUT, reader.read_exact(&mut buf))
            .await
            .expect("timed out reading HTTP response body")
            .expect("failed reading HTTP response body");
        buf
    } else {
        let mut buf = Vec::new();
        tokio::time::timeout(E2E_TIMEOUT, reader.read_to_end(&mut buf))
            .await
            .expect("timed out reading HTTP response until EOF")
            .expect("failed reading HTTP response until EOF");
        buf
    };

    HttpResponse {
        status,
        content_type,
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
    let resp = http_request(addr, method, path, token, json_body).await;
    let body_json: Value = serde_json::from_slice(&resp.body).unwrap_or_else(|e| {
        panic!(
            "invalid JSON response from {method} {path} (status={}, content_type={}): {e}\n{}",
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
        stream
            .write_all(req.as_bytes())
            .await
            .expect("write SSE HTTP request");
        stream.flush().await.expect("flush SSE HTTP request");

        let mut reader = BufReader::new(stream);
        let (status, content_type, _, is_chunked) = read_http_head(&mut reader).await;
        assert_eq!(status, 200, "unexpected SSE HTTP status for {path}");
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
                "timed out waiting for expected SSE frames (received {} frames so far)",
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
                self.reader
                    .read_exact(&mut raw)
                    .await
                    .expect("read SSE chunk payload");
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
        .unwrap_or_else(|e| panic!("invalid JSON in SSE frame ({e}): {}", data_lines.join("\n")));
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
async fn e2e_acp_scheduler_full_lifecycle_over_real_tcp() {
    let data_dir = tempdir().expect("create temporary data_dir");
    let workspace_dir = tempdir().expect("create temporary workspace cwd");
    let agents_toml_path = data_dir.path().join("test-agents.toml");
    write_mock_agents_toml(&agents_toml_path, env!("CARGO_BIN_EXE_mock_acp_agent"));

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind real TCP listener");
    let addr = listener.local_addr().expect("read bound address");

    let config = ServerConfig {
        host: "127.0.0.1".to_string(),
        port: addr.port(),
        data_dir: data_dir.path().to_path_buf(),
        instance_suffix: Some("e2e-verify".to_string()),
        api_key: None,
        max_concurrent_sessions: 4,
        default_idle_ttl_secs: 300,
        default_permission_timeout_secs: 30,
        agents_file: Some(agents_toml_path.clone()),
    };

    let registry = AgentRegistry::load(Some(&config.data_dir), Some(&agents_toml_path))
        .expect("load agent registry with temporary agents.toml");
    let auth = AuthConfig::load_or_init(
        &config.data_dir,
        config.port,
        config.instance_suffix.clone(),
        config.api_key.as_deref(),
    )
    .expect("initialize AuthConfig");

    let profile_path = config.data_dir.join("service-profile.json");
    assert!(
        profile_path.is_file(),
        "service-profile.json should be created"
    );
    let profile_json: Value = serde_json::from_str(
        &std::fs::read_to_string(&profile_path).expect("read service-profile.json"),
    )
    .expect("parse service-profile.json");
    let api_key = profile_json["api_key"]
        .as_str()
        .expect("api_key string in service-profile.json")
        .to_string();
    assert_eq!(api_key, auth.api_key());

    let store = Store::open(config.data_dir.join("scheduler.db")).expect("open SQLite WAL store");
    let manager = SessionManager::new(config.clone(), registry, store, Arc::new(AcpDriver))
        .expect("create SessionManager with AcpDriver");

    let state = Arc::new(AppState::new(config, auth, manager.clone()));
    let app = build_router(Arc::clone(&state));

    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    let server_task = tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async {
                let _ = shutdown_rx.await;
            })
            .await
    });

    // 1. /health is public (200); /v1/agents requires Bearer token (401 -> 200 with mock-acp).
    let (status, health) = http_json(addr, "GET", "/health", None, None).await;
    assert_eq!(status, 200);
    assert_eq!(health["status"], "ok");
    assert_eq!(health["instance_suffix"], "e2e-verify");
    assert_eq!(health["active_sessions"], 0);

    let (status, unauth) = http_json(addr, "GET", "/v1/agents", None, None).await;
    assert_eq!(status, 401);
    assert_eq!(unauth["error"]["code"], "unauthorized");

    let (status, agents_body) = http_json(addr, "GET", "/v1/agents", Some(&api_key), None).await;
    assert_eq!(status, 200);
    let mock_agent = agents_body["agents"]
        .as_array()
        .expect("agents array")
        .iter()
        .find(|item| item["id"] == "mock-acp")
        .expect("mock-acp must appear in /v1/agents");
    assert_eq!(mock_agent["available"], true);

    // 2. Create session with mock-acp and poll until idle.
    let (status, created) = http_json(
        addr,
        "POST",
        "/v1/sessions",
        Some(&api_key),
        Some(&json!({
            "agent": "mock-acp",
            "cwd": workspace_dir.path(),
            "name": "e2e-real-acp"
        })),
    )
    .await;
    assert_eq!(status, 201);
    let session_id = created["record"]["id"]
        .as_str()
        .expect("created session id")
        .to_string();

    let idle_detail = poll_session_until(addr, &api_key, &session_id, "initial idle", |d| {
        d["record"]["state"] == "idle"
    })
    .await;
    let seq_before_turn1 = idle_detail["snapshot"]["last_seq"].as_u64().unwrap();
    assert!(seq_before_turn1 >= 1);

    // 3. Connect SSE stream, send [plan] [tools] prompt, verify snapshot and replay.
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

    let (status, prompt1) = http_json(
        addr,
        "POST",
        &format!("/v1/sessions/{session_id}/prompts"),
        Some(&api_key),
        Some(&json!({ "prompt": "[plan] [tools]" })),
    )
    .await;
    assert_eq!(status, 202);
    assert_eq!(prompt1["turn"], 1);

    let sse_frames = sse_handle.await.expect("join SSE reader task");
    let sse_types: Vec<&str> = sse_frames
        .iter()
        .filter_map(|f| f.event.as_deref())
        .collect();
    for expected_type in [
        "turn.started",
        "plan",
        "tool.started",
        "tool.finished",
        "message.delta",
        "turn.finished",
    ] {
        assert!(
            sse_types.contains(&expected_type),
            "SSE stream missing {expected_type}; got {sse_types:?}"
        );
    }

    let mut prev_sse_seq = seq_before_turn1;
    for frame in &sse_frames {
        let seq = frame.data["seq"].as_u64().expect("event seq in SSE frame");
        assert!(
            seq > prev_sse_seq,
            "SSE seq must strictly increase (prev={prev_sse_seq}, cur={seq})"
        );
        assert_eq!(frame.id.as_deref(), Some(seq.to_string().as_str()));
        prev_sse_seq = seq;
    }

    let after_turn1 = poll_session_until(addr, &api_key, &session_id, "turn 1 idle", |d| {
        d["record"]["state"] == "idle"
            && d["snapshot"]["last_seq"].as_u64().unwrap() >= prev_sse_seq
    })
    .await;
    assert!(
        after_turn1["snapshot"]["assistant_chars"]
            .as_u64()
            .unwrap_or(0)
            > 0
    );
    assert!(
        after_turn1["snapshot"]["assistant_text_preview"]
            .as_str()
            .unwrap_or("")
            .contains("Inspected Cargo.toml successfully.")
    );
    assert_eq!(
        after_turn1["snapshot"]["plan"]
            .as_array()
            .expect("plan array")
            .len(),
        2
    );

    let (status, full_events_body) = http_json(
        addr,
        "GET",
        &format!("/v1/sessions/{session_id}/events?after_seq=0"),
        Some(&api_key),
        None,
    )
    .await;
    assert_eq!(status, 200);
    let all_events = full_events_body["events"].as_array().expect("events array");
    assert!(!all_events.is_empty());
    for (idx, ev) in all_events.iter().enumerate() {
        assert_eq!(
            ev["seq"].as_u64(),
            Some((idx + 1) as u64),
            "events must be consecutive without gaps or duplicates"
        );
    }

    let mid_seq = (all_events.len() / 2) as u64;
    let (status, replay_body) = http_json(
        addr,
        "GET",
        &format!("/v1/sessions/{session_id}/events?after_seq={mid_seq}"),
        Some(&api_key),
        None,
    )
    .await;
    assert_eq!(status, 200);
    let replayed = replay_body["events"].as_array().expect("replayed events");
    assert_eq!(replayed, &all_events[mid_seq as usize..]);

    // Also verify SSE resume via Last-Event-ID has no gaps or duplicates.
    let expected_tail_len = all_events.len() - mid_seq as usize;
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
        .read_until(|_, acc| acc.len() + 1 >= expected_tail_len, E2E_TIMEOUT)
        .await;
    let resumed_seqs: Vec<u64> = resumed_frames
        .iter()
        .map(|f| f.data["seq"].as_u64().unwrap())
        .collect();
    let expected_seqs: Vec<u64> = (mid_seq + 1..=all_events.len() as u64).collect();
    assert_eq!(resumed_seqs, expected_seqs);

    // 4. [permission] prompt -> waiting_permission -> allow -> idle.
    let seq_before_perm = all_events.last().unwrap()["seq"].as_u64().unwrap();
    let (status, prompt2) = http_json(
        addr,
        "POST",
        &format!("/v1/sessions/{session_id}/prompts"),
        Some(&api_key),
        Some(&json!({ "prompt": "[permission]" })),
    )
    .await;
    assert_eq!(status, 202);
    assert_eq!(prompt2["turn"], 2);

    let waiting = poll_session_until(
        addr,
        &api_key,
        &session_id,
        "waiting_permission with pending request",
        |d| {
            d["record"]["state"] == "waiting_permission"
                && !d["snapshot"]["pending_permissions"]
                    .as_array()
                    .is_none_or(Vec::is_empty)
        },
    )
    .await;
    let req_id = waiting["snapshot"]["pending_permissions"][0]["request_id"]
        .as_str()
        .expect("pending permission request_id")
        .to_string();

    let (status, perm_resp) = http_json(
        addr,
        "POST",
        &format!("/v1/sessions/{session_id}/permissions/{req_id}"),
        Some(&api_key),
        Some(&json!({ "decision": "allow" })),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(perm_resp["answered"], true);
    assert_eq!(perm_resp["request_id"], req_id);

    let after_perm =
        poll_session_until(addr, &api_key, &session_id, "idle after permission", |d| {
            d["record"]["state"] == "idle"
        })
        .await;
    assert!(
        after_perm["snapshot"]["pending_permissions"]
            .as_array()
            .expect("pending_permissions array")
            .is_empty()
    );

    let (status, perm_events_body) = http_json(
        addr,
        "GET",
        &format!("/v1/sessions/{session_id}/events?after_seq={seq_before_perm}"),
        Some(&api_key),
        None,
    )
    .await;
    assert_eq!(status, 200);
    let perm_events = perm_events_body["events"].as_array().unwrap();
    assert!(
        perm_events
            .iter()
            .any(|e| e["type"] == "permission.answered" && e["allow"] == true),
        "expected permission.answered(allow=true) in {perm_events:?}"
    );
    assert!(
        perm_events
            .iter()
            .any(|e| e["type"] == "turn.finished" && e["stop_reason"] == "end_turn"),
        "expected turn.finished(end_turn) after permission approval in {perm_events:?}"
    );

    // 5. [slow] prompt -> running -> cancel -> turn.finished(cancelled) -> idle.
    let seq_before_slow = after_perm["snapshot"]["last_seq"].as_u64().unwrap();
    let (status, prompt3) = http_json(
        addr,
        "POST",
        &format!("/v1/sessions/{session_id}/prompts"),
        Some(&api_key),
        Some(&json!({ "prompt": "[slow]" })),
    )
    .await;
    assert_eq!(status, 202);
    assert_eq!(prompt3["turn"], 3);

    poll_session_until(addr, &api_key, &session_id, "running slow prompt", |d| {
        d["record"]["state"] == "running"
    })
    .await;
    tokio::time::sleep(Duration::from_millis(150)).await;

    let (status, cancel_resp) = http_json(
        addr,
        "POST",
        &format!("/v1/sessions/{session_id}/cancel"),
        Some(&api_key),
        None,
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(cancel_resp["cancelled"], true);

    poll_session_until(addr, &api_key, &session_id, "idle after cancel", |d| {
        d["record"]["state"] == "idle"
    })
    .await;

    let (status, slow_events_body) = http_json(
        addr,
        "GET",
        &format!("/v1/sessions/{session_id}/events?after_seq={seq_before_slow}"),
        Some(&api_key),
        None,
    )
    .await;
    assert_eq!(status, 200);
    let slow_events = slow_events_body["events"].as_array().unwrap();
    assert!(
        slow_events
            .iter()
            .any(|e| e["type"] == "turn.finished" && e["stop_reason"] == "cancelled"),
        "expected turn.finished(cancelled) in {slow_events:?}"
    );

    // 6. DELETE stops session (-> stopped); DELETE?purge=true removes it (-> 404).
    let (status, stop_resp) = http_json(
        addr,
        "DELETE",
        &format!("/v1/sessions/{session_id}"),
        Some(&api_key),
        None,
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(stop_resp, json!({ "stopped": true, "purged": false }));

    let (status, stopped_detail) = http_json(
        addr,
        "GET",
        &format!("/v1/sessions/{session_id}"),
        Some(&api_key),
        None,
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(stopped_detail["record"]["state"], "stopped");
    assert_eq!(stopped_detail["snapshot"]["state"], "stopped");

    let (status, health_after_stop) = http_json(addr, "GET", "/health", None, None).await;
    assert_eq!(status, 200);
    assert_eq!(health_after_stop["active_sessions"], 0);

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

    // 7. Graceful shutdown and clean handle release (Windows temp dirs & SQLite locks).
    let _ = shutdown_tx.send(());
    let serve_res = tokio::time::timeout(E2E_TIMEOUT, server_task)
        .await
        .expect("timed out waiting for HTTP server graceful shutdown")
        .expect("HTTP server task panicked");
    serve_res.expect("HTTP server exited with error");

    manager.shutdown().await;
    drop(state);
    drop(manager);

    data_dir
        .close()
        .expect("temporary data_dir should close cleanly after SQLite and process shutdown");
    workspace_dir
        .close()
        .expect("temporary workspace_dir should close cleanly");
}
