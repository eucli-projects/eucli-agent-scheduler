use std::collections::{BTreeMap, HashMap, HashSet};
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll};

use futures_util::Stream;
use thiserror::Error;
use tokio::sync::{broadcast, mpsc, watch};
use uuid::Uuid;

use crate::auth::CallerIdentity;
use crate::event::now_rfc3339;
use crate::manager::SessionManager;
use crate::plugin::host::PluginHost;
use crate::store::{NodeRunUpdate, Store, StoreError};

use super::model::{
    PatchError, PatchWorkflowRequest, WorkflowDefinition, WorkflowInput, WorkflowNode,
    WorkflowNodeStatus, WorkflowRunDetail, WorkflowRunEvent, WorkflowRunEventBody,
    WorkflowRunRecord, WorkflowRunStatus,
};
use super::node_exec::{NodeExecContext, NodeExecOutcome, execute_node};
use super::placeholder::validate_placeholder_name;
use super::validator::{WorkflowValidationReport, validate_workflow_for_run};

const WORKFLOW_BROADCAST_CAPACITY: usize = 512;
const WORKFLOW_SUBSCRIPTION_CHANNEL_CAPACITY: usize = 256;
const WORKFLOW_REPLAY_PAGE_SIZE: usize = 256;

#[derive(Debug, Error)]
pub enum WorkflowError {
    #[error("workflow not found: {0}")]
    NotFound(String),
    #[error("workflow run not found: {0}")]
    RunNotFound(String),
    #[error("forbidden: {0}")]
    Forbidden(String),
    #[error("invalid input: {0}")]
    InvalidInput(String),
    #[error("conflict: {0}")]
    Conflict(String),
    #[error("workflow validation failed with {} error(s)", .0.errors.len())]
    ValidationFailed(WorkflowValidationReport),
    #[error("store error: {0}")]
    Store(#[from] StoreError),
    #[error("internal workflow error: {0}")]
    Internal(String),
}

impl From<PatchError> for WorkflowError {
    fn from(err: PatchError) -> Self {
        match err {
            PatchError::InvalidInput(msg) => Self::InvalidInput(msg),
            PatchError::NodeAlreadyExists(id) => {
                Self::Conflict(format!("workflow node '{id}' already exists"))
            }
            PatchError::NodeNotFound(id) => {
                Self::NotFound(format!("workflow node '{id}' not found"))
            }
        }
    }
}

#[derive(Debug)]
pub struct WorkflowRunSubscription {
    rx: mpsc::Receiver<Result<WorkflowRunEvent, WorkflowError>>,
}

impl Stream for WorkflowRunSubscription {
    type Item = Result<WorkflowRunEvent, WorkflowError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.rx.poll_recv(cx)
    }
}

#[derive(Clone)]
struct ActiveWorkflowRun {
    workflow_id: String,
    cancel_tx: watch::Sender<bool>,
    events_tx: broadcast::Sender<WorkflowRunEvent>,
    finished_rx: watch::Receiver<bool>,
}

#[derive(Clone)]
pub struct WorkflowEngine {
    store: Store,
    session_manager: SessionManager,
    plugin_host: PluginHost,
    active_runs: Arc<Mutex<HashMap<String, ActiveWorkflowRun>>>,
}

impl std::fmt::Debug for WorkflowEngine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkflowEngine").finish_non_exhaustive()
    }
}

impl WorkflowEngine {
    pub fn new(store: Store, session_manager: SessionManager, plugin_host: PluginHost) -> Self {
        match store.mark_stale_workflow_runs_failed("server restarted") {
            Ok(stale) if stale > 0 => {
                tracing::info!(
                    stale,
                    "marked stale workflow runs from previous boot as failed"
                );
            }
            Ok(_) => {}
            Err(err) => {
                tracing::warn!(error = %err, "failed to clean stale workflow runs on boot");
            }
        }
        Self {
            store,
            session_manager,
            plugin_host,
            active_runs: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn create_workflow(
        &self,
        caller: &CallerIdentity,
        input: WorkflowInput,
    ) -> Result<WorkflowDefinition, WorkflowError> {
        let name = normalize_workflow_name(&input.name)?;
        let now = now_rfc3339();
        let def = WorkflowDefinition {
            id: Uuid::new_v4().to_string(),
            owner_key_id: caller.owner_key_id().map(str::to_string),
            name,
            description: input.description,
            literal_placeholder_allowlist: input.literal_placeholder_allowlist,
            nodes: input.nodes,
            created_at: now.clone(),
            updated_at: now,
        };
        Ok(self.store.insert_workflow(&def)?)
    }

    pub fn list_workflows(
        &self,
        caller: &CallerIdentity,
    ) -> Result<Vec<WorkflowDefinition>, WorkflowError> {
        let owner_filter = if caller.can_access_all_sessions() {
            None
        } else {
            caller.owner_key_id()
        };
        Ok(self.store.list_workflows(owner_filter)?)
    }

    pub fn get_workflow(
        &self,
        caller: &CallerIdentity,
        workflow_id: &str,
    ) -> Result<WorkflowDefinition, WorkflowError> {
        let def = self
            .store
            .get_workflow(workflow_id)?
            .ok_or_else(|| WorkflowError::NotFound(workflow_id.to_string()))?;
        ensure_owner(caller, def.owner_key_id.as_deref(), "workflow")?;
        Ok(def)
    }

    pub fn replace_workflow(
        &self,
        caller: &CallerIdentity,
        workflow_id: &str,
        input: WorkflowInput,
    ) -> Result<WorkflowDefinition, WorkflowError> {
        let existing = self.get_workflow(caller, workflow_id)?;
        let name = normalize_workflow_name(&input.name)?;
        let updated = WorkflowDefinition {
            id: existing.id,
            owner_key_id: existing.owner_key_id,
            name,
            description: input.description,
            literal_placeholder_allowlist: input.literal_placeholder_allowlist,
            nodes: input.nodes,
            created_at: existing.created_at,
            updated_at: now_rfc3339(),
        };
        Ok(self.store.update_workflow(&updated)?)
    }

    pub fn patch_workflow(
        &self,
        caller: &CallerIdentity,
        workflow_id: &str,
        patch: PatchWorkflowRequest,
    ) -> Result<WorkflowDefinition, WorkflowError> {
        let existing = self.get_workflow(caller, workflow_id)?;
        let mut updated = existing.apply_patch(patch)?;
        updated.updated_at = now_rfc3339();
        Ok(self.store.update_workflow(&updated)?)
    }

    pub async fn delete_workflow(
        &self,
        caller: &CallerIdentity,
        workflow_id: &str,
    ) -> Result<(), WorkflowError> {
        let _ = self.get_workflow(caller, workflow_id)?;
        let active_handles: Vec<ActiveWorkflowRun> = {
            let guard = self.lock_active()?;
            guard
                .values()
                .filter(|run| run.workflow_id == workflow_id)
                .cloned()
                .collect()
        };
        for handle in active_handles {
            let _ = handle.cancel_tx.send(true);
            let mut finished = handle.finished_rx;
            let _ = finished.wait_for(|done| *done).await;
        }
        self.store.delete_workflow(workflow_id)?;
        Ok(())
    }

    pub fn validate_workflow(
        &self,
        caller: &CallerIdentity,
        workflow_id: &str,
    ) -> Result<WorkflowValidationReport, WorkflowError> {
        let def = self.get_workflow(caller, workflow_id)?;
        Ok(validate_workflow_for_run(&def, &self.plugin_host, caller))
    }

    pub fn start_run(
        &self,
        caller: &CallerIdentity,
        workflow_id: &str,
    ) -> Result<WorkflowRunDetail, WorkflowError> {
        let def = self.get_workflow(caller, workflow_id)?;
        let report = validate_workflow_for_run(&def, &self.plugin_host, caller);
        if !report.valid {
            return Err(WorkflowError::ValidationFailed(report));
        }

        let run_id = Uuid::new_v4().to_string();
        let owner_key_id = caller
            .owner_key_id()
            .map(str::to_string)
            .or_else(|| def.owner_key_id.clone());
        let mut detail = self
            .store
            .insert_workflow_run(&run_id, &def, owner_key_id.clone())?;

        let (cancel_tx, cancel_rx) = watch::channel(false);
        let (events_tx, _) = broadcast::channel(WORKFLOW_BROADCAST_CAPACITY);
        let (finished_tx, finished_rx) = watch::channel(false);

        if let Ok(started_ev) = self.store.append_workflow_run_event(
            &run_id,
            WorkflowRunEventBody::RunStarted {
                total_nodes: def.nodes.len(),
            },
        ) {
            detail.run.last_seq = started_ev.seq;
            let _ = events_tx.send(started_ev);
        }

        self.lock_active()?.insert(
            run_id.clone(),
            ActiveWorkflowRun {
                workflow_id: def.id.clone(),
                cancel_tx,
                events_tx: events_tx.clone(),
                finished_rx,
            },
        );

        let coordinator = RunCoordinator {
            run_id: run_id.clone(),
            owner_key_id,
            workflow: def,
            store: self.store.clone(),
            session_manager: self.session_manager.clone(),
            events_tx,
            active_runs: Arc::clone(&self.active_runs),
            finished_tx,
        };
        tokio::spawn(async move {
            coordinator.run(cancel_rx).await;
        });

        Ok(detail)
    }

    pub fn list_runs(
        &self,
        caller: &CallerIdentity,
        workflow_id: &str,
    ) -> Result<Vec<WorkflowRunRecord>, WorkflowError> {
        let _ = self.get_workflow(caller, workflow_id)?;
        Ok(self.store.list_workflow_runs_for_workflow(workflow_id)?)
    }

    pub fn get_run(
        &self,
        caller: &CallerIdentity,
        run_id: &str,
    ) -> Result<WorkflowRunDetail, WorkflowError> {
        let detail = self
            .store
            .get_workflow_run_detail(run_id)?
            .ok_or_else(|| WorkflowError::RunNotFound(run_id.to_string()))?;
        ensure_owner(caller, detail.run.owner_key_id.as_deref(), "workflow run")?;
        Ok(detail)
    }

    pub async fn cancel_run(
        &self,
        caller: &CallerIdentity,
        run_id: &str,
    ) -> Result<WorkflowRunRecord, WorkflowError> {
        let existing = self.get_run(caller, run_id)?;
        let active = self.lock_active()?.get(run_id).cloned();
        let Some(handle) = active else {
            return Err(WorkflowError::Conflict(format!(
                "workflow run '{run_id}' is already in terminal state '{}'",
                existing.run.status
            )));
        };

        let _ = handle.cancel_tx.send(true);
        let mut finished = handle.finished_rx;
        let _ = finished.wait_for(|done| *done).await;

        self.store
            .get_workflow_run(run_id)?
            .ok_or_else(|| WorkflowError::RunNotFound(run_id.to_string()))
    }

    pub fn subscribe_run_events(
        &self,
        caller: &CallerIdentity,
        run_id: &str,
        after_seq: u64,
    ) -> Result<WorkflowRunSubscription, WorkflowError> {
        let _ = self.get_run(caller, run_id)?;
        let live_rx = self
            .lock_active()?
            .get(run_id)
            .map(|active| active.events_tx.subscribe());
        Ok(replay_workflow_events_subscription(
            &self.store,
            run_id.to_string(),
            after_seq,
            live_rx,
        ))
    }

    pub async fn shutdown(&self) {
        let handles: Vec<ActiveWorkflowRun> = {
            let Ok(guard) = self.active_runs.lock() else {
                return;
            };
            guard.values().cloned().collect()
        };
        for handle in handles {
            let _ = handle.cancel_tx.send(true);
            let mut finished = handle.finished_rx;
            let _ = finished.wait_for(|done| *done).await;
        }
    }

    fn lock_active(
        &self,
    ) -> Result<MutexGuard<'_, HashMap<String, ActiveWorkflowRun>>, WorkflowError> {
        self.active_runs
            .lock()
            .map_err(|_| WorkflowError::Internal("active workflow runs lock poisoned".to_string()))
    }
}

struct NodeFinishedMessage {
    node_id: String,
    outcome: NodeExecOutcome,
}

struct RunCoordinator {
    run_id: String,
    owner_key_id: Option<String>,
    workflow: WorkflowDefinition,
    store: Store,
    session_manager: SessionManager,
    events_tx: broadcast::Sender<WorkflowRunEvent>,
    active_runs: Arc<Mutex<HashMap<String, ActiveWorkflowRun>>>,
    finished_tx: watch::Sender<bool>,
}

impl RunCoordinator {
    fn emit(&self, body: WorkflowRunEventBody) {
        match self.store.append_workflow_run_event(&self.run_id, body) {
            Ok(ev) => {
                let _ = self.events_tx.send(ev);
            }
            Err(err) => {
                tracing::warn!(run_id = %self.run_id, error = %err, "failed to append workflow event");
            }
        }
    }

    async fn run(self, mut user_cancel_rx: watch::Receiver<bool>) {
        let (node_cancel_tx, node_cancel_rx) = watch::channel(false);
        let (finish_tx, mut finish_rx) = mpsc::unbounded_channel::<NodeFinishedMessage>();

        let mut completed: HashSet<String> = HashSet::new();
        let mut running: HashSet<String> = HashSet::new();
        let mut terminal: HashSet<String> = HashSet::new();
        let mut placeholders: BTreeMap<String, String> = BTreeMap::new();
        let mut user_cancelled = *user_cancel_rx.borrow();
        let mut first_failure: Option<String> = None;

        if user_cancelled {
            let _ = node_cancel_tx.send(true);
        } else {
            self.spawn_ready_nodes(
                &completed,
                &mut running,
                &terminal,
                &placeholders,
                &node_cancel_rx,
                &finish_tx,
            );
        }

        while !running.is_empty() {
            tokio::select! {
                biased;
                _ = wait_cancelled(&mut user_cancel_rx), if !user_cancelled => {
                    user_cancelled = true;
                    let _ = node_cancel_tx.send(true);
                }
                msg = finish_rx.recv() => {
                    let Some(finished) = msg else { break };
                    running.remove(&finished.node_id);
                    terminal.insert(finished.node_id.clone());
                    self.handle_node_finished(
                        finished,
                        &mut completed,
                        &mut placeholders,
                        &mut first_failure,
                        &node_cancel_tx,
                    );
                    if !user_cancelled && first_failure.is_none() {
                        self.spawn_ready_nodes(
                            &completed,
                            &mut running,
                            &terminal,
                            &placeholders,
                            &node_cancel_rx,
                            &finish_tx,
                        );
                    }
                }
            }
        }

        self.finalize_run(&terminal, user_cancelled, first_failure);

        if let Ok(mut guard) = self.active_runs.lock() {
            guard.remove(&self.run_id);
        }
        let _ = self.finished_tx.send(true);
    }

    fn spawn_ready_nodes(
        &self,
        completed: &HashSet<String>,
        running: &mut HashSet<String>,
        terminal: &HashSet<String>,
        placeholders: &BTreeMap<String, String>,
        node_cancel_rx: &watch::Receiver<bool>,
        finish_tx: &mpsc::UnboundedSender<NodeFinishedMessage>,
    ) {
        // Uncapped parallel fan-out: spawn every unblocked node immediately.
        for node in &self.workflow.nodes {
            if running.contains(&node.id) || terminal.contains(&node.id) {
                continue;
            }
            let ready = node
                .depends_on
                .iter()
                .all(|dep| completed.contains(dep.trim()));
            if !ready {
                continue;
            }
            running.insert(node.id.clone());
            let ctx = NodeExecContext {
                run_id: self.run_id.clone(),
                owner_key_id: self.owner_key_id.clone(),
                workflow_allowlist: self.workflow.literal_placeholder_allowlist.clone(),
                placeholders: placeholders.clone(),
                store: self.store.clone(),
                session_manager: self.session_manager.clone(),
                events_tx: self.events_tx.clone(),
            };
            let node_clone = node.clone();
            let cancel = node_cancel_rx.clone();
            let tx = finish_tx.clone();
            tokio::spawn(async move {
                let node_id = node_clone.id.clone();
                let outcome = execute_node(ctx, node_clone, cancel).await;
                let _ = tx.send(NodeFinishedMessage { node_id, outcome });
            });
        }
    }

    fn handle_node_finished(
        &self,
        finished: NodeFinishedMessage,
        completed: &mut HashSet<String>,
        placeholders: &mut BTreeMap<String, String>,
        first_failure: &mut Option<String>,
        node_cancel_tx: &watch::Sender<bool>,
    ) {
        let now = now_rfc3339();
        let node_def = self.find_node(&finished.node_id);
        match finished.outcome {
            NodeExecOutcome::Completed {
                session_id,
                exit_code,
                output_text,
                stderr_text,
            } => {
                let registered_placeholder = node_def
                    .and_then(|n| n.register_output_as.as_deref())
                    .and_then(|raw| validate_placeholder_name(raw).ok());
                if let Some(ref key) = registered_placeholder {
                    placeholders.insert(key.clone(), output_text.clone());
                    let _ = self
                        .store
                        .update_workflow_run_placeholders(&self.run_id, placeholders);
                }
                let _ = self.store.update_workflow_node_run(
                    &self.run_id,
                    &finished.node_id,
                    &NodeRunUpdate {
                        status: Some(WorkflowNodeStatus::Completed),
                        session_id: session_id.clone(),
                        exit_code,
                        output_text: Some(output_text),
                        stderr_text,
                        registered_placeholder: registered_placeholder.clone(),
                        finished_at: Some(now),
                        ..NodeRunUpdate::default()
                    },
                );
                self.emit(WorkflowRunEventBody::NodeCompleted {
                    node_id: finished.node_id.clone(),
                    session_id,
                    exit_code,
                    registered_placeholder,
                });
                completed.insert(finished.node_id);
            }
            NodeExecOutcome::Failed {
                session_id,
                exit_code,
                output_text,
                stderr_text,
                error,
            } => {
                let _ = self.store.update_workflow_node_run(
                    &self.run_id,
                    &finished.node_id,
                    &NodeRunUpdate {
                        status: Some(WorkflowNodeStatus::Failed),
                        session_id: session_id.clone(),
                        exit_code,
                        output_text,
                        stderr_text,
                        error: Some(error.clone()),
                        finished_at: Some(now),
                        ..NodeRunUpdate::default()
                    },
                );
                self.emit(WorkflowRunEventBody::NodeFailed {
                    node_id: finished.node_id.clone(),
                    session_id,
                    exit_code,
                    error: error.clone(),
                });
                if first_failure.is_none() {
                    *first_failure = Some(format!("node '{}' failed: {error}", finished.node_id));
                }
                let _ = node_cancel_tx.send(true);
            }
            NodeExecOutcome::Cancelled {
                session_id,
                output_text,
                stderr_text,
            } => {
                let _ = self.store.update_workflow_node_run(
                    &self.run_id,
                    &finished.node_id,
                    &NodeRunUpdate {
                        status: Some(WorkflowNodeStatus::Cancelled),
                        session_id: session_id.clone(),
                        output_text,
                        stderr_text,
                        finished_at: Some(now),
                        ..NodeRunUpdate::default()
                    },
                );
                self.emit(WorkflowRunEventBody::NodeCancelled {
                    node_id: finished.node_id,
                    session_id,
                });
            }
        }
    }

    fn finalize_run(
        &self,
        terminal: &HashSet<String>,
        user_cancelled: bool,
        first_failure: Option<String>,
    ) {
        let now = now_rfc3339();
        for node in &self.workflow.nodes {
            if terminal.contains(&node.id) {
                continue;
            }
            if user_cancelled {
                let _ = self.store.update_workflow_node_run(
                    &self.run_id,
                    &node.id,
                    &NodeRunUpdate {
                        status: Some(WorkflowNodeStatus::Cancelled),
                        finished_at: Some(now.clone()),
                        ..NodeRunUpdate::default()
                    },
                );
                self.emit(WorkflowRunEventBody::NodeCancelled {
                    node_id: node.id.clone(),
                    session_id: None,
                });
            } else {
                let reason = first_failure
                    .clone()
                    .unwrap_or_else(|| "upstream dependency failed".to_string());
                let _ = self.store.update_workflow_node_run(
                    &self.run_id,
                    &node.id,
                    &NodeRunUpdate {
                        status: Some(WorkflowNodeStatus::Skipped),
                        error: Some(reason.clone()),
                        finished_at: Some(now.clone()),
                        ..NodeRunUpdate::default()
                    },
                );
                self.emit(WorkflowRunEventBody::NodeSkipped {
                    node_id: node.id.clone(),
                    reason,
                });
            }
        }

        if user_cancelled {
            let reason = "workflow run cancelled by caller".to_string();
            let _ = self.store.update_workflow_run_status(
                &self.run_id,
                WorkflowRunStatus::Cancelled,
                Some(&reason),
            );
            self.emit(WorkflowRunEventBody::RunCancelled { reason });
        } else if let Some(error) = first_failure {
            let _ = self.store.update_workflow_run_status(
                &self.run_id,
                WorkflowRunStatus::Failed,
                Some(&error),
            );
            self.emit(WorkflowRunEventBody::RunFailed { error });
        } else {
            let _ = self.store.update_workflow_run_status(
                &self.run_id,
                WorkflowRunStatus::Completed,
                None,
            );
            self.emit(WorkflowRunEventBody::RunCompleted);
        }
    }

    fn find_node(&self, node_id: &str) -> Option<&WorkflowNode> {
        self.workflow.nodes.iter().find(|n| n.id == node_id)
    }
}

fn replay_workflow_events_subscription(
    store: &Store,
    run_id: String,
    after_seq: u64,
    live_rx: Option<broadcast::Receiver<WorkflowRunEvent>>,
) -> WorkflowRunSubscription {
    let store = store.clone();
    let (sub_tx, sub_rx) = mpsc::channel(WORKFLOW_SUBSCRIPTION_CHANNEL_CAPACITY);

    tokio::spawn(async move {
        let mut last_seq = after_seq;
        if !pump_persisted_workflow_events(&store, &run_id, &mut last_seq, &sub_tx).await {
            return;
        }
        let Some(mut rx) = live_rx else {
            return;
        };
        loop {
            match rx.recv().await {
                Ok(ev) => {
                    if ev.seq <= last_seq {
                        continue;
                    }
                    if ev.seq > last_seq.saturating_add(1)
                        && !pump_persisted_workflow_events(&store, &run_id, &mut last_seq, &sub_tx)
                            .await
                    {
                        return;
                    }
                    if ev.seq > last_seq {
                        last_seq = ev.seq;
                        if sub_tx.send(Ok(ev)).await.is_err() {
                            return;
                        }
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    if !pump_persisted_workflow_events(&store, &run_id, &mut last_seq, &sub_tx)
                        .await
                    {
                        return;
                    }
                }
                Err(broadcast::error::RecvError::Closed) => {
                    let _ = pump_persisted_workflow_events(&store, &run_id, &mut last_seq, &sub_tx)
                        .await;
                    return;
                }
            }
        }
    });

    WorkflowRunSubscription { rx: sub_rx }
}

async fn pump_persisted_workflow_events(
    store: &Store,
    run_id: &str,
    last_seq: &mut u64,
    sub_tx: &mpsc::Sender<Result<WorkflowRunEvent, WorkflowError>>,
) -> bool {
    loop {
        let page =
            match store.list_workflow_run_events(run_id, *last_seq, WORKFLOW_REPLAY_PAGE_SIZE) {
                Ok(items) => items,
                Err(err) => {
                    let _ = sub_tx.send(Err(WorkflowError::Store(err))).await;
                    return false;
                }
            };
        let count = page.len();
        for ev in page {
            if ev.seq > *last_seq {
                *last_seq = ev.seq;
                if sub_tx.send(Ok(ev)).await.is_err() {
                    return false;
                }
            }
        }
        if count < WORKFLOW_REPLAY_PAGE_SIZE {
            return true;
        }
    }
}

fn normalize_workflow_name(raw: &str) -> Result<String, WorkflowError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(WorkflowError::InvalidInput(
            "workflow name must not be empty".to_string(),
        ));
    }
    Ok(trimmed.to_string())
}

fn ensure_owner(
    caller: &CallerIdentity,
    owner_key_id: Option<&str>,
    label: &str,
) -> Result<(), WorkflowError> {
    if caller.can_access_owned(owner_key_id) {
        return Ok(());
    }
    Err(WorkflowError::Forbidden(format!(
        "API key is not permitted to access this {label}"
    )))
}

async fn wait_cancelled(rx: &mut watch::Receiver<bool>) {
    while !*rx.borrow() {
        if rx.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}
