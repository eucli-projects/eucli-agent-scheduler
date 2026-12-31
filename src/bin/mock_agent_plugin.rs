use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::Path;
use std::process::ExitCode;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use eucli_agent_scheduler::event::now_rfc3339;
use eucli_agent_scheduler::plugin::manifest::PluginCapabilities;
use eucli_agent_scheduler::plugin::protocol::{
    HostMessage, MigrationReport, MigrationState, MigrationStatus, PluginEnvelope, PluginMessage,
    SessionOpenMode, WireContentBlock, WireElicitationField, WireEventBody, WireManagedProcess,
    WireManagedProcessKind, WireOptionDescriptor, WirePermissionOption, WireUsage,
    decode_host_line, encode_plugin_line,
};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot, watch};

const MIGRATION_MARKER: &str = ".mock-migrated";
const SLOW_STEER_TICKS: usize = 20;
const SLOW_STEER_TICK_MS: u64 = 100;

type OutTx = mpsc::UnboundedSender<PluginMessage>;
type SharedState = Arc<Mutex<MockState>>;
type PermReply = (bool, Option<String>, Option<String>);
type ElicReply = (String, BTreeMap<String, Value>);

struct ActiveTurn {
    turn: u64,
    cancel_tx: watch::Sender<bool>,
    steer_tx: mpsc::UnboundedSender<(String, Vec<WireContentBlock>)>,
}

struct MockSession {
    external_session_id: String,
    applied_options: BTreeMap<String, Value>,
    turn_counter: u64,
    active_turn: Option<ActiveTurn>,
}

struct ManagedMockProcess {
    info: WireManagedProcess,
    child: Option<std::process::Child>,
}

impl Drop for ManagedMockProcess {
    fn drop(&mut self) {
        if let Some(child) = self.child.as_mut() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[derive(Default)]
struct MockState {
    capabilities: PluginCapabilities,
    plugin_config: BTreeMap<String, Value>,
    sessions: HashMap<String, MockSession>,
    managed_processes: BTreeMap<String, ManagedMockProcess>,
    perm_waiters: HashMap<String, oneshot::Sender<PermReply>>,
    elic_waiters: HashMap<String, oneshot::Sender<ElicReply>>,
}

impl MockState {
    fn flag(&self, env_key: &str, cfg_key: &str) -> bool {
        env_flag(env_key)
            || self
                .plugin_config
                .get(cfg_key)
                .and_then(Value::as_bool)
                .unwrap_or(false)
    }

    fn steer_outcome(&self) -> Option<String> {
        let env = env_str("MOCK_PLUGIN_STEER_OUTCOME");
        if !env.is_empty() {
            return Some(env);
        }
        self.plugin_config
            .get("steerOutcome")
            .and_then(Value::as_str)
            .map(String::from)
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--sleep-worker") {
        let mut line = String::new();
        let _ = std::io::stdin().read_line(&mut line);
        return ExitCode::SUCCESS;
    }
    if let Some(dir) = args.iter().enumerate().find_map(|(i, a)| {
        a.strip_prefix("--data-migration=").or_else(|| {
            (a == "--data-migration")
                .then(|| args.get(i + 1).map(String::as_str))
                .flatten()
        })
    }) {
        return run_migration_cli(Path::new(dir));
    }

    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<PluginMessage>();
    let writer = tokio::spawn(async move {
        let mut stdout = tokio::io::stdout();
        while let Some(msg) = out_rx.recv().await {
            if let Ok(line) = encode_plugin_line(&PluginEnvelope::new(msg))
                && (stdout.write_all(line.as_bytes()).await.is_err()
                    || stdout.flush().await.is_err())
            {
                break;
            }
        }
    });

    let state = Arc::new(Mutex::new(MockState {
        capabilities: resolve_capabilities(&BTreeMap::new()),
        ..MockState::default()
    }));
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        if line.trim().is_empty() {
            continue;
        }
        match decode_host_line(&line) {
            Ok(env) => {
                if handle_host_msg(env.message, &state, &out_tx).await {
                    break;
                }
            }
            Err(err) => {
                eprintln!("mock_agent_plugin invalid frame: {err}");
                let _ = out_tx.send(PluginMessage::Error {
                    request_id: None,
                    session_id: None,
                    code: "protocol_error".into(),
                    message: err.to_string(),
                });
            }
        }
    }
    drop(out_tx);
    let _ = writer.await;
    ExitCode::SUCCESS
}

fn run_migration_cli(data_dir: &Path) -> ExitCode {
    if let Ok(ms) = env_str("MOCK_PLUGIN_MIGRATION_SLEEP_MS").parse::<u64>() {
        std::thread::sleep(Duration::from_millis(ms));
    }
    let res: Result<MigrationState, String> = (|| {
        if env_flag("MOCK_PLUGIN_MIGRATION_FAIL") {
            return Err("injected migration failure".into());
        }
        fs::create_dir_all(data_dir).map_err(|e| format!("create data dir failed: {e}"))?;
        match env_str("MOCK_PLUGIN_MIGRATION_STATE").as_str() {
            "data-unchanged" => Ok(MigrationState::DataUnchanged),
            "migrated" => Ok(MigrationState::Migrated),
            "recovered" => Ok(MigrationState::Recovered),
            _ => {
                let marker = data_dir.join(MIGRATION_MARKER);
                if marker.exists() {
                    return Ok(MigrationState::DataUnchanged);
                }
                fs::write(&marker, b"v1\n").map_err(|e| format!("write marker failed: {e}"))?;
                Ok(MigrationState::Migrated)
            }
        }
    })();
    let (status, migration_state, error, code) = match res {
        Ok(s) => (MigrationStatus::Success, Some(s), None, ExitCode::SUCCESS),
        Err(e) => (MigrationStatus::Error, None, Some(e), ExitCode::from(1)),
    };
    let report = MigrationReport {
        status,
        migration_state,
        error,
    };
    println!("{}", serde_json::to_string(&report).unwrap());
    code
}

async fn handle_host_msg(msg: HostMessage, state: &SharedState, out: &OutTx) -> bool {
    use HostMessage as H;
    use PluginMessage as P;
    match msg {
        H::Hello {
            request_id,
            plugin_id,
            plugin_config,
            ..
        } => {
            if let Ok(ms) = env_str("MOCK_PLUGIN_HELLO_SLEEP_MS").parse::<u64>() {
                tokio::time::sleep(Duration::from_millis(ms)).await;
            }
            let capabilities = resolve_capabilities(&plugin_config);
            let options = build_options(&plugin_config, &BTreeMap::new());
            let mut g = state.lock().unwrap();
            (g.capabilities, g.plugin_config) = (capabilities.clone(), plugin_config);
            let _ = out.send(P::Ready {
                request_id,
                plugin_id,
                capabilities,
                options,
            });
            maybe_report_initial_processes(&mut g, out);
        }
        H::Ping { sequence } => {
            if !state
                .lock()
                .unwrap()
                .flag("MOCK_PLUGIN_IGNORE_PING", "ignorePing")
            {
                let _ = out.send(P::Pong { sequence });
            }
        }
        H::Stop { request_id } => {
            let mut g = state.lock().unwrap();
            if g.flag("MOCK_PLUGIN_IGNORE_STOP", "ignoreStop") {
                return false;
            }
            for s in g.sessions.values_mut() {
                if let Some(a) = s.active_turn.take() {
                    let _ = a.cancel_tx.send(true);
                }
            }
            g.managed_processes.clear();
            let _ = out.send(P::Stopped { request_id });
            return true;
        }
        H::ProcessStop {
            request_id,
            process_id,
            ..
        } => {
            handle_process_stop(request_id, process_id, state, out);
        }
        H::SessionOptions {
            request_id,
            plugin_config,
            ..
        } => {
            let cfg = plugin_config.unwrap_or_else(|| state.lock().unwrap().plugin_config.clone());
            let _ = out.send(P::SessionOptionsResult {
                request_id,
                options: build_options(&cfg, &BTreeMap::new()),
                error: None,
            });
        }
        H::SessionOpen {
            request_id,
            session_id,
            mode,
            external_session_id,
            cwd,
            options,
            ..
        } => {
            let mut g = state.lock().unwrap();
            let ext = match mode {
                SessionOpenMode::New => Ok(format!("ext-{session_id}")),
                SessionOpenMode::Resume if !g.capabilities.resume => {
                    Err("resume capability is disabled".into())
                }
                SessionOpenMode::Resume => match external_session_id {
                    Some(id) if !id.trim().is_empty() && !id.starts_with("missing-") => Ok(id),
                    other => Err(format!("external session not found: {other:?}")),
                },
            };
            let reply = match ext {
                Err(e) => P::SessionOpened {
                    request_id,
                    session_id,
                    external_session_id: None,
                    applied_options: BTreeMap::new(),
                    options: Vec::new(),
                    error: Some(e),
                },
                Ok(ext_id) => {
                    let mut applied: BTreeMap<String, Value> = serde_json::from_value(json!({
                        "model": "mock-pro", "effort": "medium", "mode": "code", "temperature": "0.2"
                    }))
                    .unwrap();
                    applied.extend(options);
                    let opts = build_options(&g.plugin_config, &applied);
                    g.sessions.insert(
                        session_id.clone(),
                        MockSession {
                            external_session_id: ext_id.clone(),
                            applied_options: applied.clone(),
                            turn_counter: 0,
                            active_turn: None,
                        },
                    );
                    maybe_register_session_process(&mut g, &session_id, &cwd, out);
                    P::SessionOpened {
                        request_id,
                        session_id,
                        external_session_id: Some(ext_id),
                        applied_options: applied,
                        options: opts,
                        error: None,
                    }
                }
            };
            let _ = out.send(reply);
        }
        H::SessionUpdate {
            request_id,
            session_id,
            options,
            ..
        } => {
            let mut g = state.lock().unwrap();
            if g.flag(
                "MOCK_PLUGIN_LEGACY_NO_SESSION_UPDATE",
                "legacyNoSessionUpdate",
            ) {
                let _ = out.send(P::Error {
                    request_id: Some(request_id),
                    session_id: Some(session_id),
                    code: "unknown_message".into(),
                    message: "unknown message type 'session_update'".into(),
                });
                return false;
            }
            let reply = match validate_mock_session_update(&options) {
                Err(reason) => P::SessionUpdated {
                    request_id,
                    session_id,
                    applied_options: BTreeMap::new(),
                    options: Vec::new(),
                    error: Some(reason),
                },
                Ok(()) => {
                    let cfg = g.plugin_config.clone();
                    match g.sessions.get_mut(&session_id) {
                        None => P::SessionUpdated {
                            request_id,
                            session_id,
                            applied_options: BTreeMap::new(),
                            options: Vec::new(),
                            error: Some("session not found".into()),
                        },
                        Some(session) => {
                            session.applied_options.extend(options.clone());
                            let descriptors = build_options(&cfg, &session.applied_options);
                            P::SessionUpdated {
                                request_id,
                                session_id,
                                applied_options: options,
                                options: descriptors,
                                error: None,
                            }
                        }
                    }
                }
            };
            let _ = out.send(reply);
        }
        H::SessionClose {
            request_id,
            session_id,
            ..
        } => {
            let mut g = state.lock().unwrap();
            if let Some(mut s) = g.sessions.remove(&session_id)
                && let Some(a) = s.active_turn.take()
            {
                let _ = a.cancel_tx.send(true);
            }
            remove_session_process(&mut g, &session_id, out);
            let _ = out.send(P::SessionClosed {
                request_id,
                session_id,
                error: None,
            });
        }
        H::Prompt {
            request_id,
            session_id,
            turn,
            blocks,
        } => {
            let (cancel_tx, mut cancel_rx) = watch::channel(false);
            let (steer_tx, mut steer_rx) = mpsc::unbounded_channel();
            let (cfg, steer_out) = {
                let mut g = state.lock().unwrap();
                let (cfg, steer_out) = (g.plugin_config.clone(), g.steer_outcome());
                let s = g
                    .sessions
                    .entry(session_id.clone())
                    .or_insert_with(|| MockSession {
                        external_session_id: format!("ext-{session_id}"),
                        applied_options: BTreeMap::new(),
                        turn_counter: 0,
                        active_turn: None,
                    });
                s.turn_counter += 1;
                eprintln!(
                    "mock_agent_plugin ext={} turn={} cnt={} opts={}",
                    s.external_session_id,
                    turn,
                    s.turn_counter,
                    s.applied_options.len()
                );
                s.active_turn = Some(ActiveTurn {
                    turn,
                    cancel_tx,
                    steer_tx,
                });
                (cfg, steer_out)
            };
            let ctx = TurnCtx {
                state: Arc::clone(state),
                out: out.clone(),
                req_id: request_id,
                sid: session_id,
                turn,
                cfg,
                steer_out,
            };
            tokio::spawn(async move {
                if ctx
                    .run(&blocks, &mut steer_rx, &mut cancel_rx)
                    .await
                    .is_err()
                {
                    ctx.finish("cancelled", None, None);
                }
                if let Some(s) = ctx.state.lock().unwrap().sessions.get_mut(&ctx.sid)
                    && s.active_turn.as_ref().is_some_and(|t| t.turn == ctx.turn)
                {
                    s.active_turn = None;
                }
            });
        }
        H::Steer {
            request_id,
            session_id,
            turn,
            blocks,
        } => {
            let g = state.lock().unwrap();
            if let Some(a) = g
                .sessions
                .get(&session_id)
                .and_then(|s| s.active_turn.as_ref())
                && a.steer_tx.send((request_id.clone(), blocks)).is_ok()
            {
                return false;
            }
            let outcome = g.steer_outcome().unwrap_or_else(|| "queued".into());
            let _ = out.send(P::SteerAck {
                request_id,
                session_id,
                turn,
                outcome,
                reason: Some("no active turn".into()),
            });
        }
        H::Cancel { session_id, .. } => {
            if let Some(a) = state
                .lock()
                .unwrap()
                .sessions
                .get(&session_id)
                .and_then(|s| s.active_turn.as_ref())
            {
                let _ = a.cancel_tx.send(true);
            }
        }
        H::PermissionResponse {
            request_id,
            allow,
            option_id,
            reason,
            ..
        } => {
            if let Some(tx) = state.lock().unwrap().perm_waiters.remove(&request_id) {
                let _ = tx.send((allow, option_id, reason));
            }
        }
        H::ElicitationResponse {
            request_id,
            status,
            answers,
            ..
        } => {
            if let Some(tx) = state.lock().unwrap().elic_waiters.remove(&request_id) {
                let _ = tx.send((status, answers));
            }
        }
    }
    false
}

struct TurnCtx {
    state: SharedState,
    out: OutTx,
    req_id: String,
    sid: String,
    turn: u64,
    cfg: BTreeMap<String, Value>,
    steer_out: Option<String>,
}

impl TurnCtx {
    fn emit(&self, body: WireEventBody) {
        let _ = self.out.send(PluginMessage::Event {
            session_id: self.sid.clone(),
            turn: Some(self.turn),
            body,
            raw: None,
        });
    }

    fn finish(&self, stop_reason: &str, usage: Option<WireUsage>, error: Option<String>) {
        let _ = self.out.send(PluginMessage::TurnCompleted {
            request_id: Some(self.req_id.clone()),
            session_id: self.sid.clone(),
            turn: self.turn,
            stop_reason: stop_reason.into(),
            usage,
            error,
        });
    }

    async fn ask_host<T>(
        &self,
        req_id: String,
        msg: PluginMessage,
        map: impl Fn(&mut MockState) -> &mut HashMap<String, oneshot::Sender<T>>,
        cancel_rx: &mut watch::Receiver<bool>,
    ) -> Result<Option<T>, ()> {
        let (tx, rx) = oneshot::channel();
        map(&mut self.state.lock().unwrap()).insert(req_id.clone(), tx);
        let _ = self.out.send(msg);
        tokio::select! {
            res = rx => Ok(res.ok()),
            _ = wait_cancelled(cancel_rx) => {
                map(&mut self.state.lock().unwrap()).remove(&req_id);
                Err(())
            }
        }
    }

    async fn run(
        &self,
        blocks: &[WireContentBlock],
        steer_rx: &mut mpsc::UnboundedReceiver<(String, Vec<WireContentBlock>)>,
        cancel_rx: &mut watch::Receiver<bool>,
    ) -> Result<(), ()> {
        let (text, img_cnt, img_mimes, img_bytes, res_uris) = summarize_blocks(blocks);
        if text.contains("CRASH") {
            std::process::exit(42);
        }
        let tid = format!("tool-{}-{}", self.sid, self.turn);
        let preamble: Vec<WireEventBody> = serde_json::from_value(json!([
            {"kind": "thought_delta", "text": format!("mock thinking turn {}", self.turn)},
            {"kind": "plan_updated", "entries": [{"content": format!("Process turn {}", self.turn), "status": "in_progress", "priority": "medium"}]},
            {"kind": "tool_started", "id": tid, "title": "Mock Inspect", "toolKind": "read", "input": {"turn": self.turn}},
            {"kind": "tool_output", "id": tid, "stream": "stdout", "delta": "mock tool chunk\n"},
            {"kind": "tool_completed", "id": tid, "status": "completed", "output": "ok"}
        ])).unwrap();
        for ev in preamble {
            self.emit(ev);
        }
        if text.contains("FAIL_TURN") {
            self.finish("end_turn", None, Some("injected mock turn failure".into()));
            return Ok(());
        }

        let mut parts = vec![format!("echo: {text}")];
        if img_cnt > 0 {
            parts.push(format!(
                "images={img_cnt} mimes={} bytes={img_bytes}",
                img_mimes.join(",")
            ));
        }
        if !res_uris.is_empty() {
            parts.push(format!("resources={}", res_uris.join(",")));
        }
        if self.cfg.get("echoConfig").and_then(Value::as_bool) == Some(true)
            && let Ok(c) = serde_json::to_string(&self.cfg)
        {
            parts.push(format!("config={c}"));
        }
        if text.contains("ECHO_OPTIONS") {
            let opts = self
                .state
                .lock()
                .unwrap()
                .sessions
                .get(&self.sid)
                .map(|s| s.applied_options.clone())
                .unwrap_or_default();
            if let Ok(encoded) = serde_json::to_string(&opts) {
                parts.push(format!("options={encoded}"));
            }
        }
        if text.contains("ASK_PERMISSION") {
            let kind = if text.contains("READ_ONLY") {
                "read"
            } else {
                "execute"
            };
            let req_id = format!("perm-{}-{}", self.sid, self.turn);
            let options: Vec<WirePermissionOption> = serde_json::from_value(json!([
                {"id": "allow_once", "name": "Allow once", "kind": "allow_once"},
                {"id": "allow_always", "name": "Allow always", "kind": "allow_always"},
                {"id": "reject_once", "name": "Reject once", "kind": "reject_once"}
            ]))
            .unwrap();
            let msg = PluginMessage::PermissionRequest {
                request_id: req_id.clone(),
                session_id: self.sid.clone(),
                tool_call_id: Some(format!("call-{}", self.turn)),
                title: format!("Allow mock {kind} action?"),
                kind: Some(kind.into()),
                input: Some(json!({ "kind": kind })),
                options,
            };
            let note = match self
                .ask_host(req_id, msg, |g| &mut g.perm_waiters, cancel_rx)
                .await?
            {
                Some((true, opt, _)) => format!(
                    "permission=allowed(option={})",
                    opt.unwrap_or_else(|| "default".into())
                ),
                Some((false, _, r)) => format!(
                    "permission=denied(reason={})",
                    r.unwrap_or_else(|| "rejected".into())
                ),
                None => "permission=denied(closed)".into(),
            };
            parts.push(note);
        }
        if text.contains("ASK_FORM") {
            let req_id = format!("elic-{}-{}", self.sid, self.turn);
            let fields: Vec<WireElicitationField> = serde_json::from_value(json!([
                {"id": "project_name", "label": "Project Name", "kind": "text", "required": true},
                {"id": "env", "label": "Environment", "kind": "select", "required": true, "defaultValue": "dev",
                 "options": [{"value": "dev", "label": "Development"}, {"value": "prod", "label": "Production"}]},
                {"id": "confirm", "label": "Confirm", "kind": "boolean", "required": false, "defaultValue": true}
            ])).unwrap();
            let msg = PluginMessage::ElicitationRequest {
                request_id: req_id.clone(),
                session_id: self.sid.clone(),
                title: "Provide deployment details".into(),
                description: Some("Fill in mock form parameters".into()),
                fields,
            };
            let note = match self
                .ask_host(req_id, msg, |g| &mut g.elic_waiters, cancel_rx)
                .await?
            {
                Some((st, ans)) if st == "submitted" => format!(
                    "form=submitted:{}",
                    serde_json::to_string(&ans).unwrap_or_default()
                ),
                _ => "form=cancelled".into(),
            };
            parts.push(note);
        }
        if text.contains("SLOW_STEER") {
            self.emit(WireEventBody::MessageDelta {
                text: "slow-start:".into(),
            });
            for _ in 0..SLOW_STEER_TICKS {
                tokio::select! {
                    _ = wait_cancelled(cancel_rx) => return Err(()),
                    Some((req_id, b)) = steer_rx.recv() => {
                        let outcome = self.steer_out.clone().unwrap_or_else(|| "injected".into());
                        let steered = summarize_blocks(&b).0;
                        let _ = self.out.send(PluginMessage::SteerAck {
                            request_id: req_id, session_id: self.sid.clone(), turn: self.turn,
                            outcome: outcome.clone(), reason: None,
                        });
                        parts.push(format!("steered({outcome}):{steered}"));
                        break;
                    }
                    _ = tokio::time::sleep(Duration::from_millis(SLOW_STEER_TICK_MS)) => {}
                }
            }
        }
        self.emit(WireEventBody::MessageDelta {
            text: parts.join(" | "),
        });

        let usage: WireUsage = serde_json::from_value(json!({
            "inputTokens": 12, "outputTokens": 8, "cachedInputTokens": 2,
            "totalTokens": 20, "contextUsed": 20, "contextSize": 128000, "costUsd": 0.001
        }))
        .unwrap();
        self.emit(WireEventBody::UsageUpdated {
            usage: usage.clone(),
        });
        self.finish("end_turn", Some(usage), None);
        Ok(())
    }
}

async fn wait_cancelled(rx: &mut watch::Receiver<bool>) {
    while !*rx.borrow() {
        if rx.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

fn summarize_blocks(
    blocks: &[WireContentBlock],
) -> (String, usize, Vec<String>, usize, Vec<String>) {
    let (mut texts, mut mimes, mut uris, mut cnt, mut bytes) =
        (Vec::new(), Vec::new(), Vec::new(), 0, 0);
    for b in blocks {
        match b {
            WireContentBlock::Text { text } => texts.push(text.as_str()),
            WireContentBlock::Image {
                mime_type,
                data_base64,
                ..
            } => {
                cnt += 1;
                mimes.push(mime_type.clone());
                bytes += BASE64
                    .decode(data_base64)
                    .map(|r| r.len())
                    .unwrap_or(data_base64.len());
            }
            WireContentBlock::Resource { uri, .. } => uris.push(uri.clone()),
        }
    }
    (texts.join("\n"), cnt, mimes, bytes, uris)
}

fn resolve_capabilities(cfg: &BTreeMap<String, Value>) -> PluginCapabilities {
    let mut base = json!({
        "resume": true, "multimodalImage": true, "steering": true, "elicitation": true,
        "configOptions": true, "commands": true, "plan": true, "usage": true
    });
    for src in cfg
        .get("capabilities")
        .into_iter()
        .cloned()
        .chain(serde_json::from_str::<Value>(&env_str("MOCK_PLUGIN_CAPS_JSON")).ok())
    {
        if let (Some(d), Some(s)) = (base.as_object_mut(), src.as_object()) {
            for (k, v) in s {
                let key = match k.as_str() {
                    "multimodal_image" => "multimodalImage",
                    "config_options" => "configOptions",
                    o => o,
                };
                d.insert(key.into(), v.clone());
            }
        }
    }
    serde_json::from_value(base).unwrap_or_default()
}

fn validate_mock_session_update(options: &BTreeMap<String, Value>) -> Result<(), String> {
    for (key, value) in options {
        match key.as_str() {
            "sandbox" => {
                return Err("option 'sandbox' cannot be changed mid-session".into());
            }
            "model" => {
                if !matches!(value.as_str(), Some("mock-pro" | "mock-fast")) {
                    return Err(format!("invalid value {value} for option 'model'"));
                }
            }
            "effort" => {
                if !matches!(value.as_str(), Some("low" | "medium" | "high")) {
                    return Err(format!("invalid value {value} for option 'effort'"));
                }
            }
            "mode" => {
                if !matches!(value.as_str(), Some("code" | "plan")) {
                    return Err(format!("invalid value {value} for option 'mode'"));
                }
            }
            "temperature" => {
                if !value.is_string() && !value.is_number() {
                    return Err(format!("invalid value {value} for option 'temperature'"));
                }
            }
            other => {
                return Err(format!("unsupported session option '{other}'"));
            }
        }
    }
    Ok(())
}

fn build_options(
    cfg: &BTreeMap<String, Value>,
    applied: &BTreeMap<String, Value>,
) -> Vec<WireOptionDescriptor> {
    let mut opts: Vec<WireOptionDescriptor> = serde_json::from_value(json!([
        {"id": "model", "name": "Model", "category": "model", "optionType": "select", "defaultValue": "mock-pro",
         "choices": [{"value": "mock-pro", "label": "Mock Pro"}, {"value": "mock-fast", "label": "Mock Fast"}]},
        {"id": "effort", "name": "Reasoning Effort", "category": "effort", "optionType": "select", "defaultValue": "medium",
         "choices": [{"value": "low", "label": "Low"}, {"value": "medium", "label": "Medium"}, {"value": "high", "label": "High"}]},
        {"id": "mode", "name": "Mode", "category": "mode", "optionType": "select", "defaultValue": "code",
         "choices": [{"value": "code", "label": "Code"}, {"value": "plan", "label": "Plan"}]},
        {"id": "temperature", "name": "Temperature", "description": "Custom mock sampling temperature",
         "category": "other", "optionType": "string", "defaultValue": "0.2"}
    ])).unwrap();
    for o in &mut opts {
        o.current_value = applied
            .get(&o.id)
            .or_else(|| cfg.get(&o.id))
            .cloned()
            .or_else(|| o.default_value.clone());
    }
    opts
}

fn env_str(key: &str) -> String {
    std::env::var(key).unwrap_or_default().trim().to_string()
}
fn env_flag(key: &str) -> bool {
    matches!(env_str(key).as_str(), "1" | "true" | "TRUE")
}

fn spawn_sleep_worker() -> Option<std::process::Child> {
    let exe = std::env::current_exe().ok()?;
    std::process::Command::new(exe)
        .arg("--sleep-worker")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()
}

fn emit_processes_updated(g: &MockState, out: &OutTx) {
    let processes = g
        .managed_processes
        .values()
        .map(|entry| entry.info.clone())
        .collect();
    let _ = out.send(PluginMessage::ProcessesUpdated { processes });
}

fn maybe_report_initial_processes(g: &mut MockState, out: &OutTx) {
    if !g.flag("MOCK_PLUGIN_REPORT_PROCESSES", "reportProcesses") {
        return;
    }
    if g.flag("MOCK_PLUGIN_REPORT_SHARED_PROCESS", "reportSharedProcess") {
        let child = spawn_sleep_worker();
        let pid = child.as_ref().map(std::process::Child::id);
        g.managed_processes.insert(
            "proc-shared".into(),
            ManagedMockProcess {
                info: WireManagedProcess {
                    process_id: "proc-shared".into(),
                    kind: WireManagedProcessKind::Shared,
                    pid,
                    command: "mock-shared-agent --acp".into(),
                    cwd: None,
                    session_ids: Vec::new(),
                    started_at: now_rfc3339(),
                },
                child,
            },
        );
    }
    if g.flag(
        "MOCK_PLUGIN_REPORT_SAME_PID_PROCESS",
        "reportSamePidProcess",
    ) {
        g.managed_processes.insert(
            "proc-inprocess".into(),
            ManagedMockProcess {
                info: WireManagedProcess {
                    process_id: "proc-inprocess".into(),
                    kind: WireManagedProcessKind::Shared,
                    pid: Some(std::process::id()),
                    command: "mock-inprocess-worker".into(),
                    cwd: None,
                    session_ids: Vec::new(),
                    started_at: now_rfc3339(),
                },
                child: None,
            },
        );
    }
    if !g.managed_processes.is_empty() {
        emit_processes_updated(g, out);
    }
}

fn maybe_register_session_process(g: &mut MockState, session_id: &str, cwd: &str, out: &OutTx) {
    if !g.flag("MOCK_PLUGIN_REPORT_PROCESSES", "reportProcesses") {
        return;
    }
    if let Some(shared) = g.managed_processes.get_mut("proc-shared")
        && !shared.info.session_ids.iter().any(|id| id == session_id)
    {
        shared.info.session_ids.push(session_id.to_string());
    }
    let proc_id = format!("proc-{session_id}");
    let child = spawn_sleep_worker();
    let pid = child.as_ref().map(std::process::Child::id);
    g.managed_processes.insert(
        proc_id.clone(),
        ManagedMockProcess {
            info: WireManagedProcess {
                process_id: proc_id,
                kind: WireManagedProcessKind::Session,
                pid,
                command: format!("mock-agent-worker --session {session_id}"),
                cwd: Some(cwd.to_string()),
                session_ids: vec![session_id.to_string()],
                started_at: now_rfc3339(),
            },
            child,
        },
    );
    emit_processes_updated(g, out);
}

fn remove_session_process(g: &mut MockState, session_id: &str, out: &OutTx) {
    let proc_id = format!("proc-{session_id}");
    let mut changed = g.managed_processes.remove(&proc_id).is_some();
    for entry in g.managed_processes.values_mut() {
        let before = entry.info.session_ids.len();
        entry.info.session_ids.retain(|id| id != session_id);
        if entry.info.session_ids.len() != before {
            changed = true;
        }
    }
    if changed {
        emit_processes_updated(g, out);
    }
}

fn handle_process_stop(request_id: String, process_id: String, state: &SharedState, out: &OutTx) {
    let mut g = state.lock().unwrap();
    if g.managed_processes.remove(&process_id).is_some() {
        emit_processes_updated(&g, out);
        let _ = out.send(PluginMessage::ProcessStopped {
            request_id,
            process_id,
            stopped: true,
            error: None,
        });
    } else {
        let _ = out.send(PluginMessage::ProcessStopped {
            request_id,
            process_id: process_id.clone(),
            stopped: false,
            error: Some(format!("managed process '{process_id}' not found")),
        });
    }
}
