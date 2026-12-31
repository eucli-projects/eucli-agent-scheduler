mod process_control;

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, Weak};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;
use tokio::sync::Mutex as AsyncMutex;
use uuid::Uuid;

use crate::attachments::{AttachmentError, AttachmentStore};
use crate::config::ServerConfig;
use crate::driver::{
    AgentDriver, DriverContentBlock, DriverError, DriverLaunchConfig, PermissionDecision,
};
use crate::event::{
    ElicitationSubmission, Event, EventBody, PermissionPolicy, ProgressSnapshot, PromptInputBlock,
    SessionState, StoredContentBlock,
};
use crate::plugin::host::{PluginHealth, PluginHost, PluginHostError, PluginSummary};
use crate::session::{
    PromptEnqueueResult, SessionDetail, SessionError, SessionHandle, SessionSubscription,
    SteerResult, format_config_value, load_detail_from_store, replay_events_subscription,
};
use crate::store::{NewSessionRecord, Store, StoreError};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CreateSessionParams {
    #[serde(alias = "agent")]
    pub plugin_id: String,
    pub cwd: PathBuf,
    #[serde(default)]
    pub options: BTreeMap<String, Value>,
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

impl CreateSessionParams {
    /// Merges optional legacy shorthands (`model`, `effort`, `mode`) into
    /// `options` when the corresponding key is not already present.
    pub fn resolved_options(&self) -> BTreeMap<String, Value> {
        let mut merged = self.options.clone();
        for (key, shorthand) in [
            ("model", &self.model),
            ("effort", &self.effort),
            ("mode", &self.mode),
        ] {
            if !merged.contains_key(key)
                && let Some(val) = shorthand
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            {
                merged.insert(key.to_string(), Value::String(val.to_string()));
            }
        }
        merged
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ResumeSessionParams {
    #[serde(default)]
    pub options: BTreeMap<String, Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_policy: Option<PermissionPolicy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_ttl_secs: Option<u64>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UpdateSessionParams {
    #[serde(default)]
    pub options: BTreeMap<String, Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_policy: Option<PermissionPolicy>,
}

#[derive(Debug, Error)]
pub enum ManagerError {
    #[error("unknown plugin: {0}")]
    UnknownPlugin(String),
    #[error("plugin unavailable: {0}")]
    PluginUnavailable(String),
    #[error("plugin process error: {0}")]
    PluginProcess(String),
    #[error("unsupported capability: {0}")]
    UnsupportedCapability(String),
    #[error("attachment error: {0}")]
    Attachment(#[from] AttachmentError),
    #[error("invalid input: {0}")]
    InvalidInput(String),
    #[error("session not found: {0}")]
    NotFound(String),
    #[error("session state conflict: {0}")]
    Conflict(String),
    #[error("internal error: {0}")]
    Internal(String),
}

impl From<PluginHostError> for ManagerError {
    fn from(err: PluginHostError) -> Self {
        match err {
            PluginHostError::NotFound(id) => Self::UnknownPlugin(id),
            PluginHostError::Disabled(id) => {
                Self::PluginUnavailable(format!("plugin '{id}' is disabled"))
            }
            PluginHostError::Unavailable { plugin_id, reason } => {
                Self::PluginUnavailable(format!("plugin '{plugin_id}' is unavailable: {reason}"))
            }
            PluginHostError::UnderMaintenance(id) => {
                Self::Conflict(format!("plugin '{id}' is currently under maintenance"))
            }
            PluginHostError::Manifest { .. } => Self::InvalidInput(err.to_string()),
            PluginHostError::Process(proc_err) => Self::PluginProcess(proc_err.to_string()),
            PluginHostError::Io { .. } | PluginHostError::Json { .. } => {
                Self::Internal(err.to_string())
            }
        }
    }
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
            SessionError::PermissionNotFound(req_id)
            | SessionError::Driver(DriverError::PermissionNotFound(req_id)) => {
                Self::NotFound(format!("permission request not found: {req_id}"))
            }
            SessionError::ElicitationNotFound(req_id)
            | SessionError::Driver(DriverError::ElicitationNotFound(req_id)) => {
                Self::NotFound(format!("elicitation request not found: {req_id}"))
            }
            SessionError::UnsupportedCapability(msg)
            | SessionError::Driver(DriverError::UnsupportedCapability(msg)) => {
                Self::UnsupportedCapability(msg)
            }
            SessionError::InvalidInput(msg)
            | SessionError::Driver(DriverError::InvalidInput(msg)) => Self::InvalidInput(msg),
            SessionError::InvalidState(msg)
            | SessionError::Busy(msg)
            | SessionError::Driver(DriverError::InvalidState(msg)) => Self::Conflict(msg),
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
struct ActiveSession {
    plugin_id: String,
    handle: SessionHandle,
}

#[derive(Clone)]
pub struct SessionManager {
    config: ServerConfig,
    plugin_host: PluginHost,
    attachments: AttachmentStore,
    store: Store,
    driver: Arc<dyn AgentDriver>,
    active: Arc<Mutex<HashMap<String, ActiveSession>>>,
    resume_locks: Arc<Mutex<HashMap<String, Weak<AsyncMutex<()>>>>>,
}

impl std::fmt::Debug for SessionManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionManager")
            .field("active_count", &self.active_count())
            .finish_non_exhaustive()
    }
}

impl SessionManager {
    /// Creates a new `SessionManager` and hydrates stale active sessions from `store`.
    pub fn new(
        config: ServerConfig,
        plugin_host: PluginHost,
        attachments: AttachmentStore,
        store: Store,
        driver: Arc<dyn AgentDriver>,
    ) -> Result<Self, ManagerError> {
        let stale = store.mark_stale_running_sessions_stopped("server restarted")?;
        if stale > 0 {
            tracing::info!(stale, "marked stale sessions from previous run as stopped");
        }
        Ok(Self {
            config,
            plugin_host,
            attachments,
            store,
            driver,
            active: Arc::new(Mutex::new(HashMap::new())),
            resume_locks: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    pub fn plugin_host(&self) -> &PluginHost {
        &self.plugin_host
    }

    pub fn attachments(&self) -> &AttachmentStore {
        &self.attachments
    }

    pub fn store(&self) -> &Store {
        &self.store
    }

    pub fn active_count(&self) -> usize {
        let Ok(mut guard) = self.active.lock() else {
            return 0;
        };
        guard.retain(|_, entry| !entry.handle.is_finished());
        guard.len()
    }

    pub async fn create_session(
        &self,
        params: CreateSessionParams,
    ) -> Result<SessionDetail, ManagerError> {
        self.create_session_for_owner(params, None).await
    }

    pub async fn create_session_for_owner(
        &self,
        params: CreateSessionParams,
        owner_key_id: Option<String>,
    ) -> Result<SessionDetail, ManagerError> {
        let plugin = self.require_ready_plugin(&params.plugin_id)?;
        let abs_cwd = validate_cwd(&params.cwd)?;
        let options = params.resolved_options();
        let permission_policy = params.permission_policy.unwrap_or_default();
        let idle_ttl_secs = params
            .idle_ttl_secs
            .unwrap_or(self.config.default_idle_ttl_secs);
        let session_id = Uuid::new_v4().to_string();

        let new_record = NewSessionRecord {
            id: session_id.clone(),
            plugin_id: plugin.id.clone(),
            cwd: abs_cwd.to_string_lossy().into_owned(),
            state: SessionState::Starting,
            options: options.clone(),
            permission_policy,
            idle_ttl_secs,
            owner_key_id,
        };
        let launch_cfg = DriverLaunchConfig {
            session_id: session_id.clone(),
            plugin_id: plugin.id.clone(),
            cwd: abs_cwd,
            resume: false,
            external_session_id: None,
            options,
            permission_policy,
            permission_timeout_secs: self.config.default_permission_timeout_secs,
            elicitation_timeout_secs: self.config.default_elicitation_timeout_secs,
            env: params.env,
        };

        let (record, handle) = {
            let mut active = self.lock_active()?;
            active.retain(|_, entry| !entry.handle.is_finished());

            let record = self.store.insert_session(&new_record)?;
            let handle = SessionHandle::spawn(
                record.clone(),
                launch_cfg,
                self.store.clone(),
                Arc::clone(&self.driver),
                idle_ttl_secs,
            );
            active.insert(
                session_id.clone(),
                ActiveSession {
                    plugin_id: plugin.id,
                    handle: handle.clone(),
                },
            );
            (record, handle)
        };

        self.spawn_reaper(session_id, handle);

        let mut snapshot = ProgressSnapshot::default();
        snapshot.state = record.state;
        Ok(SessionDetail {
            record,
            snapshot,
            queued_prompts: 0,
        })
    }

    pub async fn resume_session(
        &self,
        session_id: &str,
        params: ResumeSessionParams,
    ) -> Result<SessionDetail, ManagerError> {
        let _resume_guard = self.session_resume_lock(session_id)?.lock_owned().await;
        let handle = self.spawn_resumed_session_locked(session_id, params)?;
        match handle.detail().await {
            Ok(detail) => Ok(detail),
            Err(_) => load_detail_from_store(&self.store, session_id).map_err(ManagerError::from),
        }
    }

    fn spawn_resumed_session_locked(
        &self,
        session_id: &str,
        params: ResumeSessionParams,
    ) -> Result<SessionHandle, ManagerError> {
        if self.get_active_entry(session_id)?.is_some() {
            return Err(ManagerError::Conflict(format!(
                "session '{session_id}' is already active"
            )));
        }

        let mut record = self
            .store
            .get_session(session_id)?
            .ok_or_else(|| ManagerError::NotFound(session_id.to_string()))?;

        let plugin = self.require_ready_plugin(&record.plugin_id)?;
        if !plugin.capabilities.resume {
            return Err(ManagerError::UnsupportedCapability(format!(
                "plugin '{}' does not support resuming stopped sessions",
                record.plugin_id
            )));
        }
        if record
            .external_session_id
            .as_deref()
            .is_none_or(|id| id.trim().is_empty())
        {
            return Err(ManagerError::Conflict(format!(
                "session '{session_id}' has no external_session_id and cannot be resumed"
            )));
        }

        let abs_cwd = validate_cwd(&PathBuf::from(&record.cwd))?;
        let has_option_updates = !params.options.is_empty();
        let mut merged_options = record.options.clone();
        merged_options.extend(params.options);
        let permission_policy = params.permission_policy.unwrap_or(record.permission_policy);
        let idle_ttl_secs = params.idle_ttl_secs.unwrap_or(record.idle_ttl_secs);

        let launch_cfg = DriverLaunchConfig {
            session_id: record.id.clone(),
            plugin_id: record.plugin_id.clone(),
            cwd: abs_cwd,
            resume: true,
            external_session_id: record.external_session_id.clone(),
            options: merged_options.clone(),
            permission_policy,
            permission_timeout_secs: self.config.default_permission_timeout_secs,
            elicitation_timeout_secs: self.config.default_elicitation_timeout_secs,
            env: params.env,
        };

        let handle = {
            let mut active = self.lock_active()?;
            active.retain(|_, entry| !entry.handle.is_finished());
            if active.contains_key(session_id) {
                return Err(ManagerError::Conflict(format!(
                    "session '{session_id}' is already active"
                )));
            }
            if has_option_updates {
                self.store
                    .update_session_options(session_id, &merged_options)?;
                record.options = merged_options;
            }
            let handle = SessionHandle::spawn(
                record.clone(),
                launch_cfg,
                self.store.clone(),
                Arc::clone(&self.driver),
                idle_ttl_secs,
            );
            active.insert(
                session_id.to_string(),
                ActiveSession {
                    plugin_id: record.plugin_id,
                    handle: handle.clone(),
                },
            );
            handle
        };

        self.spawn_reaper(session_id.to_string(), handle.clone());
        Ok(handle)
    }

    pub fn resolve_prompt_blocks(
        &self,
        plugin_id: &str,
        blocks: Vec<PromptInputBlock>,
    ) -> Result<(Vec<StoredContentBlock>, Vec<DriverContentBlock>), ManagerError> {
        if blocks.is_empty() {
            return Err(ManagerError::InvalidInput(
                "prompt must contain at least one content block".to_string(),
            ));
        }

        let has_image = blocks.iter().any(|b| {
            matches!(
                b,
                PromptInputBlock::Image { .. } | PromptInputBlock::ImageAttachment { .. }
            )
        });
        if has_image {
            let plugin = self
                .plugin_host
                .get_plugin(plugin_id)
                .ok_or_else(|| ManagerError::UnknownPlugin(plugin_id.to_string()))?;
            if !plugin.capabilities.multimodal_image {
                return Err(ManagerError::UnsupportedCapability(format!(
                    "plugin '{plugin_id}' does not support multimodal image input"
                )));
            }
        }

        let mut stored_blocks = Vec::with_capacity(blocks.len());
        let mut driver_blocks = Vec::with_capacity(blocks.len());
        for block in blocks {
            match block {
                PromptInputBlock::Text { text } => {
                    if text.trim().is_empty() {
                        continue;
                    }
                    stored_blocks.push(StoredContentBlock::Text { text: text.clone() });
                    driver_blocks.push(DriverContentBlock::Text { text });
                }
                PromptInputBlock::Image {
                    mime_type,
                    data_base64,
                    filename,
                } => {
                    let stored = self
                        .attachments
                        .put_base64(&mime_type, &data_base64, filename)?;
                    self.store.upsert_attachment_record(&stored)?;
                    stored_blocks.push(StoredContentBlock::Image {
                        attachment_id: stored.id,
                        mime_type: stored.mime_type.clone(),
                        size_bytes: stored.size_bytes,
                        filename: stored.filename.clone(),
                    });
                    driver_blocks.push(DriverContentBlock::Image {
                        mime_type: stored.mime_type,
                        data_base64: data_base64.trim().to_string(),
                        filename: stored.filename,
                    });
                }
                PromptInputBlock::ImageAttachment { attachment_id } => {
                    let (meta, data_base64) = self.attachments.read_base64(&attachment_id)?;
                    self.store.upsert_attachment_record(&meta)?;
                    stored_blocks.push(StoredContentBlock::Image {
                        attachment_id: meta.id,
                        mime_type: meta.mime_type.clone(),
                        size_bytes: meta.size_bytes,
                        filename: meta.filename.clone(),
                    });
                    driver_blocks.push(DriverContentBlock::Image {
                        mime_type: meta.mime_type,
                        data_base64,
                        filename: meta.filename,
                    });
                }
                PromptInputBlock::Resource {
                    uri,
                    mime_type,
                    text,
                } => {
                    if uri.trim().is_empty() {
                        return Err(ManagerError::InvalidInput(
                            "resource block uri must not be empty".to_string(),
                        ));
                    }
                    stored_blocks.push(StoredContentBlock::Resource {
                        uri: uri.clone(),
                        mime_type: mime_type.clone(),
                        text: text.clone(),
                    });
                    driver_blocks.push(DriverContentBlock::Resource {
                        uri,
                        mime_type,
                        text,
                    });
                }
            }
        }

        if stored_blocks.is_empty() {
            return Err(ManagerError::InvalidInput(
                "prompt must contain at least one non-empty content block".to_string(),
            ));
        }
        Ok((stored_blocks, driver_blocks))
    }

    pub async fn send_prompt(
        &self,
        session_id: &str,
        blocks: Vec<PromptInputBlock>,
        allow_queue: bool,
    ) -> Result<PromptEnqueueResult, ManagerError> {
        if let Some(entry) = self.get_active_entry(session_id)?
            && entry.handle.is_ready()
        {
            let (stored_blocks, driver_blocks) =
                self.resolve_prompt_blocks(&entry.plugin_id, blocks)?;
            return entry
                .handle
                .prompt(stored_blocks, driver_blocks, allow_queue)
                .await
                .map_err(ManagerError::from);
        }

        let _resume_guard = self.session_resume_lock(session_id)?.lock_owned().await;
        if let Some(entry) = self.get_active_entry(session_id)? {
            let (stored_blocks, driver_blocks) =
                self.resolve_prompt_blocks(&entry.plugin_id, blocks)?;
            return entry
                .handle
                .prompt(stored_blocks, driver_blocks, allow_queue)
                .await
                .map_err(ManagerError::from);
        }

        let record = self
            .store
            .get_session(session_id)?
            .ok_or_else(|| ManagerError::NotFound(session_id.to_string()))?;
        if !matches!(record.state, SessionState::Stopped | SessionState::Error) {
            return Err(ManagerError::Conflict(format!(
                "session '{session_id}' is in state '{}' and cannot accept prompts",
                record.state
            )));
        }

        let plugin = self.require_ready_plugin(&record.plugin_id)?;
        if !plugin.capabilities.resume {
            return Err(ManagerError::UnsupportedCapability(format!(
                "plugin '{}' does not support resuming stopped sessions",
                record.plugin_id
            )));
        }
        if record
            .external_session_id
            .as_deref()
            .is_none_or(|id| id.trim().is_empty())
        {
            return Err(ManagerError::Conflict(format!(
                "session '{session_id}' has no external_session_id and cannot be resumed"
            )));
        }

        let (stored_blocks, driver_blocks) =
            self.resolve_prompt_blocks(&record.plugin_id, blocks)?;
        let handle =
            self.spawn_resumed_session_locked(session_id, ResumeSessionParams::default())?;
        if let Err(err) = handle.wait_ready().await {
            handle.wait_finished().await;
            let _ = self.get_active_entry(session_id);
            return Err(ManagerError::from(err));
        }

        handle
            .prompt(stored_blocks, driver_blocks, allow_queue)
            .await
            .map_err(ManagerError::from)
    }

    pub async fn steer_session(
        &self,
        session_id: &str,
        blocks: Vec<PromptInputBlock>,
    ) -> Result<SteerResult, ManagerError> {
        let entry = self.require_active_entry(session_id, "be steered")?;
        let plugin = self
            .plugin_host
            .get_plugin(&entry.plugin_id)
            .ok_or_else(|| ManagerError::UnknownPlugin(entry.plugin_id.clone()))?;
        if !plugin.capabilities.steering {
            return Err(ManagerError::UnsupportedCapability(format!(
                "plugin '{}' does not support steering",
                entry.plugin_id
            )));
        }

        let (stored_blocks, driver_blocks) =
            self.resolve_prompt_blocks(&entry.plugin_id, blocks)?;
        entry
            .handle
            .steer(stored_blocks, driver_blocks)
            .await
            .map_err(ManagerError::from)
    }

    pub async fn update_session(
        &self,
        id: &str,
        params: UpdateSessionParams,
    ) -> Result<SessionDetail, ManagerError> {
        if params.options.is_empty() && params.permission_policy.is_none() {
            return Err(ManagerError::InvalidInput(
                "update must provide at least one option or permission_policy".to_string(),
            ));
        }
        if let Some(entry) = self.get_active_entry(id)? {
            return entry
                .handle
                .update_session(params.options, params.permission_policy)
                .await
                .map_err(ManagerError::from);
        }

        let record = self
            .store
            .get_session(id)?
            .ok_or_else(|| ManagerError::NotFound(id.to_string()))?;
        let old_options = record.options.clone();
        let old_policy = record.permission_policy;

        let mut merged_options = record.options;
        merged_options.extend(params.options);
        let new_policy = params.permission_policy.unwrap_or(old_policy);

        self.store
            .update_session_settings(id, &merged_options, new_policy)?;

        for (option, val) in &merged_options {
            if old_options.get(option) != Some(val) {
                self.store.append_event(
                    id,
                    None,
                    EventBody::ConfigChanged {
                        option: option.clone(),
                        value: format_config_value(val),
                    },
                    None,
                )?;
            }
        }
        if new_policy != old_policy {
            self.store.append_event(
                id,
                None,
                EventBody::ConfigChanged {
                    option: "permission_policy".to_string(),
                    value: new_policy.as_str().to_string(),
                },
                None,
            )?;
        }

        load_detail_from_store(&self.store, id).map_err(ManagerError::from)
    }

    pub async fn cancel_session(&self, id: &str) -> Result<(), ManagerError> {
        let entry = self.require_active_entry(id, "be cancelled")?;
        entry.handle.cancel().await.map_err(ManagerError::from)
    }

    pub async fn answer_permission(
        &self,
        id: &str,
        req_id: &str,
        decision: PermissionDecision,
    ) -> Result<(), ManagerError> {
        let entry = self.require_active_entry(id, "answer permissions")?;
        entry
            .handle
            .answer_permission(req_id.to_string(), decision)
            .await
            .map_err(ManagerError::from)
    }

    pub async fn answer_elicitation(
        &self,
        session_id: &str,
        request_id: &str,
        submission: ElicitationSubmission,
    ) -> Result<(), ManagerError> {
        let entry = self.require_active_entry(session_id, "answer elicitations")?;
        entry
            .handle
            .answer_elicitation(request_id.to_string(), submission)
            .await
            .map_err(ManagerError::from)
    }

    pub async fn list_sessions(
        &self,
        state_filter: Option<SessionState>,
    ) -> Result<Vec<SessionDetail>, ManagerError> {
        self.list_sessions_for_owner(state_filter, None).await
    }

    pub async fn list_sessions_for_owner(
        &self,
        state_filter: Option<SessionState>,
        owner_key_id: Option<&str>,
    ) -> Result<Vec<SessionDetail>, ManagerError> {
        let records = self.store.list_sessions_by_owner(None, owner_key_id)?;
        let active_handles: HashMap<String, SessionHandle> = {
            let mut guard = self.lock_active()?;
            guard.retain(|_, entry| !entry.handle.is_finished());
            guard
                .iter()
                .map(|(id, entry)| (id.clone(), entry.handle.clone()))
                .collect()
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
            if state_filter.is_some_and(|filter| detail.record.state != filter) {
                continue;
            }
            details.push(detail);
        }
        Ok(details)
    }

    pub fn get_session_record(
        &self,
        id: &str,
    ) -> Result<crate::store::SessionRecord, ManagerError> {
        self.store
            .get_session(id)?
            .ok_or_else(|| ManagerError::NotFound(id.to_string()))
    }

    pub async fn get_session(&self, id: &str) -> Result<SessionDetail, ManagerError> {
        if let Some(entry) = self.get_active_entry(id)?
            && let Ok(detail) = entry.handle.detail().await
        {
            return Ok(detail);
        }
        load_detail_from_store(&self.store, id).map_err(ManagerError::from)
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
        Ok(self.store.list_events(id, after_seq, limit, include_raw)?)
    }

    pub async fn subscribe_events(
        &self,
        id: &str,
        after_seq: u64,
    ) -> Result<SessionSubscription, ManagerError> {
        if let Some(entry) = self.get_active_entry(id)?
            && let Ok(sub) = entry.handle.subscribe_from(after_seq).await
        {
            return Ok(sub);
        }
        if self.store.get_session(id)?.is_none() {
            return Err(ManagerError::NotFound(id.to_string()));
        }
        Ok(replay_events_subscription(
            &self.store,
            id.to_string(),
            after_seq,
            None,
        ))
    }

    pub async fn delete_session(&self, id: &str, purge: bool) -> Result<(), ManagerError> {
        let active_handle = self.lock_active()?.remove(id).map(|entry| entry.handle);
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

    /// Stops all active sessions belonging to `plugin_id` and waits for them to finish.
    pub async fn drain_sessions_for_plugin(&self, plugin_id: &str) -> Result<usize, ManagerError> {
        self.drain_session_ids_for_plugin(plugin_id)
            .await
            .map(|ids| ids.len())
    }

    /// Gracefully stops all active sessions and waits for their drivers/actors to exit.
    pub async fn shutdown(&self) {
        let handles: Vec<SessionHandle> = {
            let Ok(mut guard) = self.active.lock() else {
                return;
            };
            guard.drain().map(|(_, entry)| entry.handle).collect()
        };
        for handle in handles {
            let _ = handle.stop("server shutdown").await;
        }
    }

    fn require_ready_plugin(&self, plugin_id: &str) -> Result<PluginSummary, ManagerError> {
        let summary = self
            .plugin_host
            .get_plugin(plugin_id)
            .ok_or_else(|| ManagerError::UnknownPlugin(plugin_id.to_string()))?;
        if !summary.enabled {
            return Err(ManagerError::PluginUnavailable(format!(
                "plugin '{plugin_id}' is disabled"
            )));
        }
        match &summary.health {
            PluginHealth::Ready => Ok(summary),
            PluginHealth::Disabled => Err(ManagerError::PluginUnavailable(format!(
                "plugin '{plugin_id}' is disabled"
            ))),
            PluginHealth::Unavailable { reason } => Err(ManagerError::PluginUnavailable(format!(
                "plugin '{plugin_id}' is unavailable: {reason}"
            ))),
        }
    }

    fn require_active_entry(&self, id: &str, action: &str) -> Result<ActiveSession, ManagerError> {
        if let Some(entry) = self.get_active_entry(id)? {
            return Ok(entry);
        }
        let record = self
            .store
            .get_session(id)?
            .ok_or_else(|| ManagerError::NotFound(id.to_string()))?;
        Err(ManagerError::Conflict(format!(
            "session '{id}' is in state '{}' and cannot {action}",
            record.state
        )))
    }

    fn session_resume_lock(&self, session_id: &str) -> Result<Arc<AsyncMutex<()>>, ManagerError> {
        let mut locks = self
            .resume_locks
            .lock()
            .map_err(|_| ManagerError::Internal("session resume locks poisoned".to_string()))?;
        locks.retain(|_, weak| weak.strong_count() > 0);
        if let Some(existing) = locks.get(session_id).and_then(Weak::upgrade) {
            return Ok(existing);
        }
        let lock = Arc::new(AsyncMutex::new(()));
        locks.insert(session_id.to_string(), Arc::downgrade(&lock));
        Ok(lock)
    }

    fn lock_active(&self) -> Result<MutexGuard<'_, HashMap<String, ActiveSession>>, ManagerError> {
        self.active
            .lock()
            .map_err(|_| ManagerError::Internal("active sessions lock poisoned".to_string()))
    }

    fn get_active_entry(&self, id: &str) -> Result<Option<ActiveSession>, ManagerError> {
        let mut guard = self.lock_active()?;
        match guard.get(id) {
            Some(entry) if !entry.handle.is_finished() => Ok(Some(entry.clone())),
            Some(_) => {
                guard.remove(id);
                Ok(None)
            }
            None => Ok(None),
        }
    }

    fn spawn_reaper(&self, session_id: String, handle: SessionHandle) {
        let active_weak = Arc::downgrade(&self.active);
        tokio::spawn(async move {
            handle.wait_finished().await;
            if let Some(active) = active_weak.upgrade()
                && let Ok(mut guard) = active.lock()
                && guard
                    .get(&session_id)
                    .is_some_and(|entry| entry.handle.is_finished())
            {
                guard.remove(&session_id);
            }
        });
    }
}

fn validate_cwd(cwd: &Path) -> Result<PathBuf, ManagerError> {
    let abs_cwd = std::path::absolute(cwd).map_err(|err| {
        ManagerError::InvalidInput(format!(
            "invalid working directory '{}': {err}",
            cwd.display()
        ))
    })?;
    if !abs_cwd.is_dir() {
        return Err(ManagerError::InvalidInput(format!(
            "working directory does not exist or is not a directory: {}",
            abs_cwd.display()
        )));
    }
    Ok(abs_cwd)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn create_session_params_merges_shorthands_without_overriding_options() {
        let params: CreateSessionParams = serde_json::from_value(json!({
            "agent": "mock-plugin",
            "cwd": "/tmp",
            "options": { "model": "explicit-model", "custom": 42 },
            "model": "shorthand-model",
            "effort": "high",
            "mode": "plan"
        }))
        .unwrap();

        assert_eq!(params.plugin_id, "mock-plugin");
        let resolved = params.resolved_options();
        assert_eq!(resolved.get("model"), Some(&json!("explicit-model")));
        assert_eq!(resolved.get("effort"), Some(&json!("high")));
        assert_eq!(resolved.get("mode"), Some(&json!("plan")));
        assert_eq!(resolved.get("custom"), Some(&json!(42)));
    }
}
