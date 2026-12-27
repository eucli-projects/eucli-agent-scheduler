//! Permission request lifecycle, policy evaluation, and timeout/cancel cleanup.

use std::collections::BTreeMap;
use std::time::Duration;

use agent_client_protocol::v1::Responder;
use agent_client_protocol::v1::schema::{
    PermissionOption as AcpPermissionOption, PermissionOptionKind, RequestPermissionOutcome,
    RequestPermissionRequest, RequestPermissionResponse, SelectedPermissionOutcome, ToolKind,
};
use tokio::time::Instant;

use crate::driver::{DriverError, DriverSignal, PermissionDecision};
use crate::event::{
    EventBody, PendingPermissionInfo, PermissionOption, PermissionPolicy, now_rfc3339,
};

use super::DriverInner;
use super::protocol::map_acp_err;

pub(super) struct PendingPermission {
    pub(super) responder: Responder<RequestPermissionResponse>,
    pub(super) options: Vec<PermissionOption>,
    pub(super) raw_options: Vec<AcpPermissionOption>,
    pub(super) turn: Option<u64>,
    pub(super) deadline: Option<Instant>,
}

impl DriverInner {
    pub(super) fn handle_permission(
        &self,
        request_id: String,
        turn: Option<u64>,
        request: RequestPermissionRequest,
        responder: Responder<RequestPermissionResponse>,
    ) -> Option<PendingPermission> {
        let options: Vec<PermissionOption> = request
            .options
            .iter()
            .map(|o| PermissionOption {
                id: o.option_id.to_string(),
                name: o.name.clone(),
                kind: serde_json::to_value(o.kind)
                    .ok()
                    .and_then(|v| v.as_str().map(str::to_string))
                    .unwrap_or_default(),
            })
            .collect();
        let title = request
            .tool_call
            .fields
            .title
            .clone()
            .unwrap_or_else(|| "tool call".to_string());
        let tool_call_id = Some(request.tool_call.tool_call_id.to_string());
        let kind = request
            .tool_call
            .fields
            .kind
            .as_ref()
            .and_then(|k| serde_json::to_value(k).ok())
            .and_then(|v| v.as_str().map(str::to_string));
        let raw_input = request.tool_call.fields.raw_input.clone();
        let raw = serde_json::to_value(&request).ok();

        self.emit_event(
            turn,
            EventBody::PermissionRequested {
                request_id: request_id.clone(),
                title: title.clone(),
                tool_call_id: tool_call_id.clone(),
                kind: kind.clone(),
                raw_input: raw_input.clone(),
                options: options.clone(),
            },
            raw,
        );

        let is_read = matches!(
            request.tool_call.fields.kind,
            Some(ToolKind::Read | ToolKind::Search | ToolKind::Think | ToolKind::Fetch)
        );
        let policy = self.cfg.permission_policy;
        let (allow, by) = match policy {
            PermissionPolicy::Manual => {
                let deadline = (self.cfg.permission_timeout_secs > 0).then(|| {
                    Instant::now() + Duration::from_secs(self.cfg.permission_timeout_secs)
                });
                let _ = self
                    .signals
                    .send(DriverSignal::PermissionPending(PendingPermissionInfo {
                        request_id,
                        title,
                        tool_call_id,
                        kind,
                        raw_input,
                        options: options.clone(),
                        created_at: Some(now_rfc3339()),
                    }));
                return Some(PendingPermission {
                    responder,
                    options,
                    raw_options: request.options,
                    turn,
                    deadline,
                });
            }
            PermissionPolicy::AutoApprove => (true, "policy:auto_approve".to_string()),
            PermissionPolicy::AutoApproveReads => {
                (is_read, "policy:auto_approve_reads".to_string())
            }
            PermissionPolicy::AutoDeny => (false, "policy:auto_deny".to_string()),
        };

        let chosen = pick_permission_option(&self.cfg.agent_spec.reject, &request.options, allow);
        let outcome = match &chosen {
            Some(option_id) => RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(
                option_id.clone(),
            )),
            None => RequestPermissionOutcome::Cancelled,
        };
        let _ = responder.respond(RequestPermissionResponse::new(outcome));
        self.emit_event(
            turn,
            EventBody::PermissionAnswered {
                request_id,
                option_id: chosen,
                allow,
                by,
            },
            None,
        );
        None
    }

    pub(super) fn answer_permission(
        &self,
        pending: &mut BTreeMap<String, PendingPermission>,
        request_id: String,
        decision: PermissionDecision,
    ) -> Result<(), DriverError> {
        let Some(open) = pending.remove(&request_id) else {
            return Err(DriverError::PermissionNotFound(request_id));
        };

        let chosen = if let Some(option_id) = decision.option_id {
            if !open.options.iter().any(|o| o.id == option_id) {
                let valid = open
                    .options
                    .iter()
                    .map(|o| o.id.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                pending.insert(request_id.clone(), open);
                return Err(DriverError::InvalidState(format!(
                    "option '{option_id}' is not valid for permission '{request_id}'; options: {valid}"
                )));
            }
            Some(option_id)
        } else {
            pick_permission_option(
                &self.cfg.agent_spec.reject,
                &open.raw_options,
                decision.allow,
            )
        };

        let outcome = match &chosen {
            Some(option_id) => RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(
                option_id.clone(),
            )),
            None => RequestPermissionOutcome::Cancelled,
        };

        open.responder
            .respond(RequestPermissionResponse::new(outcome))
            .map_err(map_acp_err)?;

        self.emit_event(
            open.turn,
            EventBody::PermissionAnswered {
                request_id: request_id.clone(),
                option_id: chosen,
                allow: decision.allow,
                by: "caller".to_string(),
            },
            None,
        );
        let _ = self
            .signals
            .send(DriverSignal::PermissionResolved { request_id });
        Ok(())
    }

    pub(super) fn expire_pending(&self, pending: &mut BTreeMap<String, PendingPermission>) {
        let now = Instant::now();
        let expired_ids: Vec<String> = pending
            .iter()
            .filter(|(_, open)| open.deadline.is_some_and(|d| d <= now))
            .map(|(id, _)| id.clone())
            .collect();

        for request_id in expired_ids {
            if let Some(open) = pending.remove(&request_id) {
                let chosen =
                    pick_permission_option(&self.cfg.agent_spec.reject, &open.raw_options, false);
                let outcome = match &chosen {
                    Some(option_id) => RequestPermissionOutcome::Selected(
                        SelectedPermissionOutcome::new(option_id.clone()),
                    ),
                    None => RequestPermissionOutcome::Cancelled,
                };
                let _ = open
                    .responder
                    .respond(RequestPermissionResponse::new(outcome));
                self.emit_event(
                    open.turn,
                    EventBody::PermissionAnswered {
                        request_id: request_id.clone(),
                        option_id: chosen,
                        allow: false,
                        by: "timeout".to_string(),
                    },
                    None,
                );
                let _ = self
                    .signals
                    .send(DriverSignal::PermissionResolved { request_id });
            }
        }
    }

    pub(super) fn cancel_all_pending(
        &self,
        pending: &mut BTreeMap<String, PendingPermission>,
        by: &str,
    ) {
        for (request_id, open) in std::mem::take(pending) {
            let _ = open.responder.respond(RequestPermissionResponse::new(
                RequestPermissionOutcome::Cancelled,
            ));
            self.emit_event(
                open.turn,
                EventBody::PermissionAnswered {
                    request_id: request_id.clone(),
                    option_id: None,
                    allow: false,
                    by: by.to_string(),
                },
                None,
            );
            let _ = self
                .signals
                .send(DriverSignal::PermissionResolved { request_id });
        }
    }

    pub(super) fn cancel_turn_pending(
        &self,
        pending: &mut BTreeMap<String, PendingPermission>,
        turn_id: u64,
        by: &str,
    ) {
        let matching: Vec<String> = pending
            .iter()
            .filter(|(_, open)| open.turn == Some(turn_id))
            .map(|(id, _)| id.clone())
            .collect();
        for request_id in matching {
            if let Some(open) = pending.remove(&request_id) {
                let _ = open.responder.respond(RequestPermissionResponse::new(
                    RequestPermissionOutcome::Cancelled,
                ));
                self.emit_event(
                    open.turn,
                    EventBody::PermissionAnswered {
                        request_id: request_id.clone(),
                        option_id: None,
                        allow: false,
                        by: by.to_string(),
                    },
                    None,
                );
                let _ = self
                    .signals
                    .send(DriverSignal::PermissionResolved { request_id });
            }
        }
    }
}

fn pick_permission_option(
    preferred_reject: &[String],
    options: &[AcpPermissionOption],
    allow: bool,
) -> Option<String> {
    let kinds: &[PermissionOptionKind] = if allow {
        &[
            PermissionOptionKind::AllowOnce,
            PermissionOptionKind::AllowAlways,
        ]
    } else {
        &[
            PermissionOptionKind::RejectOnce,
            PermissionOptionKind::RejectAlways,
        ]
    };
    let preferred = if allow {
        None
    } else {
        preferred_reject.iter().find_map(|id| {
            options
                .iter()
                .find(|o| kinds.contains(&o.kind) && o.option_id.0.as_ref() == id)
        })
    };
    preferred
        .or_else(|| {
            kinds
                .iter()
                .find_map(|kind| options.iter().find(|o| o.kind == *kind))
        })
        .map(|o| o.option_id.to_string())
}
