use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock, Weak};
use std::time::Duration;

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;
use thiserror::Error;
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};
use uuid::Uuid;

use crate::event::{OptionCategory, OptionChoice, OptionDescriptor, OptionType, now_rfc3339};
use crate::plugin::manifest::{
    HostingSpec, LoadedPluginConfig, ManifestError, PluginCapabilities, PluginCurrentRecord,
    PluginManifest, PluginStateRecord, RestartPolicy, StartPolicy, UpstreamCompatibilitySpec,
    load_default_and_merge_config, resolve_current_binary, validate_config_against_schema,
    validate_manifest, validate_plugin_id,
};
use crate::plugin::process::{
    DEFAULT_CONTROL_RPC_TIMEOUT, DEFAULT_HANDSHAKE_TIMEOUT, DEFAULT_MIGRATION_TIMEOUT,
    PluginProcessConfig, PluginProcessError, PluginProcessHandle, run_plugin_migration,
};
use crate::plugin::protocol::WireOptionDescriptor;

const FALLBACK_STOP_TIMEOUT: Duration = Duration::from_secs(5);
pub(super) type HostResult<T> = Result<T, PluginHostError>;
type ResolvedProcess = (
    Arc<PluginProcessHandle>,
    PluginManifest,
    BTreeMap<String, Value>,
);

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum PluginHealth {
    #[default]
    Ready,
    Disabled,
    Unavailable {
        reason: String,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PluginSummary {
    pub id: String,
    pub name: String,
    pub description: String,
    pub version: String,
    pub enabled: bool,
    pub running: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    pub health: PluginHealth,
    pub capabilities: PluginCapabilities,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upstream_compatibility: Option<UpstreamCompatibilitySpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hosting: Option<HostingSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub installed_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
    #[serde(default)]
    pub options: Vec<OptionDescriptor>,
    #[serde(default)]
    pub user_config: BTreeMap<String, Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_schema: Option<Value>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub default_config: BTreeMap<String, Value>,
}

#[derive(Debug, Error)]
pub enum PluginHostError {
    #[error("plugin not found: {0}")]
    NotFound(String),
    #[error("plugin '{0}' is disabled")]
    Disabled(String),
    #[error("plugin '{plugin_id}' is unavailable: {reason}")]
    Unavailable { plugin_id: String, reason: String },
    #[error("plugin '{0}' is currently under maintenance")]
    UnderMaintenance(String),
    #[error("invalid plugin manifest or configuration for '{plugin_id}': {source}")]
    Manifest {
        plugin_id: String,
        #[source]
        source: ManifestError,
    },
    #[error("plugin process error: {0}")]
    Process(#[from] PluginProcessError),
    #[error("I/O error at {}: {source}", path.display())]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("JSON error at {}: {source}", path.display())]
    Json {
        path: PathBuf,
        #[source]
        source: serde_json::Error,
    },
}

struct LoadedAsset {
    manifest: PluginManifest,
    version_dir: PathBuf,
    binary: PathBuf,
    default_config: BTreeMap<String, Value>,
    merged_config: BTreeMap<String, Value>,
}

#[derive(Default)]
pub(super) struct PluginEntry {
    pub(super) id: String,
    pub(super) name: String,
    description: String,
    version: String,
    enabled: bool,
    health: PluginHealth,
    source: Option<String>,
    installed_at: Option<String>,
    updated_at: Option<String>,
    user_config: BTreeMap<String, Value>,
    asset: Option<LoadedAsset>,
    live_capabilities: Option<PluginCapabilities>,
    cached_options: Vec<OptionDescriptor>,
    resident_process: Option<Arc<PluginProcessHandle>>,
    resident_started_once: bool,
    ephemeral_processes: Vec<Weak<PluginProcessHandle>>,
    op_lock: Arc<AsyncMutex<()>>,
}

impl PluginEntry {
    pub(super) fn alive_handles(&self) -> Vec<Arc<PluginProcessHandle>> {
        let mut handles: Vec<Arc<PluginProcessHandle>> = self
            .resident_process
            .iter()
            .filter(|h| h.is_alive())
            .cloned()
            .collect();
        handles.extend(
            self.ephemeral_processes
                .iter()
                .filter_map(Weak::upgrade)
                .filter(|h| h.is_alive()),
        );
        handles
    }

    fn summary(&self) -> PluginSummary {
        let active = self.alive_handles().into_iter().next();
        let (running, pid) = active.map_or((false, None), |h| (true, h.pid()));
        let capabilities = self
            .live_capabilities
            .clone()
            .or_else(|| self.asset.as_ref().map(|a| a.manifest.capabilities.clone()))
            .unwrap_or_default();
        PluginSummary {
            id: self.id.clone(),
            name: self.name.clone(),
            description: self.description.clone(),
            version: self.version.clone(),
            enabled: self.enabled,
            running,
            pid,
            health: self.health.clone(),
            capabilities,
            upstream_compatibility: self
                .asset
                .as_ref()
                .and_then(|a| a.manifest.upstream_compatibility.clone()),
            hosting: self.asset.as_ref().map(|a| a.manifest.hosting.clone()),
            source: self.source.clone(),
            installed_at: self.installed_at.clone(),
            updated_at: self.updated_at.clone(),
            options: self.cached_options.clone(),
            user_config: self.user_config.clone(),
            config_schema: self
                .asset
                .as_ref()
                .and_then(|a| a.manifest.config_schema.clone()),
            default_config: self
                .asset
                .as_ref()
                .map(|a| a.default_config.clone())
                .unwrap_or_default(),
        }
    }

    fn stop_timeout(&self) -> Duration {
        self.asset.as_ref().map_or(FALLBACK_STOP_TIMEOUT, |a| {
            Duration::from_millis(a.manifest.hosting.stop_timeout_ms)
        })
    }

    fn is_boot_ready(&self) -> bool {
        self.enabled
            && self.health == PluginHealth::Ready
            && self.asset.as_ref().is_some_and(|a| {
                a.manifest.hosting.resident && a.manifest.hosting.start == StartPolicy::Boot
            })
    }

    pub(super) fn take_handles(&mut self) -> (Vec<Arc<PluginProcessHandle>>, Duration) {
        let mut list: Vec<_> = self.resident_process.take().into_iter().collect();
        list.extend(
            self.ephemeral_processes
                .drain(..)
                .filter_map(|w| w.upgrade()),
        );
        self.resident_started_once = false;
        (list, self.stop_timeout())
    }

    fn record_ready(&mut self, handle: &PluginProcessHandle, overwrite_opts: bool) {
        self.live_capabilities = Some(handle.ready_info().capabilities.clone());
        if overwrite_opts
            || (self.cached_options.is_empty() && !handle.ready_info().options.is_empty())
        {
            self.cached_options = handle
                .ready_info()
                .options
                .iter()
                .cloned()
                .map(wire_option_to_domain)
                .collect();
        }
    }
}

pub(super) struct HostInner {
    data_dir: PathBuf,
    host_version: String,
    heartbeat_interval: Duration,
    heartbeat_timeout: Duration,
    pub(super) entries: RwLock<HashMap<String, PluginEntry>>,
    maintenance_locks: RwLock<HashSet<String>>,
}

pub struct PluginMaintenanceGuard {
    plugin_id: String,
    inner: Arc<HostInner>,
}
impl PluginMaintenanceGuard {
    pub fn plugin_id(&self) -> &str {
        &self.plugin_id
    }
}
impl Drop for PluginMaintenanceGuard {
    fn drop(&mut self) {
        if let Ok(mut locks) = self.inner.maintenance_locks.write() {
            locks.remove(&self.plugin_id);
        }
    }
}

#[derive(Clone)]
pub struct PluginHost {
    pub(super) inner: Arc<HostInner>,
}

impl PluginHost {
    pub fn new(
        data_dir: PathBuf,
        host_version: String,
        heartbeat_interval: Duration,
        heartbeat_timeout: Duration,
    ) -> HostResult<Self> {
        let mut entries = HashMap::new();
        let plugins_root = data_dir.join("plugins");
        if plugins_root.exists() {
            for dir in fs::read_dir(&plugins_root)
                .map_err(|source| PluginHostError::Io {
                    path: plugins_root,
                    source,
                })?
                .flatten()
                .filter(|d| d.path().is_dir())
            {
                let id = dir.file_name().to_string_lossy().into_owned();
                entries.insert(id.clone(), load_entry(&data_dir, &id, &host_version, None));
            }
        }
        Ok(Self {
            inner: Arc::new(HostInner {
                data_dir,
                host_version,
                heartbeat_interval,
                heartbeat_timeout,
                entries: RwLock::new(entries),
                maintenance_locks: RwLock::new(HashSet::new()),
            }),
        })
    }

    pub fn data_dir(&self) -> &Path {
        &self.inner.data_dir
    }
    pub fn host_version(&self) -> &str {
        &self.inner.host_version
    }
    pub fn plugin_program_dir(&self, id: &str) -> PathBuf {
        self.inner.data_dir.join("plugins").join(id)
    }
    pub fn plugin_data_dir(&self, id: &str) -> PathBuf {
        self.inner.data_dir.join("plugins-data").join(id)
    }
    pub fn plugin_runtime_dir(&self, id: &str) -> PathBuf {
        self.plugin_data_dir(id).join("runtime")
    }

    pub async fn start_boot_plugins(&self) {
        let ids: Vec<_> = self
            .inner
            .entries
            .read()
            .unwrap()
            .values()
            .filter(|e| e.is_boot_ready())
            .map(|e| e.id.clone())
            .collect();
        for id in ids {
            self.boot_or_isolate(&id, "boot startup failed").await;
        }
    }

    pub fn list_plugins(&self) -> Vec<PluginSummary> {
        let mut list: Vec<_> = self
            .inner
            .entries
            .read()
            .unwrap()
            .values()
            .map(PluginEntry::summary)
            .collect();
        list.sort_by(|a, b| a.id.cmp(&b.id));
        list
    }

    pub fn get_plugin(&self, id: &str) -> Option<PluginSummary> {
        self.inner
            .entries
            .read()
            .unwrap()
            .get(id)
            .map(PluginEntry::summary)
    }

    pub async fn ensure_process(&self, id: &str) -> HostResult<ResolvedProcess> {
        use PluginHostError::*;
        self.check_maintenance(id)?;
        let (is_resident, op_lock) = {
            let g = self.inner.entries.read().unwrap();
            let entry = g.get(id).ok_or_else(|| NotFound(id.into()))?;
            let asset = check_runnable(entry)?;
            if asset.manifest.hosting.resident
                && let Some(h) = &entry.resident_process
                && h.is_alive()
            {
                return Ok((
                    Arc::clone(h),
                    asset.manifest.clone(),
                    asset.merged_config.clone(),
                ));
            }
            (asset.manifest.hosting.resident, Arc::clone(&entry.op_lock))
        };
        if is_resident {
            let _lock = op_lock.lock().await;
            self.check_maintenance(id)?;
            return self.spawn_resident_inner(id).await;
        }
        let (binary, manifest, merged) = {
            let _lock = op_lock.lock().await;
            self.check_maintenance(id)?;
            let snap = self.runnable_asset(id)?;
            run_plugin_migration(
                &snap.0,
                &self.plugin_runtime_dir(id),
                DEFAULT_MIGRATION_TIMEOUT,
            )
            .await?;
            snap
        };
        let handle = Arc::new(self.spawn_process(id, &binary, &merged).await?);
        if let Some(entry) = self.inner.entries.write().unwrap().get_mut(id) {
            entry.record_ready(&handle, false);
            entry.ephemeral_processes.retain(|w| w.strong_count() > 0);
            entry.ephemeral_processes.push(Arc::downgrade(&handle));
        }
        Ok((handle, manifest, merged))
    }

    pub async fn probe_plugin_options(
        &self,
        id: &str,
        cwd: Option<String>,
    ) -> HostResult<Vec<OptionDescriptor>> {
        let (handle, manifest, merged) = self.ensure_process(id).await?;
        let res = handle.request_options(cwd.clone(), Some(merged)).await;
        if !manifest.hosting.resident {
            let _ = handle
                .stop_gracefully(Duration::from_millis(manifest.hosting.stop_timeout_ms))
                .await;
        }
        let opts: Vec<_> = res?.into_iter().map(wire_option_to_domain).collect();
        if let Some(e) = self.inner.entries.write().unwrap().get_mut(id)
            && (cwd.is_none() || e.cached_options.is_empty())
        {
            e.cached_options = opts.clone();
        }
        Ok(opts)
    }

    pub async fn set_enabled(&self, id: &str, enabled: bool) -> HostResult<PluginSummary> {
        use PluginHostError::*;
        let _lock = self.lock_for_op(id).await?;
        let (start_boot, handles, timeout) = {
            let mut g = self.inner.entries.write().unwrap();
            let entry = g.get_mut(id).ok_or_else(|| NotFound(id.into()))?;
            self.persist_state(id, enabled, &entry.user_config)?;
            entry.enabled = enabled;
            if entry.asset.is_some() {
                entry.health = if enabled {
                    PluginHealth::Ready
                } else {
                    PluginHealth::Disabled
                };
            }
            let (h, t) = if enabled {
                (Vec::new(), entry.stop_timeout())
            } else {
                entry.take_handles()
            };
            (entry.is_boot_ready(), h, t)
        };
        for h in handles {
            let _ = h.stop_gracefully(timeout).await;
        }
        if start_boot {
            self.spawn_resident_inner(id).await?;
        }
        self.get_plugin(id).ok_or_else(|| NotFound(id.into()))
    }

    pub async fn update_user_config(
        &self,
        id: &str,
        user_config: BTreeMap<String, Value>,
    ) -> HostResult<PluginSummary> {
        use PluginHostError::*;
        let _lock = self.lock_for_op(id).await?;
        let (old, timeout, restart) = {
            let mut g = self.inner.entries.write().unwrap();
            let entry = g.get_mut(id).ok_or_else(|| NotFound(id.into()))?;
            let asset = entry.asset.as_mut().ok_or_else(|| Unavailable {
                plugin_id: id.into(),
                reason: match &entry.health {
                    PluginHealth::Unavailable { reason } => reason.clone(),
                    _ => "plugin manifest not loaded".into(),
                },
            })?;
            // Validate merged config against configSchema BEFORE persisting state.json.
            let loaded_cfg = load_and_merge_version_config(
                &asset.version_dir,
                &user_config,
                asset.manifest.config_schema.as_ref(),
            )
            .map_err(|source| Manifest {
                plugin_id: id.into(),
                source,
            })?;
            self.persist_state(id, entry.enabled, &user_config)?;
            (entry.user_config, asset.default_config, asset.merged_config) = (
                user_config,
                loaded_cfg.default_config,
                loaded_cfg.merged_config,
            );
            let timeout = Duration::from_millis(asset.manifest.hosting.stop_timeout_ms);
            let running = asset.manifest.hosting.resident
                && entry
                    .resident_process
                    .as_ref()
                    .is_some_and(|h| h.is_alive());
            (
                running.then(|| entry.resident_process.take()).flatten(),
                timeout,
                running,
            )
        };
        if let Some(h) = old {
            let _ = h.stop_gracefully(timeout).await;
        }
        if restart {
            self.spawn_resident_inner(id).await?;
        }
        self.get_plugin(id).ok_or_else(|| NotFound(id.into()))
    }

    pub fn acquire_maintenance_lock(&self, id: &str) -> HostResult<PluginMaintenanceGuard> {
        if !self
            .inner
            .maintenance_locks
            .write()
            .unwrap()
            .insert(id.into())
        {
            return Err(PluginHostError::UnderMaintenance(id.into()));
        }
        Ok(PluginMaintenanceGuard {
            plugin_id: id.into(),
            inner: Arc::clone(&self.inner),
        })
    }

    pub async fn drain_and_stop_plugin(&self, id: &str) -> HostResult<()> {
        let Ok(op_lock) = self.op_lock(id) else {
            return Ok(());
        };
        let _lock = op_lock.lock().await;
        let taken = self
            .inner
            .entries
            .write()
            .unwrap()
            .get_mut(id)
            .map(PluginEntry::take_handles);
        if let Some((handles, timeout)) = taken {
            for h in handles {
                let _ = h.stop_gracefully(timeout).await;
            }
        }
        Ok(())
    }

    pub async fn reload_plugin(&self, id: &str) -> HostResult<PluginSummary> {
        self.drain_and_stop_plugin(id).await?;
        if !self.plugin_program_dir(id).exists() {
            self.inner.entries.write().unwrap().remove(id);
            return Err(PluginHostError::NotFound(id.into()));
        }
        let loaded = load_entry(
            &self.inner.data_dir,
            id,
            &self.inner.host_version,
            self.op_lock(id).ok(),
        );
        let should_boot = loaded.is_boot_ready();
        self.inner
            .entries
            .write()
            .unwrap()
            .insert(id.into(), loaded);
        if should_boot {
            self.boot_or_isolate(id, "boot startup failed after reload")
                .await;
        }
        self.get_plugin(id)
            .ok_or_else(|| PluginHostError::NotFound(id.into()))
    }

    pub async fn remove_plugin_state(&self, id: &str) -> HostResult<()> {
        self.drain_and_stop_plugin(id).await?;
        self.inner.entries.write().unwrap().remove(id);
        Ok(())
    }

    pub async fn shutdown_all(&self) {
        let to_stop: Vec<_> = self
            .inner
            .entries
            .write()
            .unwrap()
            .values_mut()
            .flat_map(|e| {
                let (hs, t) = e.take_handles();
                hs.into_iter().map(move |h| (h, t))
            })
            .collect();
        let tasks: Vec<_> = to_stop
            .into_iter()
            .map(|(h, t)| {
                tokio::spawn(async move {
                    let _ = h.stop_gracefully(t).await;
                })
            })
            .collect();
        for task in tasks {
            let _ = task.await;
        }
    }

    async fn boot_or_isolate(&self, id: &str, prefix: &str) {
        let Ok(op_lock) = self.op_lock(id) else {
            return;
        };
        let _lock = op_lock.lock().await;
        if let Err(err) = self.spawn_resident_inner(id).await {
            tracing::error!(plugin_id = %id, error = %err, "{prefix}; isolating");
            if let Some(e) = self.inner.entries.write().unwrap().get_mut(id) {
                e.health = PluginHealth::Unavailable {
                    reason: format!("{prefix}: {err}"),
                };
            }
        }
    }

    pub(super) async fn lock_for_op(&self, id: &str) -> HostResult<OwnedMutexGuard<()>> {
        self.check_maintenance(id)?;
        let guard = self.op_lock(id)?.lock_owned().await;
        self.check_maintenance(id)?;
        Ok(guard)
    }

    pub(super) fn check_maintenance(&self, id: &str) -> HostResult<()> {
        if self.inner.maintenance_locks.read().unwrap().contains(id) {
            return Err(PluginHostError::UnderMaintenance(id.into()));
        }
        Ok(())
    }

    fn op_lock(&self, id: &str) -> HostResult<Arc<AsyncMutex<()>>> {
        self.inner
            .entries
            .read()
            .unwrap()
            .get(id)
            .map(|e| Arc::clone(&e.op_lock))
            .ok_or_else(|| PluginHostError::NotFound(id.into()))
    }

    fn runnable_asset(
        &self,
        id: &str,
    ) -> HostResult<(PathBuf, PluginManifest, BTreeMap<String, Value>)> {
        let g = self.inner.entries.read().unwrap();
        let a = check_runnable(
            g.get(id)
                .ok_or_else(|| PluginHostError::NotFound(id.into()))?,
        )?;
        Ok((
            a.binary.clone(),
            a.manifest.clone(),
            a.merged_config.clone(),
        ))
    }

    fn persist_state(
        &self,
        id: &str,
        enabled: bool,
        cfg: &BTreeMap<String, Value>,
    ) -> HostResult<()> {
        write_state_atomic(
            &self.plugin_data_dir(id),
            &PluginStateRecord {
                enabled,
                user_config: cfg.clone(),
                updated_at: now_rfc3339(),
            },
        )
    }

    async fn spawn_resident_inner(&self, id: &str) -> HostResult<ResolvedProcess> {
        use PluginHostError::*;
        let (binary, manifest, merged) = {
            let g = self.inner.entries.read().unwrap();
            let entry = g.get(id).ok_or_else(|| NotFound(id.into()))?;
            let asset = check_runnable(entry)?;
            if let Some(h) = &entry.resident_process
                && h.is_alive()
            {
                return Ok((
                    Arc::clone(h),
                    asset.manifest.clone(),
                    asset.merged_config.clone(),
                ));
            }
            if entry.resident_started_once && asset.manifest.hosting.restart == RestartPolicy::Never
            {
                return Err(Unavailable {
                    plugin_id: id.into(),
                    reason: "resident plugin exited and restart policy is 'never'".into(),
                });
            }
            (
                asset.binary.clone(),
                asset.manifest.clone(),
                asset.merged_config.clone(),
            )
        };
        run_plugin_migration(
            &binary,
            &self.plugin_runtime_dir(id),
            DEFAULT_MIGRATION_TIMEOUT,
        )
        .await?;
        let handle = Arc::new(self.spawn_process(id, &binary, &merged).await?);
        if let Some(entry) = self.inner.entries.write().unwrap().get_mut(id) {
            entry.record_ready(&handle, true);
            entry.resident_process = Some(Arc::clone(&handle));
            entry.resident_started_once = true;
        }
        Ok((handle, manifest, merged))
    }

    async fn spawn_process(
        &self,
        id: &str,
        binary: &Path,
        merged: &BTreeMap<String, Value>,
    ) -> Result<PluginProcessHandle, PluginProcessError> {
        PluginProcessHandle::spawn(PluginProcessConfig {
            plugin_id: id.into(),
            binary: binary.into(),
            data_directory: self.plugin_runtime_dir(id),
            host_version: self.inner.host_version.clone(),
            plugin_config: merged.clone(),
            extra_env: BTreeMap::new(),
            handshake_timeout: DEFAULT_HANDSHAKE_TIMEOUT,
            control_rpc_timeout: DEFAULT_CONTROL_RPC_TIMEOUT,
            heartbeat_interval: self.inner.heartbeat_interval,
            heartbeat_timeout: self.inner.heartbeat_timeout,
        })
        .await
    }
}

fn check_runnable(entry: &PluginEntry) -> HostResult<&LoadedAsset> {
    if !entry.enabled {
        return Err(PluginHostError::Disabled(entry.id.clone()));
    }
    if let PluginHealth::Unavailable { reason } = &entry.health {
        return Err(PluginHostError::Unavailable {
            plugin_id: entry.id.clone(),
            reason: reason.clone(),
        });
    }
    entry
        .asset
        .as_ref()
        .ok_or_else(|| PluginHostError::Unavailable {
            plugin_id: entry.id.clone(),
            reason: "plugin asset not loaded".into(),
        })
}

fn load_entry(
    data_dir: &Path,
    dir_name: &str,
    host_version: &str,
    existing_lock: Option<Arc<AsyncMutex<()>>>,
) -> PluginEntry {
    let mut entry = PluginEntry {
        id: dir_name.into(),
        name: dir_name.into(),
        enabled: true,
        op_lock: existing_lock.unwrap_or_default(),
        ..PluginEntry::default()
    };
    if let Err(reason) = populate_entry(&mut entry, data_dir, dir_name, host_version) {
        entry.health = PluginHealth::Unavailable { reason };
        entry.asset = None;
    }
    entry
}

fn read_json<T: DeserializeOwned>(path: &Path, label: &str) -> Result<T, String> {
    let raw = fs::read_to_string(path).map_err(|e| format!("cannot read {label}: {e}"))?;
    serde_json::from_str(&raw).map_err(|e| format!("corrupt {label}: {e}"))
}

fn populate_entry(
    entry: &mut PluginEntry,
    data_dir: &Path,
    dir_name: &str,
    host_version: &str,
) -> Result<(), String> {
    validate_plugin_id(dir_name).map_err(|e| format!("invalid plugin directory id: {e}"))?;
    let root = data_dir.join("plugins").join(dir_name);
    let cur: PluginCurrentRecord = read_json(&root.join("current.json"), "current.json")?;
    (
        entry.version,
        entry.source,
        entry.installed_at,
        entry.updated_at,
    ) = (
        cur.version.clone(),
        Some(cur.source.clone()),
        Some(cur.installed_at.clone()),
        Some(cur.updated_at.clone()),
    );
    if cur.plugin_id != dir_name {
        return Err(format!(
            "current.json pluginId '{}' disagrees with directory '{dir_name}'",
            cur.plugin_id
        ));
    }

    let state_path = data_dir
        .join("plugins-data")
        .join(dir_name)
        .join("state.json");
    match fs::read_to_string(&state_path) {
        Ok(raw) => {
            let st: PluginStateRecord =
                serde_json::from_str(&raw).map_err(|e| format!("corrupt state.json: {e}"))?;
            (entry.enabled, entry.user_config) = (st.enabled, st.user_config);
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(format!("cannot read state.json: {e}")),
    }

    let version_dir = root.join("versions").join(&cur.version);
    let manifest: PluginManifest = read_json(&version_dir.join("manifest.json"), "manifest.json")?;
    validate_manifest(&manifest, host_version)
        .map_err(|e| format!("invalid manifest.json: {e}"))?;
    (entry.name, entry.description) = (manifest.name.clone(), manifest.description.clone());
    if manifest.id != dir_name || manifest.version != cur.version {
        return Err(format!(
            "manifest ({}@{}) disagrees with current.json ({}@{})",
            manifest.id, manifest.version, cur.plugin_id, cur.version
        ));
    }

    let binary = resolve_current_binary(&manifest, &version_dir)
        .map_err(|e| format!("plugin binary resolution failed: {e}"))?;
    let loaded_cfg = load_and_merge_version_config(
        &version_dir,
        &entry.user_config,
        manifest.config_schema.as_ref(),
    )
    .map_err(|e| format!("invalid plugin config: {e}"))?;
    entry.health = if entry.enabled {
        PluginHealth::Ready
    } else {
        PluginHealth::Disabled
    };
    entry.asset = Some(LoadedAsset {
        manifest,
        version_dir,
        binary,
        default_config: loaded_cfg.default_config,
        merged_config: loaded_cfg.merged_config,
    });
    Ok(())
}

fn load_and_merge_version_config(
    version_dir: &Path,
    overrides: &BTreeMap<String, Value>,
    schema: Option<&Value>,
) -> Result<LoadedPluginConfig, ManifestError> {
    let default_cfg = version_dir.join("config.json");
    if default_cfg.exists() {
        return load_default_and_merge_config(&default_cfg, overrides, schema);
    }
    if let Some(s) = schema {
        validate_config_against_schema(overrides, s)?;
    }
    Ok(LoadedPluginConfig {
        default_config: BTreeMap::new(),
        merged_config: overrides.clone(),
    })
}

fn write_state_atomic(dir: &Path, record: &PluginStateRecord) -> HostResult<()> {
    use PluginHostError::{Io, Json};
    fs::create_dir_all(dir).map_err(|source| Io {
        path: dir.into(),
        source,
    })?;
    let state_path = dir.join("state.json");
    let tmp_path = dir.join(format!("state.json.tmp.{}", Uuid::new_v4().simple()));
    let encoded = serde_json::to_vec_pretty(record).map_err(|source| Json {
        path: state_path.clone(),
        source,
    })?;
    let write_res = fs::File::create(&tmp_path)
        .and_then(|mut f| f.write_all(&encoded).and_then(|()| f.sync_all()));
    if let Err(source) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(Io {
            path: tmp_path,
            source,
        });
    }
    fs::rename(&tmp_path, &state_path).map_err(|source| {
        let _ = fs::remove_file(&tmp_path);
        Io {
            path: state_path,
            source,
        }
    })
}

pub(crate) fn wire_option_to_domain(w: WireOptionDescriptor) -> OptionDescriptor {
    OptionDescriptor {
        id: w.id,
        name: w.name,
        description: w.description,
        category: match w.category.to_ascii_lowercase().as_str() {
            "model" => OptionCategory::Model,
            "effort" => OptionCategory::Effort,
            "mode" => OptionCategory::Mode,
            _ => OptionCategory::Other,
        },
        option_type: match w.option_type.to_ascii_lowercase().as_str() {
            "select" => OptionType::Select,
            "boolean" => OptionType::Boolean,
            _ => OptionType::String,
        },
        choices: w
            .choices
            .into_iter()
            .map(|c| OptionChoice {
                value: c.value,
                label: c.label,
                description: c.description,
            })
            .collect(),
        default_value: w.default_value,
        current_value: w.current_value,
    }
}
