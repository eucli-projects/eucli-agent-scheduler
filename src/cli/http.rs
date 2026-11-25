//! Typed HTTP client for the eucli-agent-scheduler REST and SSE endpoints.
//!
//! [`SchedulerClient`] is the single network entry point for `eucli-as`. It
//! normalizes the base URL once at construction, injects
//! `Authorization: Bearer <token>` on every `/v1/*` call, and maps the
//! scheduler's `{"error":{"code","message"}}` envelope onto [`CliError::Server`].

use std::time::Duration;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use super::CliError;
use crate::agents::AgentProbe;
use crate::driver::PermissionDecision;
use crate::event::{Event, SessionState};
use crate::manager::CreateSessionParams;
use crate::session::{PromptEnqueueResult, SessionDetail};

/// Timeout for establishing the underlying TCP/TLS connection.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Timeout applied to non-streaming REST calls only. SSE responses must never
/// inherit a total-request deadline, otherwise long-lived watches get cut off.
const REST_TIMEOUT: Duration = Duration::from_secs(30);

/// JSON body of `GET /health`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HealthStatus {
    pub status: String,
    pub service: String,
    pub version: String,
    pub instance_suffix: Option<String>,
    pub active_sessions: usize,
}

/// JSON body of `GET /v1/agents`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentsList {
    pub agents: Vec<AgentProbe>,
}

/// JSON body of `GET /v1/sessions`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionsList {
    pub sessions: Vec<SessionDetail>,
}

/// JSON body of `POST /v1/sessions/{id}/cancel`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CancelResult {
    pub cancelled: bool,
}

/// JSON body of `POST /v1/sessions/{id}/permissions/{req_id}`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnswerPermissionResult {
    pub answered: bool,
    pub request_id: String,
}

/// JSON body of `GET /v1/sessions/{id}/events`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EventsList {
    pub events: Vec<Event>,
}

/// JSON body of `DELETE /v1/sessions/{id}`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeleteSessionResult {
    pub stopped: bool,
    pub purged: bool,
}

/// Async client covering every REST and SSE endpoint of the scheduler.
#[derive(Debug, Clone)]
pub struct SchedulerClient {
    /// Normalized base URL without a trailing slash, e.g. `http://127.0.0.1:9380`.
    base_url: String,
    api_key: Option<String>,
    http: reqwest::Client,
}

impl SchedulerClient {
    /// Builds a client for `base_url`.
    ///
    /// The URL is trimmed of trailing slashes and validated eagerly so
    /// malformed endpoints fail before the first request. No global request
    /// timeout is configured: only non-streaming calls carry [`REST_TIMEOUT`].
    pub fn new(base_url: impl Into<String>, api_key: Option<String>) -> Result<Self, CliError> {
        let base_url = normalize_base_url(&base_url.into())?;
        let api_key = api_key
            .map(|key| key.trim().to_string())
            .filter(|key| !key.is_empty());
        let http = reqwest::Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .build()
            .map_err(|err| CliError::Transport(format!("failed to build HTTP client: {err}")))?;
        Ok(Self {
            base_url,
            api_key,
            http,
        })
    }

    /// `GET /health` — public endpoint; the API key is deliberately not sent.
    pub async fn health(&self) -> Result<HealthStatus, CliError> {
        let request = self
            .http
            .get(format!("{}/health", self.base_url))
            .timeout(REST_TIMEOUT);
        send_json(request).await
    }

    /// `GET /v1/agents`
    pub async fn list_agents(&self) -> Result<AgentsList, CliError> {
        let request = self.authenticated(reqwest::Method::GET, self.v1_endpoint(&["agents"]))?;
        send_json(request).await
    }

    /// `POST /v1/sessions`
    pub async fn create_session(
        &self,
        params: &CreateSessionParams,
    ) -> Result<SessionDetail, CliError> {
        let request = self
            .authenticated(reqwest::Method::POST, self.v1_endpoint(&["sessions"]))?
            .json(params);
        send_json(request).await
    }

    /// `GET /v1/sessions` with an optional `state` filter.
    pub async fn list_sessions(
        &self,
        state: Option<SessionState>,
    ) -> Result<SessionsList, CliError> {
        let mut request =
            self.authenticated(reqwest::Method::GET, self.v1_endpoint(&["sessions"]))?;
        if let Some(state) = state {
            request = request.query(&[("state", state.as_str())]);
        }
        send_json(request).await
    }

    /// `GET /v1/sessions/{id}`
    pub async fn get_session(&self, id: &str) -> Result<SessionDetail, CliError> {
        let request = self.authenticated(reqwest::Method::GET, self.session_endpoint(id)?)?;
        send_json(request).await
    }

    /// `POST /v1/sessions/{id}/prompts`
    pub async fn send_prompt(
        &self,
        id: &str,
        prompt: &str,
        queue: bool,
    ) -> Result<PromptEnqueueResult, CliError> {
        let body = SendPromptBody { prompt, queue };
        let request = self
            .authenticated(
                reqwest::Method::POST,
                format!("{}/prompts", self.session_endpoint(id)?),
            )?
            .json(&body);
        send_json(request).await
    }

    /// `POST /v1/sessions/{id}/cancel`
    pub async fn cancel_session(&self, id: &str) -> Result<CancelResult, CliError> {
        let request = self.authenticated(
            reqwest::Method::POST,
            format!("{}/cancel", self.session_endpoint(id)?),
        )?;
        send_json(request).await
    }

    /// `POST /v1/sessions/{id}/permissions/{req_id}`
    pub async fn answer_permission(
        &self,
        id: &str,
        req_id: &str,
        decision: &PermissionDecision,
    ) -> Result<AnswerPermissionResult, CliError> {
        let req_id = validate_identifier(req_id, "permission request id")?;
        let body = AnswerPermissionBody {
            decision: if decision.allow { "allow" } else { "deny" },
            option_id: decision.option_id.as_deref(),
        };
        let request = self
            .authenticated(
                reqwest::Method::POST,
                format!(
                    "{}/permissions/{}",
                    self.session_endpoint(id)?,
                    encode_path_segment(req_id)
                ),
            )?
            .json(&body);
        send_json(request).await
    }

    /// `GET /v1/sessions/{id}/events?after_seq=&limit=&include_raw=`
    pub async fn list_events(
        &self,
        id: &str,
        after_seq: u64,
        limit: usize,
        include_raw: bool,
    ) -> Result<EventsList, CliError> {
        let query = ListEventsQuery {
            after_seq,
            limit,
            include_raw,
        };
        let request = self
            .authenticated(
                reqwest::Method::GET,
                format!("{}/events", self.session_endpoint(id)?),
            )?
            .query(&query);
        send_json(request).await
    }

    /// `DELETE /v1/sessions/{id}?purge=`
    pub async fn delete_session(
        &self,
        id: &str,
        purge: bool,
    ) -> Result<DeleteSessionResult, CliError> {
        let request = self
            .authenticated(reqwest::Method::DELETE, self.session_endpoint(id)?)?
            .query(&DeleteSessionQuery { purge });
        send_json(request).await
    }

    /// `GET /v1/sessions/{id}/stream?after_seq=`
    ///
    /// Returns the raw streaming response so callers can feed its
    /// [`reqwest::Response::bytes_stream`] into [`crate::cli::sse`]. When
    /// `after_seq` is non-zero it is sent both as the query cursor and as the
    /// `Last-Event-ID` header, matching the server's resume semantics.
    pub async fn open_event_stream(
        &self,
        id: &str,
        after_seq: u64,
    ) -> Result<reqwest::Response, CliError> {
        let mut request = self
            .http
            .get(format!("{}/stream", self.session_endpoint(id)?))
            .query(&StreamEventsQuery { after_seq })
            .header(reqwest::header::ACCEPT, "text/event-stream")
            .header(reqwest::header::AUTHORIZATION, self.auth_header()?);
        if after_seq > 0 {
            request = request.header("Last-Event-ID", after_seq.to_string());
        }
        let response = request.send().await.map_err(transport_error)?;
        ensure_success(response).await
    }

    fn session_endpoint(&self, id: &str) -> Result<String, CliError> {
        let id = validate_identifier(id, "session id")?;
        Ok(self.v1_endpoint(&["sessions", id]))
    }

    fn v1_endpoint(&self, segments: &[&str]) -> String {
        let mut url = format!("{}/v1", self.base_url);
        for segment in segments {
            url.push('/');
            url.push_str(&encode_path_segment(segment));
        }
        url
    }

    fn authenticated(
        &self,
        method: reqwest::Method,
        url: String,
    ) -> Result<reqwest::RequestBuilder, CliError> {
        Ok(self
            .http
            .request(method, url)
            .timeout(REST_TIMEOUT)
            .header(reqwest::header::AUTHORIZATION, self.auth_header()?))
    }

    fn auth_header(&self) -> Result<String, CliError> {
        match self.api_key.as_deref() {
            Some(key) if !key.is_empty() => Ok(format!("Bearer {key}")),
            _ => Err(CliError::Config(
                "missing API key for authenticated endpoint".to_string(),
            )),
        }
    }
}

/// Parses a JSON success body, or converts a non-2xx response into
/// [`CliError::Server`] carrying the scheduler's error envelope.
async fn decode_json<T: DeserializeOwned>(resp: reqwest::Response) -> Result<T, CliError> {
    let resp = ensure_success(resp).await?;
    let body = resp.text().await.map_err(transport_error)?;
    Ok(serde_json::from_str(&body)?)
}

/// Sends a REST request and decodes its JSON response.
async fn send_json<T: DeserializeOwned>(request: reqwest::RequestBuilder) -> Result<T, CliError> {
    let response = request.send().await.map_err(transport_error)?;
    decode_json(response).await
}

/// Passes successful responses through and turns everything else into a
/// [`CliError::Server`], preferring the scheduler's structured error envelope.
async fn ensure_success(resp: reqwest::Response) -> Result<reqwest::Response, CliError> {
    if resp.status().is_success() {
        return Ok(resp);
    }

    let status = resp.status();
    let reason = status.canonical_reason().unwrap_or("request failed");
    let body = resp.text().await.map_err(transport_error)?;
    let trimmed = body.trim();

    let error = match serde_json::from_str::<ErrorEnvelope>(trimmed) {
        Ok(envelope) => CliError::Server {
            status: status.as_u16(),
            code: envelope.error.code,
            message: envelope.error.message,
        },
        Err(_) => CliError::Server {
            status: status.as_u16(),
            code: "http_error".to_string(),
            message: if trimmed.is_empty() {
                reason.to_string()
            } else {
                trimmed.to_string()
            },
        },
    };
    Err(error)
}

fn transport_error(err: reqwest::Error) -> CliError {
    CliError::Transport(err.to_string())
}

/// Trims the URL, requires an absolute `http`/`https` endpoint without query
/// or fragment, and strips trailing slashes.
fn normalize_base_url(raw: &str) -> Result<String, CliError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(CliError::Config("server URL must not be empty".to_string()));
    }
    let url = reqwest::Url::parse(trimmed)
        .map_err(|err| CliError::Config(format!("invalid server URL '{trimmed}': {err}")))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(CliError::Config(format!(
            "invalid server URL '{trimmed}': expected an http or https URL"
        )));
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err(CliError::Config(format!(
            "invalid server URL '{trimmed}': query and fragment components are not allowed"
        )));
    }
    Ok(url.as_str().trim_end_matches('/').to_string())
}

/// Rejects empty identifiers and bare `.`/`..` segments, which a URL parser
/// would otherwise treat as path traversal rather than an opaque identifier.
fn validate_identifier<'a>(raw: &'a str, field: &str) -> Result<&'a str, CliError> {
    if raw.trim().is_empty() {
        return Err(CliError::InvalidArgument(format!(
            "{field} must not be empty"
        )));
    }
    if matches!(raw, "." | "..") {
        return Err(CliError::InvalidArgument(format!(
            "invalid {field} '{raw}': path traversal segments are not allowed"
        )));
    }
    Ok(raw)
}

/// Percent-encodes every byte outside the RFC 3986 unreserved set so dynamic
/// identifiers can never inject path structure.
fn encode_path_segment(raw: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut encoded = String::with_capacity(raw.len());
    for byte in raw.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            encoded.push(char::from(byte));
        } else {
            encoded.push('%');
            encoded.push(char::from(HEX[usize::from(byte >> 4)]));
            encoded.push(char::from(HEX[usize::from(byte & 0x0f)]));
        }
    }
    encoded
}

#[derive(Debug, Deserialize)]
struct ErrorEnvelope {
    error: ErrorDetail,
}

#[derive(Debug, Deserialize)]
struct ErrorDetail {
    code: String,
    message: String,
}

#[derive(Debug, Serialize)]
struct SendPromptBody<'a> {
    prompt: &'a str,
    queue: bool,
}

#[derive(Debug, Serialize)]
struct AnswerPermissionBody<'a> {
    decision: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    option_id: Option<&'a str>,
}

#[derive(Debug, Serialize)]
struct ListEventsQuery {
    after_seq: u64,
    limit: usize,
    include_raw: bool,
}

#[derive(Debug, Serialize)]
struct DeleteSessionQuery {
    purge: bool,
}

#[derive(Debug, Serialize)]
struct StreamEventsQuery {
    after_seq: u64,
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::Arc;
    use std::time::Duration;

    use futures_util::StreamExt;
    use serde_json::json;
    use tempfile::TempDir;
    use tokio::net::TcpListener;
    use tokio::sync::mpsc;
    use tokio::task::JoinHandle;

    use super::*;
    use crate::agents::AgentRegistry;
    use crate::api::{AppState, build_router};
    use crate::auth::AuthConfig;
    use crate::config::ServerConfig;
    use crate::driver::{
        AgentDriver, DriverCommand, DriverError, DriverLaunchConfig, DriverSignal,
    };
    use crate::event::{EventBody, StopReason, Usage};
    use crate::manager::SessionManager;
    use crate::store::Store;

    const TEST_TOKEN: &str = "http-client-test-token";

    /// In-memory driver that acknowledges prompts and completes turns at once.
    #[derive(Debug, Clone, Copy, Default)]
    struct FakeAgentDriver;

    impl AgentDriver for FakeAgentDriver {
        fn spawn(
            &self,
            _cfg: DriverLaunchConfig,
            mut commands: mpsc::UnboundedReceiver<DriverCommand>,
            signals: mpsc::UnboundedSender<DriverSignal>,
        ) -> Pin<Box<dyn Future<Output = Result<(), DriverError>> + Send>> {
            Box::pin(async move {
                let _ = signals.send(DriverSignal::Ready {
                    agent_session_id: Some("fake-acp-session".to_string()),
                    pid: Some(4242),
                    adapter: Some("fake-acp".to_string()),
                });

                while let Some(command) = commands.recv().await {
                    match command {
                        DriverCommand::Prompt { turn, text } => {
                            let _ = signals.send(DriverSignal::Event {
                                turn: Some(turn),
                                body: EventBody::TurnStarted { prompt: text },
                                raw: Some(json!({ "fake": true })),
                            });
                            let _ = signals.send(DriverSignal::Event {
                                turn: Some(turn),
                                body: EventBody::MessageDelta {
                                    text: "hello".to_string(),
                                },
                                raw: None,
                            });
                            let _ = signals.send(DriverSignal::Event {
                                turn: Some(turn),
                                body: EventBody::TurnFinished {
                                    stop_reason: StopReason::EndTurn,
                                    usage: Usage::default(),
                                },
                                raw: None,
                            });
                            let _ = signals.send(DriverSignal::TurnCompleted { turn });
                        }
                        DriverCommand::Cancel => {}
                        DriverCommand::AnswerPermission { reply, .. } => {
                            let _ = reply.send(Ok(()));
                        }
                        DriverCommand::Close => {
                            let _ = signals.send(DriverSignal::Exited {
                                reason: "closed".to_string(),
                                is_error: false,
                            });
                            return Ok(());
                        }
                    }
                }
                Ok(())
            })
        }
    }

    struct TestServer {
        base_url: String,
        workspace_dir: TempDir,
        task: JoinHandle<()>,
    }

    impl Drop for TestServer {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    async fn spawn_test_server(max_concurrent_sessions: usize) -> TestServer {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let data_dir = TempDir::new().unwrap();
        let workspace_dir = TempDir::new().unwrap();

        let config = ServerConfig {
            host: "127.0.0.1".to_string(),
            port: addr.port(),
            data_dir: data_dir.path().to_path_buf(),
            instance_suffix: Some("http-client-test".to_string()),
            api_key: Some(TEST_TOKEN.to_string()),
            max_concurrent_sessions,
            default_idle_ttl_secs: 300,
            default_permission_timeout_secs: 30,
            agents_file: None,
        };
        let auth = AuthConfig::load_or_init(
            &config.data_dir,
            config.port,
            config.instance_suffix.clone(),
            config.api_key.as_deref(),
        )
        .unwrap();
        let registry = AgentRegistry::builtin().unwrap();
        let store = Store::open_in_memory().unwrap();
        let manager =
            SessionManager::new(config.clone(), registry, store, Arc::new(FakeAgentDriver))
                .unwrap();
        let app = build_router(Arc::new(AppState::new(config, auth, manager)));

        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        TestServer {
            base_url: format!("http://{addr}"),
            workspace_dir,
            task,
        }
    }

    async fn wait_for_state(client: &SchedulerClient, id: &str, state: SessionState) {
        for _ in 0..300 {
            let detail = client.get_session(id).await.unwrap();
            if detail.record.state == state {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("session {id} did not reach state {state}");
    }

    async fn wait_for_turn_finished(client: &SchedulerClient, id: &str) -> Vec<Event> {
        for _ in 0..300 {
            let events = client.list_events(id, 0, 500, false).await.unwrap().events;
            if events
                .iter()
                .any(|event| matches!(event.body, EventBody::TurnFinished { .. }))
            {
                return events;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("session {id} never emitted turn.finished");
    }

    async fn read_sse_until(response: reqwest::Response, needle: &str) -> String {
        let buffer = match tokio::time::timeout(Duration::from_secs(5), async move {
            let mut stream = response.bytes_stream();
            let mut buffer = String::new();
            while let Some(chunk) = stream.next().await {
                let chunk = chunk.expect("SSE chunk failed");
                buffer.push_str(&String::from_utf8_lossy(&chunk));
                if buffer.contains(needle) {
                    break;
                }
            }
            buffer
        })
        .await
        {
            Ok(buffer) => buffer,
            Err(_) => panic!("timed out waiting for SSE payload containing {needle:?}"),
        };
        assert!(
            buffer.contains(needle),
            "SSE stream ended without {needle:?}; payload was: {buffer}"
        );
        buffer
    }

    #[tokio::test]
    async fn health_works_without_api_key() {
        let server = spawn_test_server(2).await;
        let client = SchedulerClient::new(format!("{}/", server.base_url), None).unwrap();
        assert_eq!(client.base_url, server.base_url);
        assert!(client.api_key.is_none());

        let health = client.health().await.unwrap();
        assert_eq!(health.status, "ok");
        assert_eq!(health.service, "eucli-agent-scheduler");
        assert_eq!(health.version, env!("CARGO_PKG_VERSION"));
        assert_eq!(health.instance_suffix.as_deref(), Some("http-client-test"));
        assert_eq!(health.active_sessions, 0);

        // A whitespace-only key normalizes to "no key" and stays healthy.
        let blank_key =
            SchedulerClient::new(server.base_url.clone(), Some("   ".to_string())).unwrap();
        assert!(blank_key.api_key.is_none());
        assert_eq!(blank_key.health().await.unwrap().status, "ok");
    }

    #[tokio::test]
    async fn authenticated_endpoints_reject_missing_or_wrong_key_with_server_error() {
        let server = spawn_test_server(2).await;

        let anonymous = SchedulerClient::new(server.base_url.clone(), None).unwrap();
        match anonymous.list_agents().await.unwrap_err() {
            CliError::Config(message) => {
                assert!(message.contains("missing API key"), "{message}");
            }
            other => panic!("expected config error for a missing key, got {other:?}"),
        }

        let unauthorized =
            SchedulerClient::new(server.base_url.clone(), Some("wrong-token".to_string())).unwrap();
        match unauthorized.list_agents().await.unwrap_err() {
            CliError::Server {
                status,
                code,
                message,
            } => {
                assert_eq!(status, 401);
                assert_eq!(code, "unauthorized");
                assert!(message.contains("invalid bearer token"), "{message}");
            }
            other => panic!("expected 401 server error for a wrong key, got {other:?}"),
        }

        // `/health` remains public even when the client holds a bad key.
        assert!(unauthorized.health().await.is_ok());
    }

    #[tokio::test]
    async fn full_rest_client_roundtrip_and_sse_stream_open() {
        let server = spawn_test_server(4).await;
        let client =
            SchedulerClient::new(server.base_url.clone(), Some(TEST_TOKEN.to_string())).unwrap();

        let agents = client.list_agents().await.unwrap();
        assert!(
            agents.agents.iter().any(|agent| agent.id == "codex"),
            "built-in agents must include codex"
        );

        let created = client
            .create_session(&CreateSessionParams {
                agent: "codex".to_string(),
                cwd: server.workspace_dir.path().to_path_buf(),
                name: Some("http client roundtrip".to_string()),
                ..CreateSessionParams::default()
            })
            .await
            .unwrap();
        let id = created.record.id.clone();
        assert_eq!(created.record.agent, "codex");
        assert_eq!(created.record.state, SessionState::Starting);

        wait_for_state(&client, &id, SessionState::Idle).await;

        let sessions = client.list_sessions(None).await.unwrap();
        assert!(
            sessions
                .sessions
                .iter()
                .any(|detail| detail.record.id == id)
        );

        let idle_sessions = client
            .list_sessions(Some(SessionState::Idle))
            .await
            .unwrap();
        assert!(
            idle_sessions
                .sessions
                .iter()
                .any(|detail| detail.record.id == id)
        );

        let detail = client.get_session(&id).await.unwrap();
        assert_eq!(detail.record.id, id);
        assert_eq!(detail.snapshot.state, SessionState::Idle);
        assert_eq!(detail.queued_prompts, 0);

        let enqueued = client.send_prompt(&id, "hello", false).await.unwrap();
        assert_eq!(enqueued.turn, 1);
        assert!(!enqueued.queued);
        assert_eq!(enqueued.position, 0);

        let events = wait_for_turn_finished(&client, &id).await;
        wait_for_state(&client, &id, SessionState::Idle).await;

        let event_types: Vec<&str> = events.iter().map(|event| event.body.event_type()).collect();
        assert!(event_types.contains(&"session.started"));
        assert!(event_types.contains(&"turn.started"));
        assert!(event_types.contains(&"turn.finished"));
        assert!(events.iter().all(|event| event.session_id == id));

        let limited = client.list_events(&id, 0, 1, false).await.unwrap();
        assert_eq!(limited.events.len(), 1);

        let with_raw = client.list_events(&id, 0, 500, true).await.unwrap();
        let raw_turn_started = with_raw
            .events
            .iter()
            .find(|event| matches!(event.body, EventBody::TurnStarted { .. }))
            .expect("turn.started event");
        assert_eq!(raw_turn_started.raw, Some(json!({ "fake": true })));

        let without_raw = client.list_events(&id, 0, 500, false).await.unwrap();
        assert!(without_raw.events.iter().all(|event| event.raw.is_none()));

        let last_seq = events.last().map(|event| event.seq).unwrap_or(0);
        let after_last = client.list_events(&id, last_seq, 10, false).await.unwrap();
        assert!(after_last.events.is_empty());

        // A fresh stream replays the persisted history from seq 0.
        let replay = client.open_event_stream(&id, 0).await.unwrap();
        assert!(replay.status().is_success());
        let content_type = replay
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_string();
        assert!(
            content_type.starts_with("text/event-stream"),
            "unexpected content type: {content_type}"
        );
        let replay_payload = read_sse_until(replay, "turn.finished").await;
        assert!(replay_payload.contains("event: session.started"));
        assert!(replay_payload.contains("data:"));

        // A cursor-based stream only yields events after `after_seq`.
        let live = client.open_event_stream(&id, last_seq).await.unwrap();
        let second = client.send_prompt(&id, "again", false).await.unwrap();
        assert_eq!(second.turn, 2);
        let live_payload = read_sse_until(live, "\"turn\":2").await;
        assert!(
            !live_payload.contains("session.started"),
            "cursor stream leaked replayed history: {live_payload}"
        );

        let cancelled = client.cancel_session(&id).await.unwrap();
        assert!(cancelled.cancelled);

        let deleted = client.delete_session(&id, true).await.unwrap();
        assert!(deleted.stopped);
        assert!(deleted.purged);

        match client.get_session(&id).await.unwrap_err() {
            CliError::Server {
                status,
                code,
                message,
            } => {
                assert_eq!(status, 404);
                assert_eq!(code, "not_found");
                assert!(message.contains(&id), "{message}");
            }
            other => panic!("expected 404 after purge, got {other:?}"),
        }

        match client.get_session("does-not-exist").await.unwrap_err() {
            CliError::Server { status, code, .. } => {
                assert_eq!(status, 404);
                assert_eq!(code, "not_found");
            }
            other => panic!("expected 404 for an unknown session, got {other:?}"),
        }

        match client
            .delete_session("does-not-exist", false)
            .await
            .unwrap_err()
        {
            CliError::Server { status, code, .. } => {
                assert_eq!(status, 404);
                assert_eq!(code, "not_found");
            }
            other => panic!("expected 404 deleting an unknown session, got {other:?}"),
        }

        match client
            .open_event_stream("does-not-exist", 0)
            .await
            .unwrap_err()
        {
            CliError::Server { status, code, .. } => {
                assert_eq!(status, 404);
                assert_eq!(code, "not_found");
            }
            other => panic!("expected 404 streaming an unknown session, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn rejects_invalid_base_urls_and_normalizes_valid_ones() {
        assert!(matches!(
            SchedulerClient::new("", None),
            Err(CliError::Config(_))
        ));
        assert!(matches!(
            SchedulerClient::new("   ", None),
            Err(CliError::Config(_))
        ));
        assert!(matches!(
            SchedulerClient::new("ftp://example.com", None),
            Err(CliError::Config(_))
        ));
        assert!(matches!(
            SchedulerClient::new("http://example.com?x=1", None),
            Err(CliError::Config(_))
        ));

        let client = SchedulerClient::new("  http://127.0.0.1:9380///  ", None).unwrap();
        assert_eq!(client.base_url, "http://127.0.0.1:9380");
        assert_eq!(
            client.v1_endpoint(&["sessions", "abc"]),
            "http://127.0.0.1:9380/v1/sessions/abc"
        );
    }

    #[test]
    fn identifiers_are_validated_and_percent_encoded() {
        assert_eq!(encode_path_segment("abc-123_.~"), "abc-123_.~");
        assert_eq!(encode_path_segment("a/b c%d"), "a%2Fb%20c%25d");
        assert_eq!(encode_path_segment("会话"), "%E4%BC%9A%E8%AF%9D");

        assert!(validate_identifier("", "session id").is_err());
        assert!(validate_identifier("   ", "session id").is_err());
        assert!(validate_identifier(".", "session id").is_err());
        assert!(validate_identifier("..", "session id").is_err());
        assert_eq!(validate_identifier("abc", "session id").unwrap(), "abc");
    }
}
