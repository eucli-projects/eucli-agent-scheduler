use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use chrono::{SecondsFormat, Utc};
use futures_util::stream::{FuturesUnordered, StreamExt};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;

use crate::driver::{
    AgentDriver, DriverCommand, DriverContentBlock, DriverError, DriverLaunchConfig,
    DriverSessionUpdateOutcome, DriverSignal, PermissionDecision,
};
use crate::event::{
    ElicitationField, ElicitationFieldKind, ElicitationFieldOption, ElicitationStatus, EventBody,
    OptionDescriptor, PendingElicitationInfo, PendingPermissionInfo, PermissionOption,
    PermissionPolicy, PlanEntry, SteerOutcome, StopReason, Usage, now_rfc3339,
};
use crate::plugin::host::{PluginHost, wire_option_to_domain};
use crate::plugin::manifest::PluginCapabilities;
use crate::plugin::process::{
    PluginProcessError, PluginProcessHandle, SessionOpenParams, SessionUpdateParams,
    SessionUpdatedOutcome,
};
use crate::plugin::protocol::{
    PluginMessage, SessionOpenMode, WireContentBlock, WireElicitationField, WireEventBody,
    WirePermissionOption, WireUsage,
};

type DriverResult<T> = Result<T, DriverError>;
type UpdateReply = oneshot::Sender<Result<DriverSessionUpdateOutcome, DriverError>>;
type PendingUpdateFuture = Pin<Box<dyn Future<Output = CompletedSessionUpdate> + Send>>;

struct CompletedSessionUpdate {
    requested_options_empty: bool,
    requested_policy: Option<PermissionPolicy>,
    prev_policy: Option<PermissionPolicy>,
    result: Result<SessionUpdatedOutcome, PluginProcessError>,
    reply: UpdateReply,
}

#[derive(Clone)]
pub struct PluginAgentDriver {
    host: PluginHost,
}

impl PluginAgentDriver {
    pub fn new(host: PluginHost) -> Self {
        Self { host }
    }
    pub fn host(&self) -> &PluginHost {
        &self.host
    }
}

impl AgentDriver for PluginAgentDriver {
    fn spawn(
        &self,
        cfg: DriverLaunchConfig,
        commands: mpsc::UnboundedReceiver<DriverCommand>,
        signals: mpsc::UnboundedSender<DriverSignal>,
    ) -> Pin<Box<dyn Future<Output = Result<(), DriverError>> + Send>> {
        let host = self.host.clone();
        Box::pin(async move { run_plugin_session(host, cfg, commands, signals).await })
    }
}

struct ChannelGuard(Arc<PluginProcessHandle>, String);
impl Drop for ChannelGuard {
    fn drop(&mut self) {
        self.0.unregister_session_channel(&self.1);
    }
}

struct SessionRuntime {
    cfg: DriverLaunchConfig,
    process: Arc<PluginProcessHandle>,
    capabilities: PluginCapabilities,
    signals: mpsc::UnboundedSender<DriverSignal>,
    active_turn: Option<u64>,
    active_prompt_req_id: Option<String>,
    pending_perms: HashMap<String, (Instant, Vec<WirePermissionOption>)>,
    pending_elics: HashMap<String, (Instant, PendingElicitationInfo)>,
}

async fn run_plugin_session(
    host: PluginHost,
    cfg: DriverLaunchConfig,
    mut commands: mpsc::UnboundedReceiver<DriverCommand>,
    signals: mpsc::UnboundedSender<DriverSignal>,
) -> DriverResult<()> {
    let (process, manifest, plugin_config) = host
        .ensure_process(&cfg.plugin_id)
        .await
        .map_err(|e| DriverError::SpawnFailed(e.to_string()))?;
    let (resident, stop_timeout) = (
        manifest.hosting.resident,
        Duration::from_millis(manifest.hosting.stop_timeout_ms),
    );
    let res = async {
        let capabilities = process.ready_info().capabilities.clone();
        if cfg.resume {
            if !capabilities.resume {
                return Err(DriverError::UnsupportedCapability(format!(
                    "plugin '{}' does not support session resume",
                    cfg.plugin_id
                )));
            }
            if cfg
                .external_session_id
                .as_deref()
                .is_none_or(|s| s.trim().is_empty())
            {
                return Err(DriverError::InvalidState(
                    "resume requires a non-empty external_session_id".into(),
                ));
            }
        }
        let mut plugin_rx = process.register_session_channel(cfg.session_id.clone());
        let _guard = ChannelGuard(Arc::clone(&process), cfg.session_id.clone());
        let mode = if cfg.resume {
            SessionOpenMode::Resume
        } else {
            SessionOpenMode::New
        };
        let opened = process
            .open_session(SessionOpenParams {
                session_id: cfg.session_id.clone(),
                mode,
                external_session_id: cfg.external_session_id.clone(),
                cwd: cfg.cwd.to_string_lossy().into_owned(),
                options: cfg.options.clone(),
                env: cfg.env.clone(),
                permission_policy: cfg.permission_policy.as_str().into(),
                plugin_config,
            })
            .await
            .map_err(|e| DriverError::Protocol(e.to_string()))?;
        let wire_opts = if opened.options.is_empty() {
            process.ready_info().options.clone()
        } else {
            opened.options
        };
        let _ = signals.send(DriverSignal::Ready {
            external_session_id: opened
                .external_session_id
                .or_else(|| cfg.external_session_id.clone()),
            pid: process.pid(),
            plugin_version: Some(manifest.version),
            options: wire_opts.into_iter().map(wire_option_to_domain).collect(),
        });

        let mut rt = SessionRuntime {
            cfg,
            process: Arc::clone(&process),
            capabilities,
            signals,
            active_turn: None,
            active_prompt_req_id: None,
            pending_perms: HashMap::new(),
            pending_elics: HashMap::new(),
        };
        let mut pending_updates: FuturesUnordered<PendingUpdateFuture> = FuturesUnordered::new();
        loop {
            let deadline = rt.next_deadline();
            tokio::select! {
                cmd = commands.recv() => match cmd {
                    None | Some(DriverCommand::Close) => {
                        if process.is_alive() {
                            let _ = process.close_session(&rt.cfg.session_id, "session closed").await;
                        }
                        rt.sig(DriverSignal::Exited { reason: "closed".into(), is_error: false });
                        return Ok(());
                    }
                    Some(c) => rt.handle_command(c, &mut pending_updates)?,
                },
                msg = plugin_rx.recv() => match msg {
                    None => {
                        let reason = process
                            .closed_reason()
                            .unwrap_or_else(|| "plugin process exited unexpectedly".into());
                        rt.sig(DriverSignal::Exited { reason: reason.clone(), is_error: true });
                        return Err(DriverError::Io(reason));
                    }
                    Some(PluginMessage::SessionClosed {
                        request_id, error, ..
                    }) => {
                        return rt.handle_unsolicited_session_closed(request_id, error);
                    }
                    Some(m) => rt.handle_plugin_msg(m),
                },
                Some(completed) = pending_updates.next(), if !pending_updates.is_empty() => {
                    rt.finish_session_update(completed);
                }
                _ = async {
                    match deadline {
                        Some(t) => tokio::time::sleep_until(t).await,
                        None => std::future::pending().await,
                    }
                } => rt.expire_pending(),
            }
        }
    }
    .await;
    if !resident {
        let _ = process.stop_gracefully(stop_timeout).await;
    }
    res
}

impl SessionRuntime {
    fn sig(&self, s: DriverSignal) {
        let _ = self.signals.send(s);
    }

    fn emit(&self, turn: Option<u64>, body: EventBody, raw: Option<Value>) {
        self.sig(DriverSignal::Event { turn, body, raw });
    }

    fn emit_turn_failed(&self, turn: u64, error: String) {
        self.emit(
            Some(turn),
            EventBody::TurnFailed {
                error,
                retryable: false,
            },
            None,
        );
        self.sig(DriverSignal::TurnCompleted { turn });
    }

    fn handle_unsolicited_session_closed(
        &mut self,
        request_id: String,
        error: Option<String>,
    ) -> DriverResult<()> {
        for (req_id, _) in self.pending_perms.drain() {
            let _ = self
                .signals
                .send(DriverSignal::PermissionResolved { request_id: req_id });
        }
        for (req_id, _) in self.pending_elics.drain() {
            let _ = self
                .signals
                .send(DriverSignal::ElicitationResolved { request_id: req_id });
        }
        let (reason, is_error) = match error {
            Some(err) => (err, true),
            None => (format!("underlying process stopped ({request_id})"), false),
        };
        if let Some(turn) = self.active_turn.take() {
            self.active_prompt_req_id = None;
            self.emit_turn_failed(turn, reason.clone());
        }
        self.sig(DriverSignal::Exited {
            reason: reason.clone(),
            is_error,
        });
        if is_error {
            Err(DriverError::Io(reason))
        } else {
            Ok(())
        }
    }

    fn next_deadline(&self) -> Option<Instant> {
        let p = self.pending_perms.values().map(|(d, _)| *d).min();
        let e = self.pending_elics.values().map(|(d, _)| *d).min();
        match (p, e) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    fn handle_command(
        &mut self,
        cmd: DriverCommand,
        pending_updates: &mut FuturesUnordered<PendingUpdateFuture>,
    ) -> DriverResult<()> {
        use DriverCommand as C;
        use DriverError as E;
        match cmd {
            C::Prompt { turn, blocks } => {
                if let Err(err) = check_multimodal(&self.cfg.plugin_id, &self.capabilities, &blocks)
                {
                    self.emit_turn_failed(turn, err.to_string());
                    return Ok(());
                }
                let wire = blocks.into_iter().map(convert_block).collect();
                match self.process.send_prompt(&self.cfg.session_id, turn, wire) {
                    Ok(req_id) => {
                        (self.active_turn, self.active_prompt_req_id) = (Some(turn), Some(req_id));
                        Ok(())
                    }
                    Err(err) => {
                        let msg = err.to_string();
                        self.emit_turn_failed(turn, msg.clone());
                        self.sig(DriverSignal::Exited {
                            reason: msg.clone(),
                            is_error: true,
                        });
                        Err(E::Io(msg))
                    }
                }
            }
            C::Steer {
                turn,
                blocks,
                reply,
            } => {
                if !self.capabilities.steering {
                    let _ = reply.send(Err(E::UnsupportedCapability(format!(
                        "plugin '{}' does not support steering",
                        self.cfg.plugin_id
                    ))));
                    return Ok(());
                }
                if let Err(err) = check_multimodal(&self.cfg.plugin_id, &self.capabilities, &blocks)
                {
                    let _ = reply.send(Err(err));
                    return Ok(());
                }
                let (wire, proc_h, sid) = (
                    blocks.into_iter().map(convert_block).collect(),
                    Arc::clone(&self.process),
                    self.cfg.session_id.clone(),
                );
                tokio::spawn(async move {
                    let res = proc_h
                        .send_steer(&sid, turn, wire)
                        .await
                        .map(|a| (parse_steer(&a.outcome), a.reason))
                        .map_err(|e| E::Protocol(e.to_string()));
                    let _ = reply.send(res);
                });
                Ok(())
            }
            C::Cancel => {
                let _ = self
                    .process
                    .send_cancel(&self.cfg.session_id, self.active_prompt_req_id.clone());
                Ok(())
            }
            C::AnswerPermission {
                request_id,
                decision,
                reply,
            } => {
                let res = if self.pending_perms.remove(&request_id).is_none() {
                    Err(E::PermissionNotFound(request_id))
                } else {
                    self.answer_perm(request_id, decision, "caller", true)
                };
                let _ = reply.send(res);
                Ok(())
            }
            C::AnswerElicitation {
                request_id,
                submission,
                reply,
            } => {
                let res = match self.pending_elics.get(&request_id) {
                    None => Err(E::ElicitationNotFound(request_id)),
                    Some((_, info)) => match info.validate_submission(&submission) {
                        Err(e) => Err(E::InvalidState(e)),
                        Ok(()) => {
                            self.pending_elics.remove(&request_id);
                            self.resolve_elic(
                                request_id,
                                submission.status,
                                submission.answers,
                                None,
                            )
                        }
                    },
                };
                let _ = reply.send(res);
                Ok(())
            }
            C::UpdateSession {
                options,
                permission_policy,
                reply,
            } => {
                let requested_options_empty = options.is_empty();
                let prev_policy = if requested_options_empty && let Some(policy) = permission_policy
                {
                    let prev = self.cfg.permission_policy;
                    self.cfg.permission_policy = policy;
                    Some(prev)
                } else {
                    None
                };
                let params = SessionUpdateParams {
                    session_id: self.cfg.session_id.clone(),
                    options,
                    permission_policy: permission_policy.map(|p| p.as_str().to_string()),
                };
                let proc_h = Arc::clone(&self.process);
                pending_updates.push(Box::pin(async move {
                    let result = proc_h.update_session(params).await;
                    CompletedSessionUpdate {
                        requested_options_empty,
                        requested_policy: permission_policy,
                        prev_policy,
                        result,
                        reply,
                    }
                }));
                Ok(())
            }
            C::Close => Ok(()),
        }
    }

    fn finish_session_update(&mut self, completed: CompletedSessionUpdate) {
        let outcome = match completed.result {
            Ok(updated) => {
                if let Some(policy) = completed.requested_policy {
                    self.cfg.permission_policy = policy;
                }
                let domain_opts: Vec<OptionDescriptor> = updated
                    .options
                    .into_iter()
                    .map(wire_option_to_domain)
                    .collect();
                if !domain_opts.is_empty() {
                    self.emit(
                        None,
                        EventBody::OptionsUpdated {
                            options: domain_opts.clone(),
                        },
                        None,
                    );
                }
                Ok((updated.applied_options, domain_opts))
            }
            Err(err)
                if completed.requested_options_empty
                    && completed.requested_policy.is_some()
                    && is_unsupported_session_update(&err) =>
            {
                if let Some(policy) = completed.requested_policy {
                    self.cfg.permission_policy = policy;
                }
                Ok((BTreeMap::new(), Vec::new()))
            }
            Err(err) => {
                if let Some(prev) = completed.prev_policy {
                    self.cfg.permission_policy = prev;
                }
                Err(map_update_process_error(&self.cfg.plugin_id, err))
            }
        };
        let _ = completed.reply.send(outcome);
    }

    fn handle_plugin_msg(&mut self, msg: PluginMessage) {
        use DriverSignal as S;
        use PluginMessage as P;
        match msg {
            P::Event {
                turn, body, raw, ..
            } => self.emit(turn.or(self.active_turn), convert_event_body(body), raw),
            P::TurnCompleted {
                turn,
                stop_reason,
                usage,
                error,
                ..
            } => {
                if self.active_turn == Some(turn) {
                    (self.active_turn, self.active_prompt_req_id) = (None, None);
                }
                for (request_id, _) in self.pending_perms.drain() {
                    let _ = self.signals.send(S::PermissionResolved { request_id });
                }
                for (request_id, _) in self.pending_elics.drain() {
                    let _ = self.signals.send(S::ElicitationResolved { request_id });
                }
                let body = match error {
                    Some(error) => EventBody::TurnFailed {
                        error,
                        retryable: false,
                    },
                    None => EventBody::TurnFinished {
                        stop_reason: parse_stop(&stop_reason),
                        usage: usage.map(convert_usage).unwrap_or_default(),
                    },
                };
                self.emit(Some(turn), body, None);
                self.sig(S::TurnCompleted { turn });
            }
            P::PermissionRequest {
                request_id,
                tool_call_id,
                title,
                kind,
                input,
                options,
                ..
            } => {
                let domain_opts: Vec<_> = options
                    .iter()
                    .map(|o| PermissionOption {
                        id: o.id.clone(),
                        name: o.name.clone(),
                        kind: o.kind.clone(),
                    })
                    .collect();
                self.emit(
                    self.active_turn,
                    EventBody::PermissionRequested {
                        request_id: request_id.clone(),
                        title: title.clone(),
                        tool_call_id: tool_call_id.clone(),
                        kind: kind.clone(),
                        raw_input: input.clone(),
                        options: domain_opts.clone(),
                    },
                    None,
                );
                let auto = match self.cfg.permission_policy {
                    PermissionPolicy::AutoApprove => Some((true, "policy:auto_approve")),
                    PermissionPolicy::AutoApproveReads if is_read_only(kind.as_deref()) => {
                        Some((true, "policy:auto_approve_reads"))
                    }
                    PermissionPolicy::AutoDeny => Some((false, "policy:auto_deny")),
                    PermissionPolicy::Manual | PermissionPolicy::AutoApproveReads => None,
                };
                if let Some((allow, by)) = auto {
                    let reason = if allow {
                        "auto-approved by policy"
                    } else {
                        "auto-denied by policy"
                    };
                    let dec = PermissionDecision {
                        option_id: pick_perm_opt(&options, allow),
                        allow,
                        reason: Some(reason.into()),
                    };
                    let _ = self.answer_perm(request_id, dec, by, false);
                    return;
                }
                let info = PendingPermissionInfo {
                    request_id: request_id.clone(),
                    title,
                    tool_call_id,
                    kind,
                    raw_input: input,
                    options: domain_opts,
                    created_at: Some(now_rfc3339()),
                };
                let dl = Instant::now() + Duration::from_secs(self.cfg.permission_timeout_secs);
                self.pending_perms.insert(request_id, (dl, options));
                self.sig(S::PermissionPending(info));
            }
            P::ElicitationRequest {
                request_id,
                title,
                description,
                fields,
                ..
            } => {
                let now = Utc::now();
                let expires_at = (now
                    + chrono::Duration::seconds(self.cfg.elicitation_timeout_secs as i64))
                .to_rfc3339_opts(SecondsFormat::Millis, true);
                let fields: Vec<_> = fields.into_iter().map(convert_elic_field).collect();
                self.emit(
                    self.active_turn,
                    EventBody::ElicitationPending {
                        request_id: request_id.clone(),
                        title: title.clone(),
                        description: description.clone(),
                        fields: fields.clone(),
                        expires_at: expires_at.clone(),
                    },
                    None,
                );
                let info = PendingElicitationInfo {
                    request_id: request_id.clone(),
                    title,
                    description,
                    fields,
                    requested_at: now.to_rfc3339_opts(SecondsFormat::Millis, true),
                    expires_at,
                };
                let dl = Instant::now() + Duration::from_secs(self.cfg.elicitation_timeout_secs);
                self.pending_elics.insert(request_id, (dl, info.clone()));
                self.sig(S::ElicitationPending(info));
            }
            P::Error { code, message, .. } => self.emit(
                self.active_turn,
                EventBody::SessionNotice {
                    text: format!("plugin error [{code}]: {message}"),
                },
                None,
            ),
            _ => {}
        }
    }

    fn expire_pending(&mut self) {
        let now = Instant::now();
        for (id, opts) in take_expired(&mut self.pending_perms, now) {
            let dec = PermissionDecision {
                option_id: pick_perm_opt(&opts, false),
                allow: false,
                reason: Some("permission request timed out".into()),
            };
            let _ = self.answer_perm(id, dec, "timeout", true);
        }
        for (id, _) in take_expired(&mut self.pending_elics, now) {
            let _ = self.resolve_elic(
                id,
                ElicitationStatus::Cancelled,
                BTreeMap::new(),
                Some("elicitation request timed out".into()),
            );
        }
    }

    fn answer_perm(
        &self,
        request_id: String,
        dec: PermissionDecision,
        by: &str,
        emit_resolved: bool,
    ) -> DriverResult<()> {
        self.process
            .send_permission_response(
                &request_id,
                &self.cfg.session_id,
                dec.allow,
                dec.option_id.clone(),
                dec.reason,
            )
            .map_err(|e| DriverError::Io(e.to_string()))?;
        self.emit(
            self.active_turn,
            EventBody::PermissionAnswered {
                request_id: request_id.clone(),
                option_id: dec.option_id,
                allow: dec.allow,
                by: by.into(),
            },
            None,
        );
        if emit_resolved {
            self.sig(DriverSignal::PermissionResolved { request_id });
        }
        Ok(())
    }

    fn resolve_elic(
        &self,
        request_id: String,
        status: ElicitationStatus,
        answers: BTreeMap<String, Value>,
        reason: Option<String>,
    ) -> DriverResult<()> {
        let wire_status = if status == ElicitationStatus::Submitted {
            "submitted"
        } else {
            "cancelled"
        };
        self.process
            .send_elicitation_response(&request_id, &self.cfg.session_id, wire_status, answers)
            .map_err(|e| DriverError::Io(e.to_string()))?;
        self.emit(
            self.active_turn,
            EventBody::ElicitationResolved {
                request_id: request_id.clone(),
                status,
                reason,
            },
            None,
        );
        self.sig(DriverSignal::ElicitationResolved { request_id });
        Ok(())
    }
}

fn take_expired<V>(map: &mut HashMap<String, (Instant, V)>, now: Instant) -> Vec<(String, V)> {
    let keys: Vec<_> = map
        .iter()
        .filter(|(_, (d, _))| *d <= now)
        .map(|(k, _)| k.clone())
        .collect();
    keys.into_iter()
        .filter_map(|k| map.remove(&k).map(|(_, v)| (k, v)))
        .collect()
}

fn check_multimodal(
    id: &str,
    caps: &PluginCapabilities,
    blocks: &[DriverContentBlock],
) -> DriverResult<()> {
    if !caps.multimodal_image
        && blocks
            .iter()
            .any(|b| matches!(b, DriverContentBlock::Image { .. }))
    {
        return Err(DriverError::UnsupportedCapability(format!(
            "plugin '{id}' does not support multimodal image input"
        )));
    }
    Ok(())
}

fn is_read_only(kind: Option<&str>) -> bool {
    kind.is_some_and(|k| {
        matches!(
            k.to_ascii_lowercase().as_str(),
            "read" | "search" | "think" | "fetch"
        )
    })
}

fn pick_perm_opt(options: &[WirePermissionOption], allow: bool) -> Option<String> {
    let kinds: &[&str] = if allow {
        &["allow_once", "allow_always"]
    } else {
        &["reject_once", "reject_always"]
    };
    kinds
        .iter()
        .find_map(|k| options.iter().find(|o| o.kind == *k).map(|o| o.id.clone()))
}

fn convert_block(b: DriverContentBlock) -> WireContentBlock {
    use DriverContentBlock as D;
    use WireContentBlock as W;
    match b {
        D::Text { text } => W::Text { text },
        D::Image {
            mime_type,
            data_base64,
            filename,
        } => W::Image {
            mime_type,
            data_base64,
            filename,
        },
        D::Resource {
            uri,
            mime_type,
            text,
        } => W::Resource {
            uri,
            mime_type,
            text,
        },
    }
}

fn convert_event_body(body: WireEventBody) -> EventBody {
    use EventBody as E;
    use WireEventBody as W;
    match body {
        W::MessageDelta { text } => E::MessageDelta { text },
        W::ThoughtDelta { text } => E::ThoughtDelta { text },
        W::ToolStarted {
            id,
            title,
            kind,
            input,
        } => E::ToolStarted {
            id,
            title,
            kind,
            input,
            locations: Vec::new(),
        },
        W::ToolOutput { id, stream, delta } => E::ToolUpdated {
            id,
            title: None,
            kind: None,
            input: Some(json!({ "stream": stream, "delta": delta })),
            locations: Vec::new(),
        },
        W::ToolCompleted {
            id,
            status,
            output,
            error,
        } => E::ToolFinished {
            id,
            status,
            title: None,
            output: match (output, error) {
                (Some(o), Some(e)) => Some(format!("{o}\nerror: {e}")),
                (o, e) => o.or(e),
            },
        },
        W::PlanUpdated { entries } => E::Plan {
            entries: entries
                .into_iter()
                .map(|w| PlanEntry {
                    content: w.content,
                    status: w.status,
                    priority: w.priority.unwrap_or_default(),
                })
                .collect(),
        },
        W::UsageUpdated { usage } => E::Usage(convert_usage(usage)),
        W::OptionsUpdated { options } => E::OptionsUpdated {
            options: options.into_iter().map(wire_option_to_domain).collect(),
        },
        W::Notice { level, message } => E::SessionNotice {
            text: if level.is_empty() || level.eq_ignore_ascii_case("info") {
                message
            } else {
                format!("[{level}] {message}")
            },
        },
        W::Error { code, message } => E::SessionNotice {
            text: match code {
                Some(c) if !c.is_empty() => format!("[error:{c}] {message}"),
                _ => format!("[error] {message}"),
            },
        },
    }
}

fn convert_usage(w: WireUsage) -> Usage {
    Usage {
        input_tokens: w.input_tokens,
        output_tokens: w.output_tokens,
        cached_input_tokens: w.cached_input_tokens,
        total_tokens: w.total_tokens,
        context_used: w.context_used,
        context_size: w.context_size,
        cost_usd: w.cost_usd,
    }
}

fn convert_elic_field(w: WireElicitationField) -> ElicitationField {
    ElicitationField {
        id: w.id,
        label: w.label,
        description: w.description,
        required: w.required,
        default_value: w.default_value,
        kind: match w.kind.to_ascii_lowercase().as_str() {
            "select" => ElicitationFieldKind::Select,
            "multi_select" | "multiselect" => ElicitationFieldKind::MultiSelect,
            "boolean" => ElicitationFieldKind::Boolean,
            "number" => ElicitationFieldKind::Number,
            _ => ElicitationFieldKind::Text,
        },
        options: w
            .options
            .into_iter()
            .map(|o| ElicitationFieldOption {
                value: o.value,
                label: o.label,
                description: o.description,
            })
            .collect(),
    }
}

fn parse_stop(raw: &str) -> StopReason {
    match raw.to_ascii_lowercase().as_str() {
        "max_tokens" => StopReason::MaxTokens,
        "max_turn_requests" => StopReason::MaxTurnRequests,
        "refusal" => StopReason::Refusal,
        "cancelled" | "canceled" => StopReason::Cancelled,
        _ => StopReason::EndTurn,
    }
}

fn is_unsupported_session_update(err: &PluginProcessError) -> bool {
    match err {
        PluginProcessError::RemoteError { code, message, .. } => {
            let code_l = code.to_ascii_lowercase();
            let msg_l = message.to_ascii_lowercase();
            let code_unsupported = matches!(
                code_l.as_str(),
                "unknown_message"
                    | "unknown_type"
                    | "unsupported"
                    | "unsupported_message"
                    | "unsupported_operation"
                    | "not_implemented"
                    | "unimplemented"
            );
            let msg_unsupported = msg_l.contains("unknown variant")
                || msg_l.contains("unknown message")
                || msg_l.contains("unknown type")
                || msg_l.contains("unrecognized message")
                || msg_l.contains("unsupported message")
                || msg_l.contains("unsupported operation")
                || (msg_l.contains("session_update")
                    && (msg_l.contains("unsupported")
                        || msg_l.contains("unknown")
                        || msg_l.contains("not implemented")
                        || msg_l.contains("unimplemented")));
            code_unsupported || msg_unsupported
        }
        PluginProcessError::Protocol { message, .. } => {
            let msg_l = message.to_ascii_lowercase();
            msg_l.contains("unknown variant")
                || msg_l.contains("unknown message")
                || msg_l.contains("unsupported")
        }
        _ => false,
    }
}

fn map_update_process_error(plugin_id: &str, err: PluginProcessError) -> DriverError {
    if is_unsupported_session_update(&err) {
        return DriverError::UnsupportedCapability(format!(
            "plugin '{plugin_id}' does not support live session option updates: {err}"
        ));
    }
    match err {
        PluginProcessError::RemoteError { code, message, .. }
            if code == "session_update_failed"
                || code == "invalid_input"
                || code == "invalid_option" =>
        {
            DriverError::InvalidInput(message)
        }
        other => DriverError::Protocol(other.to_string()),
    }
}

fn parse_steer(raw: &str) -> SteerOutcome {
    match raw.to_ascii_lowercase().as_str() {
        "injected" => SteerOutcome::Injected,
        "queued" => SteerOutcome::Queued,
        _ => SteerOutcome::Rejected,
    }
}
