use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};

use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

use crate::agents::AgentRegistry;
use crate::config::ServerConfig;
use crate::driver::{AgentDriver, DriverError, DriverLaunchConfig, PermissionDecision};
use crate::event::{Event, PermissionPolicy, ProgressSnapshot, SessionState};
use crate::session::{
    PromptEnqueueResult, SessionDetail, SessionError, SessionHandle, SessionSubscription,
    load_detail_from_store, replay_events_subscription,
};
use crate::store::{NewSessionRecord, Store, StoreError};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CreateSessionParams {
    pub agent: String,
    pub cwd: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_policy: Option<PermissionPolicy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_ttl_secs: Option<u64>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

#[derive(Debug, Error)]
pub enum ManagerError {
    #[error("unknown agent: {0}")]
    UnknownAgent(String),
    #[error("invalid input: {0}")]
    InvalidInput(String),
    #[error("session not found: {0}")]
    NotFound(String),
    #[error("session state conflict: {0}")]
    Conflict(String),
    #[error("maximum concurrent sessions reached ({max})")]
    CapacityReached { max: usize },
    #[error("internal error: {0}")]
    Internal(String),
}

impl From<StoreError> for ManagerError {
    fn from(err: StoreError) -> Self {
        match err {
            StoreError::NotFound(id) => Self::NotFound(id),
            other => Self::Internal(other.to_string()),
        }
    }
}

impl From<SessionError> for ManagerError {
    fn from(err: SessionError) -> Self {
        match err {
            SessionError::NotFound(id) => Self::NotFound(id),
            SessionError::PermissionNotFound(req_id) => {
                Self::NotFound(format!("permission request not found: {req_id}"))
            }
            SessionError::InvalidState(msg) | SessionError::Busy(msg) => Self::Conflict(msg),
            SessionError::Driver(DriverError::PermissionNotFound(req_id)) => {
                Self::NotFound(format!("permission request not found: {req_id}"))
            }
            SessionError::Driver(DriverError::Closed) => {
                Self::Conflict("session driver closed".to_string())
            }
            SessionError::Driver(other) => Self::Internal(other.to_string()),
            SessionError::Store(store_err) => Self::from(store_err),
            SessionError::Internal(msg) => Self::Internal(msg),
        }
    }
}

#[derive(Clone)]
pub struct SessionManager {
    config: ServerConfig,
    registry: Arc<RwLock<AgentRegistry>>,
    store: Store,
    driver: Arc<dyn AgentDriver>,
    active: Arc<Mutex<HashMap<String, SessionHandle>>>,
}

impl std::fmt::Debug for SessionManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionManager")
            .field("active_count", &self.active_count())
            .finish_non_exhaustive()
    }
}

impl SessionManager {
    /// Creates a new `SessionManager` and hydrates/cleans up stale active sessions from `store`.
    pub fn new(
        config: ServerConfig,
        registry: AgentRegistry,
        store: Store,
        driver: Arc<dyn AgentDriver>,
    ) -> Result<Self, ManagerError> {
        let stale = store.mark_stale_running_sessions_stopped("server restarted")?;
        if stale > 0 {
            tracing::info!(stale, "marked stale sessions from previous run as stopped");
        }
        Ok(Self {
            config,
            registry: Arc::new(RwLock::new(registry)),
            store,
            driver,
            active: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    pub fn update_registry(&self, registry: AgentRegistry) {
        if let Ok(mut guard) = self.registry.write() {
            *guard = registry;
        }
    }

    pub fn registry(&self) -> AgentRegistry {
        self.registry
            .read()
            .map(|g| g.clone())
            .unwrap_or_else(|e| e.into_inner().clone())
    }

    pub fn active_count(&self) -> usize {
        let Ok(mut guard) = self.active.lock() else {
            return 0;
        };
        guard.retain(|_, handle| !handle.is_finished());
        guard.len()
    }

    pub async fn create_session(
        &self,
        params: CreateSessionParams,
    ) -> Result<SessionDetail, ManagerError> {
        let agent_spec = {
            let guard = self
                .registry
                .read()
                .map_err(|_| ManagerError::Internal("agent registry lock poisoned".to_string()))?;
            guard
                .get(&params.agent)
                .cloned()
                .ok_or_else(|| ManagerError::UnknownAgent(params.agent.clone()))?
        };

        let abs_cwd = std::path::absolute(&params.cwd).map_err(|err| {
            ManagerError::InvalidInput(format!(
                "invalid working directory '{}': {err}",
                params.cwd.display()
            ))
        })?;
        if !abs_cwd.is_dir() {
            return Err(ManagerError::InvalidInput(format!(
                "working directory does not exist or is not a directory: {}",
                abs_cwd.display()
            )));
        }

        let permission_policy = params.permission_policy.unwrap_or_default();
        let idle_ttl_secs = params
            .idle_ttl_secs
            .unwrap_or(self.config.default_idle_ttl_secs);
        let session_id = Uuid::new_v4().to_string();

        let new_record = NewSessionRecord {
            id: session_id.clone(),
            agent: agent_spec.id.clone(),
            cwd: abs_cwd.to_string_lossy().into_owned(),
            state: SessionState::Starting,
            model: params.model.clone(),
            effort: params.effort.clone(),
            mode: params.mode.clone(),
            permission_policy,
            idle_ttl_secs,
        };

        let launch_cfg = DriverLaunchConfig {
            session_id: session_id.clone(),
            agent_spec,
            cwd: abs_cwd,
            model: params.model,
            effort: params.effort,
            mode: params.mode,
            permission_policy,
            permission_timeout_secs: self.config.default_permission_timeout_secs,
            env: params.env,
        };

        let (record, handle) = {
            let mut active = self
                .active
                .lock()
                .map_err(|_| ManagerError::Internal("active sessions lock poisoned".to_string()))?;
            active.retain(|_, h| !h.is_finished());
            if active.len() >= self.config.max_concurrent_sessions {
                return Err(ManagerError::CapacityReached {
                    max: self.config.max_concurrent_sessions,
                });
            }

            let record = self.store.insert_session(&new_record)?;
            let handle = SessionHandle::spawn(
                record.clone(),
                launch_cfg,
                self.store.clone(),
                Arc::clone(&self.driver),
                idle_ttl_secs,
            );
            active.insert(session_id.clone(), handle.clone());
            (record, handle)
        };

        // Reap finished session handle asynchronously so active_count stays accurate.
        let active_weak = Arc::downgrade(&self.active);
        let sid = session_id;
        let watch_handle = handle;
        tokio::spawn(async move {
            watch_handle.wait_finished().await;
            if let Some(active) = active_weak.upgrade()
                && let Ok(mut guard) = active.lock()
                && guard.get(&sid).is_some_and(SessionHandle::is_finished)
            {
                guard.remove(&sid);
            }
        });

        let mut snapshot = ProgressSnapshot::default();
        snapshot.state = record.state;
        Ok(SessionDetail {
            record,
            snapshot,
            queued_prompts: 0,
        })
    }

    pub async fn list_sessions(
        &self,
        state_filter: Option<SessionState>,
    ) -> Result<Vec<SessionDetail>, ManagerError> {
        let records = self.store.list_sessions(None)?;
        let active_handles: HashMap<String, SessionHandle> = {
            let mut guard = self
                .active
                .lock()
                .map_err(|_| ManagerError::Internal("active sessions lock poisoned".to_string()))?;
            guard.retain(|_, h| !h.is_finished());
            guard.clone()
        };

        let mut details = Vec::with_capacity(records.len());
        for record in records {
            let detail = if let Some(handle) = active_handles.get(&record.id) {
                match handle.detail().await {
                    Ok(detail) => detail,
                    Err(_) => load_detail_from_store(&self.store, &record.id)?,
                }
            } else {
                load_detail_from_store(&self.store, &record.id)?
            };

            if let Some(filter) = state_filter
                && detail.record.state != filter
            {
                continue;
            }
            details.push(detail);
        }

        Ok(details)
    }

    pub async fn get_session(&self, id: &str) -> Result<SessionDetail, ManagerError> {
        if let Some(handle) = self.get_active_handle(id)?
            && let Ok(detail) = handle.detail().await
        {
            return Ok(detail);
        }
        load_detail_from_store(&self.store, id).map_err(ManagerError::from)
    }

    pub async fn send_prompt(
        &self,
        id: &str,
        prompt: String,
        allow_queue: bool,
    ) -> Result<PromptEnqueueResult, ManagerError> {
        if let Some(handle) = self.get_active_handle(id)? {
            return handle
                .send_prompt(prompt, allow_queue)
                .await
                .map_err(ManagerError::from);
        }

        let record = self
            .store
            .get_session(id)?
            .ok_or_else(|| ManagerError::NotFound(id.to_string()))?;
        Err(ManagerError::Conflict(format!(
            "session '{id}' is in state '{}' and cannot accept prompts",
            record.state
        )))
    }

    pub async fn cancel_session(&self, id: &str) -> Result<(), ManagerError> {
        if let Some(handle) = self.get_active_handle(id)? {
            return handle.cancel().await.map_err(ManagerError::from);
        }

        let record = self
            .store
            .get_session(id)?
            .ok_or_else(|| ManagerError::NotFound(id.to_string()))?;
        Err(ManagerError::Conflict(format!(
            "session '{id}' is in state '{}' and cannot be cancelled",
            record.state
        )))
    }

    pub async fn answer_permission(
        &self,
        id: &str,
        req_id: &str,
        decision: PermissionDecision,
    ) -> Result<(), ManagerError> {
        if let Some(handle) = self.get_active_handle(id)? {
            return handle
                .answer_permission(req_id.to_string(), decision)
                .await
                .map_err(ManagerError::from);
        }

        let record = self
            .store
            .get_session(id)?
            .ok_or_else(|| ManagerError::NotFound(id.to_string()))?;
        Err(ManagerError::Conflict(format!(
            "session '{id}' is in state '{}' and cannot answer permissions",
            record.state
        )))
    }

    pub async fn list_events(
        &self,
        id: &str,
        after_seq: u64,
        limit: usize,
        include_raw: bool,
    ) -> Result<Vec<Event>, ManagerError> {
        if self.store.get_session(id)?.is_none() {
            return Err(ManagerError::NotFound(id.to_string()));
        }
        Ok(self
            .store
            .list_events(id, after_seq, limit, include_raw)?)
    }

    pub async fn subscribe_events(
        &self,
        id: &str,
        after_seq: u64,
    ) -> Result<SessionSubscription, ManagerError> {
        if let Some(handle) = self.get_active_handle(id)?
            && let Ok(sub) = handle.subscribe_from(after_seq).await
        {
            return Ok(sub);
        }

        if self.store.get_session(id)?.is_none() {
            return Err(ManagerError::NotFound(id.to_string()));
        }

        Ok(replay_events_subscription(
            self.store.clone(),
            id.to_string(),
            after_seq,
        ))
    }

    pub async fn stop_and_delete_session(
        &self,
        id: &str,
        purge: bool,
    ) -> Result<(), ManagerError> {
        let active_handle = {
            let mut guard = self
                .active
                .lock()
                .map_err(|_| ManagerError::Internal("active sessions lock poisoned".to_string()))?;
            guard.remove(id)
        };

        if let Some(handle) = active_handle {
            let _ = handle.stop("session stopped").await;
        } else if self.store.get_session(id)?.is_none() {
            return Err(ManagerError::NotFound(id.to_string()));
        }

        if purge {
            self.store.delete_session(id)?;
        }

        Ok(())
    }

    /// Gracefully stops all active sessions and waits for their drivers/actors to exit.
    pub async fn shutdown(&self) {
        let handles: Vec<SessionHandle> = {
            let Ok(mut guard) = self.active.lock() else {
                return;
            };
            guard.drain().map(|(_, handle)| handle).collect()
        };

        for handle in handles {
            let _ = handle.stop("server shutdown").await;
        }
    }

    fn get_active_handle(&self, id: &str) -> Result<Option<SessionHandle>, ManagerError> {
        let mut guard = self
            .active
            .lock()
            .map_err(|_| ManagerError::Internal("active sessions lock poisoned".to_string()))?;
        match guard.get(id) {
            Some(handle) if !handle.is_finished() => Ok(Some(handle.clone())),
            Some(_) => {
                guard.remove(id);
                Ok(None)
            }
            None => Ok(None),
        }
    }
}
