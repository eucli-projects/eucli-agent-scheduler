use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, RwLock};
use std::time::Duration;

use serde_json::Value;
use thiserror::Error;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{Notify, mpsc, oneshot, watch};
use uuid::Uuid;

use crate::event::now_rfc3339;
use crate::plugin::manifest::PluginCapabilities;
use crate::plugin::protocol::{
    HostEnvelope, HostMessage, PluginMessage, SessionOpenMode, WireContentBlock,
    WireManagedProcess, WireOptionDescriptor, decode_plugin_line, encode_host_line,
};

pub use super::process_ops::{
    DEFAULT_MIGRATION_TIMEOUT, probe_plugin_binary, run_plugin_migration,
    run_plugin_migration_with_env,
};
use super::process_ops::{spawn_command, trim_tail_utf8};

pub const DEFAULT_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);
pub const DEFAULT_CONTROL_RPC_TIMEOUT: Duration = Duration::from_secs(15);

const STDERR_RING_CAPACITY: usize = 64;
const MAX_STDERR_LINE_BYTES: usize = 1024;
const STDOUT_DRAIN_AFTER_EXIT_TIMEOUT: Duration = Duration::from_millis(250);

type ProcResult<T> = Result<T, PluginProcessError>;

#[derive(Debug, Error)]
pub enum PluginProcessError {
    #[error("failed to spawn plugin binary {}: {source}", binary.display())]
    SpawnFailed {
        binary: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("plugin '{plugin_id}' handshake timed out after {timeout:?}; stderr: {stderr}")]
    HandshakeTimeout {
        plugin_id: String,
        timeout: Duration,
        stderr: String,
    },
    #[error("plugin migration timed out after {timeout:?} for {}; stderr: {stderr}", binary.display())]
    MigrationTimeout {
        binary: PathBuf,
        timeout: Duration,
        stderr: String,
    },
    #[error("plugin migration failed for {} (exit={exit_code:?}): {reason}; stderr: {stderr}", binary.display())]
    MigrationFailed {
        binary: PathBuf,
        exit_code: Option<i32>,
        reason: String,
        stderr: String,
    },
    #[error("plugin '{plugin_id}' control RPC '{operation}' timed out after {timeout:?}")]
    RpcTimeout {
        plugin_id: String,
        operation: &'static str,
        timeout: Duration,
    },
    #[error("plugin '{plugin_id}' protocol error: {message}")]
    Protocol { plugin_id: String, message: String },
    #[error("plugin '{plugin_id}' returned error ({code}): {message}")]
    RemoteError {
        plugin_id: String,
        code: String,
        message: String,
    },
    #[error("plugin '{plugin_id}' process is not running: {reason}; stderr: {stderr}")]
    ProcessClosed {
        plugin_id: String,
        reason: String,
        stderr: String,
    },
    #[error("plugin '{plugin_id}' I/O error: {source}")]
    Io {
        plugin_id: String,
        #[source]
        source: std::io::Error,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct PluginReadyInfo {
    pub plugin_id: String,
    pub capabilities: PluginCapabilities,
    pub options: Vec<WireOptionDescriptor>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessExitInfo {
    pub exit_code: Option<i32>,
    pub clean_stop: bool,
    pub reason: String,
}

#[derive(Debug, Clone)]
pub struct PluginProcessConfig {
    pub plugin_id: String,
    pub binary: PathBuf,
    pub data_directory: PathBuf,
    pub host_version: String,
    pub plugin_config: BTreeMap<String, Value>,
    pub extra_env: BTreeMap<String, String>,
    pub handshake_timeout: Duration,
    pub control_rpc_timeout: Duration,
    pub heartbeat_interval: Duration,
    pub heartbeat_timeout: Duration,
}

#[derive(Debug, Clone)]
pub struct SessionOpenParams {
    pub session_id: String,
    pub mode: SessionOpenMode,
    pub external_session_id: Option<String>,
    pub cwd: String,
    pub options: BTreeMap<String, Value>,
    pub env: BTreeMap<String, String>,
    pub permission_policy: String,
    pub plugin_config: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SessionOpenedInfo {
    pub session_id: String,
    pub external_session_id: Option<String>,
    pub applied_options: BTreeMap<String, Value>,
    pub options: Vec<WireOptionDescriptor>,
}

#[derive(Debug, Clone)]
pub struct SessionUpdateParams {
    pub session_id: String,
    pub options: BTreeMap<String, Value>,
    pub permission_policy: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SessionUpdatedOutcome {
    pub session_id: String,
    pub applied_options: BTreeMap<String, Value>,
    pub options: Vec<WireOptionDescriptor>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SteerAckInfo {
    pub turn: u64,
    pub outcome: String,
    pub reason: Option<String>,
}

#[derive(Default)]
struct ProcessState {
    closed_reason: Option<String>,
    stderr_ring: VecDeque<String>,
    pending_rpcs: HashMap<String, oneshot::Sender<PluginMessage>>,
    pending_pongs: HashMap<u64, oneshot::Sender<()>>,
    session_channels: HashMap<String, mpsc::UnboundedSender<PluginMessage>>,
    kill_tx: Option<oneshot::Sender<()>>,
}

impl ProcessState {
    fn stderr_tail(&self) -> String {
        if self.stderr_ring.is_empty() {
            "<empty>".into()
        } else {
            self.stderr_ring
                .iter()
                .cloned()
                .collect::<Vec<_>>()
                .join("\n")
        }
    }
}

struct ProcessInner {
    plugin_id: String,
    pid: Option<u32>,
    started_at: String,
    control_rpc_timeout: Duration,
    alive: AtomicBool,
    graceful_stop_ack: AtomicBool,
    state: Mutex<ProcessState>,
    reported_processes: RwLock<Vec<WireManagedProcess>>,
    write_tx: mpsc::UnboundedSender<HostMessage>,
    shutdown_notify: Notify,
    exit_rx: watch::Receiver<Option<ProcessExitInfo>>,
}

impl ProcessInner {
    fn lock(&self) -> MutexGuard<'_, ProcessState> {
        self.state.lock().unwrap()
    }

    fn mark_dead(&self, reason: String) {
        self.alive.store(false, Ordering::SeqCst);
        {
            let mut s = self.lock();
            s.closed_reason.get_or_insert(reason);
            s.pending_rpcs.clear();
            s.pending_pongs.clear();
            s.session_channels.clear();
        }
        if let Ok(mut procs) = self.reported_processes.write() {
            procs.clear();
        }
        self.shutdown_notify.notify_waiters();
    }

    fn trigger_kill(&self) {
        if let Some(tx) = self.lock().kill_tx.take() {
            let _ = tx.send(());
        }
    }

    fn closed_err(&self, fallback: &str) -> PluginProcessError {
        let s = self.lock();
        PluginProcessError::ProcessClosed {
            plugin_id: self.plugin_id.clone(),
            reason: s.closed_reason.clone().unwrap_or_else(|| fallback.into()),
            stderr: s.stderr_tail(),
        }
    }

    fn check_err(&self, code: &str, err: Option<String>) -> ProcResult<()> {
        err.map_or(Ok(()), |message| {
            Err(PluginProcessError::RemoteError {
                plugin_id: self.plugin_id.clone(),
                code: code.into(),
                message,
            })
        })
    }

    fn unexpected(&self, expected: &str, actual: PluginMessage) -> PluginProcessError {
        match actual {
            PluginMessage::Error { code, message, .. } => PluginProcessError::RemoteError {
                plugin_id: self.plugin_id.clone(),
                code,
                message,
            },
            other => PluginProcessError::Protocol {
                plugin_id: self.plugin_id.clone(),
                message: format!("expected '{expected}', got {other:?}"),
            },
        }
    }

    async fn send_rpc(
        &self,
        op: &'static str,
        req_id: String,
        msg: HostMessage,
        timeout: Duration,
    ) -> ProcResult<PluginMessage> {
        let rx = {
            let mut s = self.lock();
            if !self.alive.load(Ordering::SeqCst) {
                drop(s);
                return Err(self.closed_err("process already closed"));
            }
            let (tx, rx) = oneshot::channel();
            s.pending_rpcs.insert(req_id.clone(), tx);
            rx
        };
        if self.write_tx.send(msg).is_err() {
            self.lock().pending_rpcs.remove(&req_id);
            return Err(self.closed_err("plugin stdin channel closed"));
        }
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(reply)) => Ok(reply),
            Ok(Err(_)) => Err(self.closed_err("plugin process closed before replying")),
            Err(_) => {
                self.lock().pending_rpcs.remove(&req_id);
                Err(PluginProcessError::RpcTimeout {
                    plugin_id: self.plugin_id.clone(),
                    operation: op,
                    timeout,
                })
            }
        }
    }
}

impl Drop for ProcessInner {
    fn drop(&mut self) {
        self.shutdown_notify.notify_waiters();
        self.trigger_kill();
    }
}

#[derive(Clone)]
pub struct PluginProcessHandle {
    inner: Arc<ProcessInner>,
    ready_info: Arc<PluginReadyInfo>,
}

impl PluginProcessHandle {
    pub async fn spawn(cfg: PluginProcessConfig) -> ProcResult<Self> {
        use PluginProcessError::*;
        tokio::fs::create_dir_all(&cfg.data_directory)
            .await
            .map_err(|source| Io {
                plugin_id: cfg.plugin_id.clone(),
                source,
            })?;
        let mut cmd = Command::new(&cfg.binary);
        cmd.envs(&cfg.extra_env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let child = spawn_command(&mut cmd)
            .await
            .map_err(|source| SpawnFailed {
                binary: cfg.binary.clone(),
                source,
            })?;
        let ((write_tx, write_rx), (kill_tx, kill_rx), (exit_tx, exit_rx)) = (
            mpsc::unbounded_channel(),
            oneshot::channel(),
            watch::channel(None),
        );
        let inner = Arc::new(ProcessInner {
            plugin_id: cfg.plugin_id.clone(),
            pid: child.id(),
            started_at: now_rfc3339(),
            control_rpc_timeout: cfg.control_rpc_timeout,
            alive: AtomicBool::new(true),
            graceful_stop_ack: AtomicBool::new(false),
            state: Mutex::new(ProcessState {
                kill_tx: Some(kill_tx),
                ..ProcessState::default()
            }),
            reported_processes: RwLock::new(Vec::new()),
            write_tx,
            shutdown_notify: Notify::new(),
            exit_rx,
        });
        spawn_tasks(Arc::clone(&inner), child, write_rx, kill_rx, exit_tx);

        let id = next_req_id("hello");
        let hello = HostMessage::Hello {
            request_id: id.clone(),
            plugin_id: cfg.plugin_id.clone(),
            host_version: cfg.host_version,
            data_directory: cfg.data_directory.to_string_lossy().into_owned(),
            plugin_config: cfg.plugin_config,
        };
        let ready = match inner
            .send_rpc("hello", id, hello, cfg.handshake_timeout)
            .await
        {
            Ok(PluginMessage::Ready {
                plugin_id,
                capabilities,
                options,
                ..
            }) if plugin_id == cfg.plugin_id => PluginReadyInfo {
                plugin_id,
                capabilities,
                options,
            },
            res => {
                let err = match res {
                    Ok(PluginMessage::Ready { plugin_id, .. }) => Protocol {
                        plugin_id: cfg.plugin_id,
                        message: format!("ready pluginId mismatch: got '{plugin_id}'"),
                    },
                    Ok(m) => inner.unexpected("ready", m),
                    Err(RpcTimeout { timeout, .. }) => HandshakeTimeout {
                        plugin_id: cfg.plugin_id,
                        timeout,
                        stderr: inner.lock().stderr_tail(),
                    },
                    Err(e) => e,
                };
                inner.mark_dead(err.to_string());
                inner.trigger_kill();
                return Err(err);
            }
        };
        if !cfg.heartbeat_interval.is_zero() {
            spawn_heartbeat(
                Arc::clone(&inner),
                cfg.heartbeat_interval,
                cfg.heartbeat_timeout,
            );
        }
        Ok(Self {
            inner,
            ready_info: Arc::new(ready),
        })
    }

    pub fn plugin_id(&self) -> &str {
        &self.inner.plugin_id
    }
    pub fn pid(&self) -> Option<u32> {
        self.inner.pid
    }
    pub fn started_at(&self) -> &str {
        &self.inner.started_at
    }
    pub fn reported_processes(&self) -> Vec<WireManagedProcess> {
        if !self.is_alive() {
            return Vec::new();
        }
        self.inner
            .reported_processes
            .read()
            .map(|guard| guard.clone())
            .unwrap_or_default()
    }
    pub fn is_alive(&self) -> bool {
        self.inner.alive.load(Ordering::SeqCst)
    }
    pub fn ready_info(&self) -> &PluginReadyInfo {
        &self.ready_info
    }
    pub fn stderr_tail(&self) -> String {
        self.inner.lock().stderr_tail()
    }
    pub fn closed_reason(&self) -> Option<String> {
        self.inner.lock().closed_reason.clone()
    }
    pub fn exit_info(&self) -> Option<ProcessExitInfo> {
        self.inner.exit_rx.borrow().clone()
    }

    pub fn register_session_channel(
        &self,
        sid: impl Into<String>,
    ) -> mpsc::UnboundedReceiver<PluginMessage> {
        let (tx, rx) = mpsc::unbounded_channel();
        if self.is_alive() {
            self.inner.lock().session_channels.insert(sid.into(), tx);
        }
        rx
    }

    pub fn unregister_session_channel(&self, sid: &str) {
        self.inner.lock().session_channels.remove(sid);
    }

    async fn rpc(
        &self,
        op: &'static str,
        id: String,
        msg: HostMessage,
    ) -> ProcResult<PluginMessage> {
        self.inner
            .send_rpc(op, id, msg, self.inner.control_rpc_timeout)
            .await
    }

    pub async fn request_options(
        &self,
        cwd: Option<String>,
        plugin_config: Option<BTreeMap<String, Value>>,
    ) -> ProcResult<Vec<WireOptionDescriptor>> {
        let id = next_req_id("opts");
        let msg = HostMessage::SessionOptions {
            request_id: id.clone(),
            cwd,
            plugin_config,
        };
        match self.rpc("session_options", id, msg).await? {
            PluginMessage::SessionOptionsResult { options, error, .. } => self
                .inner
                .check_err("session_options_failed", error)
                .map(|()| options),
            other => Err(self.inner.unexpected("session_options_result", other)),
        }
    }

    pub async fn open_session(&self, p: SessionOpenParams) -> ProcResult<SessionOpenedInfo> {
        let id = next_req_id("open");
        let msg = HostMessage::SessionOpen {
            request_id: id.clone(),
            session_id: p.session_id,
            mode: p.mode,
            external_session_id: p.external_session_id,
            cwd: p.cwd,
            options: p.options,
            env: p.env,
            permission_policy: p.permission_policy,
            plugin_config: p.plugin_config,
        };
        match self.rpc("session_open", id, msg).await? {
            PluginMessage::SessionOpened {
                session_id,
                external_session_id,
                applied_options,
                options,
                error,
                ..
            } => {
                self.inner.check_err("session_open_failed", error)?;
                Ok(SessionOpenedInfo {
                    session_id,
                    external_session_id,
                    applied_options,
                    options,
                })
            }
            other => Err(self.inner.unexpected("session_opened", other)),
        }
    }

    pub async fn update_session(
        &self,
        p: SessionUpdateParams,
    ) -> ProcResult<SessionUpdatedOutcome> {
        let id = next_req_id("update");
        let msg = HostMessage::SessionUpdate {
            request_id: id.clone(),
            session_id: p.session_id,
            options: p.options,
            permission_policy: p.permission_policy,
        };
        match self.rpc("session_update", id, msg).await? {
            PluginMessage::SessionUpdated {
                session_id,
                applied_options,
                options,
                error,
                ..
            } => {
                self.inner.check_err("session_update_failed", error)?;
                Ok(SessionUpdatedOutcome {
                    session_id,
                    applied_options,
                    options,
                })
            }
            other => Err(self.inner.unexpected("session_updated", other)),
        }
    }

    pub async fn close_session(&self, sid: &str, reason: &str) -> ProcResult<()> {
        let id = next_req_id("close");
        let msg = HostMessage::SessionClose {
            request_id: id.clone(),
            session_id: sid.into(),
            reason: reason.into(),
        };
        match self.rpc("session_close", id, msg).await? {
            PluginMessage::SessionClosed { error, .. } => {
                self.inner.check_err("session_close_failed", error)
            }
            other => Err(self.inner.unexpected("session_closed", other)),
        }
    }

    pub async fn stop_managed_process(&self, process_id: &str, reason: &str) -> ProcResult<bool> {
        let id = next_req_id("proc-stop");
        let msg = HostMessage::ProcessStop {
            request_id: id.clone(),
            process_id: process_id.into(),
            reason: reason.into(),
        };
        match self
            .inner
            .send_rpc("process_stop", id, msg, DEFAULT_CONTROL_RPC_TIMEOUT)
            .await?
        {
            PluginMessage::ProcessStopped { stopped, error, .. } => {
                self.inner.check_err("process_stop_failed", error)?;
                if stopped && let Ok(mut procs) = self.inner.reported_processes.write() {
                    procs.retain(|p| p.process_id != process_id);
                }
                Ok(stopped)
            }
            other => Err(self.inner.unexpected("process_stopped", other)),
        }
    }

    /// Sends a prompt turn with NO hardcoded total turn timeout (liveness via heartbeat).
    pub fn send_prompt(
        &self,
        sid: &str,
        turn: u64,
        blocks: Vec<WireContentBlock>,
    ) -> ProcResult<String> {
        let id = next_req_id("prompt");
        self.send_async(HostMessage::Prompt {
            request_id: id.clone(),
            session_id: sid.into(),
            turn,
            blocks,
        })?;
        Ok(id)
    }

    pub async fn send_steer(
        &self,
        sid: &str,
        turn: u64,
        blocks: Vec<WireContentBlock>,
    ) -> ProcResult<SteerAckInfo> {
        let id = next_req_id("steer");
        let msg = HostMessage::Steer {
            request_id: id.clone(),
            session_id: sid.into(),
            turn,
            blocks,
        };
        match self.rpc("steer", id, msg).await? {
            PluginMessage::SteerAck {
                turn,
                outcome,
                reason,
                ..
            } => Ok(SteerAckInfo {
                turn,
                outcome,
                reason,
            }),
            other => Err(self.inner.unexpected("steer_ack", other)),
        }
    }

    pub fn send_cancel(&self, sid: &str, target_request_id: Option<String>) -> ProcResult<()> {
        self.send_async(HostMessage::Cancel {
            request_id: Some(next_req_id("cancel")),
            session_id: sid.into(),
            target_request_id,
        })
    }

    pub fn send_permission_response(
        &self,
        req_id: &str,
        sid: &str,
        allow: bool,
        option_id: Option<String>,
        reason: Option<String>,
    ) -> ProcResult<()> {
        self.send_async(HostMessage::PermissionResponse {
            request_id: req_id.into(),
            session_id: sid.into(),
            allow,
            option_id,
            reason,
        })
    }

    pub fn send_elicitation_response(
        &self,
        req_id: &str,
        sid: &str,
        status: &str,
        answers: BTreeMap<String, Value>,
    ) -> ProcResult<()> {
        self.send_async(HostMessage::ElicitationResponse {
            request_id: req_id.into(),
            session_id: sid.into(),
            status: status.into(),
            answers,
        })
    }

    pub async fn stop_gracefully(&self, timeout: Duration) -> ProcResult<()> {
        self.inner.shutdown_notify.notify_waiters();
        let mut exit_rx = self.inner.exit_rx.clone();
        if exit_rx.borrow().is_some() {
            self.inner.alive.store(false, Ordering::SeqCst);
            return Ok(());
        }
        let id = next_req_id("stop");
        let (tx, rx) = oneshot::channel();
        self.inner.lock().pending_rpcs.insert(id.clone(), tx);
        let sent = self
            .inner
            .write_tx
            .send(HostMessage::Stop {
                request_id: id.clone(),
            })
            .is_ok();
        let graceful = sent
            && tokio::time::timeout(timeout, async {
                if let Ok(PluginMessage::Stopped { .. }) = rx.await {
                    self.inner.graceful_stop_ack.store(true, Ordering::SeqCst);
                }
                let _ = exit_rx.wait_for(Option::is_some).await;
            })
            .await
            .is_ok();
        if !graceful {
            {
                let mut s = self.inner.lock();
                s.pending_rpcs.remove(&id);
                if sent && s.closed_reason.is_none() {
                    tracing::warn!(plugin_id = %self.inner.plugin_id, pid = ?self.inner.pid, "stop timed out ({timeout:?}); force-killing");
                    s.closed_reason =
                        Some(format!("force-killed after stop timeout ({timeout:?})"));
                }
            }
            self.inner.trigger_kill();
            let _ = exit_rx.wait_for(Option::is_some).await;
        }
        self.inner.mark_dead("plugin stopped".into());
        Ok(())
    }

    fn send_async(&self, msg: HostMessage) -> ProcResult<()> {
        if !self.is_alive() {
            return Err(self.inner.closed_err("process already closed"));
        }
        self.inner
            .write_tx
            .send(msg)
            .map_err(|_| self.inner.closed_err("plugin stdin channel closed"))
    }
}

fn spawn_tasks(
    inner: Arc<ProcessInner>,
    mut child: Child,
    mut write_rx: mpsc::UnboundedReceiver<HostMessage>,
    mut kill_rx: oneshot::Receiver<()>,
    exit_tx: watch::Sender<Option<ProcessExitInfo>>,
) {
    let (mut stdin, stdout, stderr) = (
        child.stdin.take().unwrap(),
        child.stdout.take().unwrap(),
        child.stderr.take().unwrap(),
    );
    let (stdout_done_tx, mut stdout_done_rx) = oneshot::channel::<()>();
    let (ie, iw, ir) = (Arc::clone(&inner), Arc::clone(&inner), Arc::clone(&inner));
    tokio::spawn(async move {
        let mut lines = BufReader::new(stderr).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            tracing::debug!(plugin_id = %ie.plugin_id, stderr = %line, "plugin stderr");
            let mut s = ie.lock();
            if s.stderr_ring.len() >= STDERR_RING_CAPACITY {
                s.stderr_ring.pop_front();
            }
            s.stderr_ring
                .push_back(trim_tail_utf8(&line, MAX_STDERR_LINE_BYTES));
        }
    });
    tokio::spawn(async move {
        while let Some(msg) = write_rx.recv().await {
            if let Ok(enc) = encode_host_line(&HostEnvelope::new(msg))
                && let Err(e) = stdin
                    .write_all(enc.as_bytes())
                    .await
                    .and(stdin.flush().await)
            {
                iw.mark_dead(format!("plugin stdin error: {e}"));
                break;
            }
        }
    });
    tokio::spawn(async move {
        let mut lines = BufReader::new(stdout).lines();
        while let Ok(Some(l)) = lines.next_line().await {
            if l.trim().is_empty() {
                continue;
            }
            match decode_plugin_line(&l) {
                Ok(env) => dispatch_msg(&ir, env.message),
                Err(e) => {
                    ir.mark_dead(format!("invalid plugin NDJSON frame: {e}"));
                    ir.trigger_kill();
                    let _ = stdout_done_tx.send(());
                    return;
                }
            }
        }
        let _ = stdout_done_tx.send(());
        ir.mark_dead("plugin stdout closed".into());
    });
    tokio::spawn(async move {
        let status = tokio::select! {
            res = child.wait() => res,
            _ = &mut kill_rx => { let _ = child.kill().await; child.wait().await }
        };
        // Wait briefly for the stdout reader to drain any final frames (e.g. `stopped`)
        // buffered in the pipe before marking the process dead and recording `clean_stop`.
        let _ = tokio::time::timeout(STDOUT_DRAIN_AFTER_EXIT_TIMEOUT, &mut stdout_done_rx).await;
        let exit_code = status.as_ref().ok().and_then(|s| s.code());
        let clean_stop = inner.graceful_stop_ack.load(Ordering::SeqCst);
        let reason = status.map_or_else(
            |e| format!("wait failed: {e}"),
            |s| format!("plugin exited ({s})"),
        );
        inner.mark_dead(reason.clone());
        let _ = exit_tx.send(Some(ProcessExitInfo {
            exit_code,
            clean_stop,
            reason,
        }));
    });
}

fn dispatch_msg(inner: &ProcessInner, msg: PluginMessage) {
    use PluginMessage as P;
    if let P::ProcessesUpdated { processes } = msg {
        if let Ok(mut guard) = inner.reported_processes.write() {
            *guard = processes;
        }
        return;
    }
    let mut s = inner.lock();
    if let P::Pong { sequence } = &msg {
        if let Some(tx) = s.pending_pongs.remove(sequence) {
            let _ = tx.send(());
        }
        return;
    }
    let rpc_id = match &msg {
        P::Ready { request_id, .. }
        | P::Stopped { request_id }
        | P::SessionOptionsResult { request_id, .. }
        | P::SessionOpened { request_id, .. }
        | P::SessionUpdated { request_id, .. }
        | P::SessionClosed { request_id, .. }
        | P::ProcessStopped { request_id, .. }
        | P::SteerAck { request_id, .. } => Some(request_id.as_str()),
        P::Error { request_id, .. } => request_id.as_deref(),
        _ => None,
    };
    if let Some(id) = rpc_id
        && let Some(tx) = s.pending_rpcs.remove(id)
    {
        if matches!(&msg, P::Stopped { .. }) {
            inner.graceful_stop_ack.store(true, Ordering::SeqCst);
        }
        let _ = tx.send(msg);
        return;
    }
    let is_session_closed = matches!(&msg, P::SessionClosed { .. });
    let sid = match &msg {
        P::Event { session_id, .. }
        | P::TurnCompleted { session_id, .. }
        | P::PermissionRequest { session_id, .. }
        | P::ElicitationRequest { session_id, .. }
        | P::SessionClosed { session_id, .. } => Some(session_id.clone()),
        P::Error { session_id, .. } => session_id.clone(),
        _ => None,
    };
    if let Some(sid) = sid {
        if is_session_closed {
            if let Some(tx) = s.session_channels.remove(&sid) {
                let _ = tx.send(msg);
            }
        } else if let Some(tx) = s.session_channels.get(&sid)
            && tx.send(msg).is_err()
        {
            s.session_channels.remove(&sid);
        }
    }
}

fn spawn_heartbeat(inner: Arc<ProcessInner>, interval: Duration, timeout: Duration) {
    tokio::spawn(async move {
        let mut seq = 0u64;
        loop {
            tokio::select! {
                _ = inner.shutdown_notify.notified() => return,
                _ = tokio::time::sleep(interval) => {}
            }
            if !inner.alive.load(Ordering::SeqCst) {
                return;
            }
            seq += 1;
            let (tx, rx) = oneshot::channel();
            inner.lock().pending_pongs.insert(seq, tx);
            if inner
                .write_tx
                .send(HostMessage::Ping { sequence: seq })
                .is_err()
            {
                return;
            }
            tokio::select! {
                _ = inner.shutdown_notify.notified() => { inner.lock().pending_pongs.remove(&seq); return; }
                res = tokio::time::timeout(timeout, rx) => match res {
                    Ok(Ok(())) => {}
                    Ok(Err(_)) => return,
                    Err(_) => {
                        inner.lock().pending_pongs.remove(&seq);
                        let reason = format!("heartbeat ping #{seq} timed out after {timeout:?}");
                        tracing::warn!(plugin_id = %inner.plugin_id, pid = ?inner.pid, "{reason}");
                        inner.mark_dead(reason);
                        inner.trigger_kill();
                        return;
                    }
                }
            }
        }
    });
}

fn next_req_id(prefix: &str) -> String {
    format!("{prefix}-{}", Uuid::new_v4().simple())
}
