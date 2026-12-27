#[path = "lifecycle_fs.rs"]
mod fs_ops;

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use chrono::{SecondsFormat, Utc};
pub use futures_util::future::BoxFuture;
use semver::Version;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;
use tokio::sync::watch;
use uuid::Uuid;

pub use fs_ops::extract_verified_zip;
use fs_ops::{
    CleanupGuard, VersionPlacement, peek_plugin_id_from_zip, read_bytes_optional,
    read_json_optional, reconcile_plugin_dir_artifacts, set_unix_mode, write_bytes_atomic,
    write_json_atomic,
};

use crate::plugin::manifest::{
    ManifestError, PluginCurrentRecord, PluginManifest, PluginStateRecord, load_and_merge_config,
    resolve_current_binary, validate_manifest, validate_plugin_id,
};
use crate::plugin::store_index::{StoreError, StoreIndexClient, select_best_version, sha256_hex};

pub const DEFAULT_MAX_ARCHIVE_BYTES: u64 = 200 * 1024 * 1024;
pub const DEFAULT_MAX_ARCHIVE_ENTRIES: usize = 1024;

pub trait PluginLifecycleHooks: Send + Sync {
    fn drain_and_stop(&self, plugin_id: &str) -> BoxFuture<'_, Result<(), String>>;
    fn probe_staged_binary(
        &self,
        manifest: &PluginManifest,
        version_dir: &Path,
        config: &BTreeMap<String, Value>,
    ) -> BoxFuture<'_, Result<(), String>>;
    fn migrate_plugin_data(
        &self,
        manifest: &PluginManifest,
        version_dir: &Path,
        data_dir: &Path,
    ) -> BoxFuture<'_, Result<(), String>>;
    fn refresh_plugin(&self, plugin_id: &str) -> BoxFuture<'_, Result<(), String>>;
    fn remove_plugin(&self, plugin_id: &str) -> BoxFuture<'_, Result<(), String>>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InstallStage {
    Idle,
    Downloading,
    Preparing,
    Draining,
    Probing,
    Migrating,
    Switching,
    Refreshing,
    Completed,
    Cancelled,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InstallStateSnapshot {
    pub plugin_id: String,
    pub operation_id: String,
    pub action: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_version: Option<String>,
    pub stage: InstallStage,
    pub cancellable: bool,
    pub started_at: String,
    pub updated_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ZipLimits {
    pub max_archive_bytes: u64,
    pub max_entries: usize,
}

impl Default for ZipLimits {
    fn default() -> Self {
        Self {
            max_archive_bytes: DEFAULT_MAX_ARCHIVE_BYTES,
            max_entries: DEFAULT_MAX_ARCHIVE_ENTRIES,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReconcileReport {
    pub cleaned_paths: Vec<PathBuf>,
    pub restored_backups: Vec<PathBuf>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct InstallResult {
    pub plugin_id: String,
    pub version: String,
    pub previous_version: Option<String>,
    pub current: PluginCurrentRecord,
    pub manifest: PluginManifest,
    pub state: InstallStateSnapshot,
}

#[derive(Debug, Error)]
pub enum LifecycleError {
    #[error(transparent)]
    Manifest(#[from] ManifestError),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error("operation conflict for plugin '{plugin_id}': {reason}")]
    Conflict { plugin_id: String, reason: String },
    #[error("plugin '{0}' is not installed")]
    NotInstalled(String),
    #[error("plugin '{0}' is already at version '{1}'")]
    AlreadyUpToDate(String, String),
    #[error("archive plugin id '{actual}' does not match requested '{expected}'")]
    PluginIdMismatch { expected: String, actual: String },
    #[error("archive version '{actual}' does not match expected '{expected}'")]
    VersionMismatch { expected: String, actual: String },
    #[error("archive exceeds max size {0} bytes (got {1} bytes)")]
    ArchiveTooLarge(u64, u64),
    #[error("archive exceeds max entry count {0} (got {1})")]
    ArchiveTooManyEntries(usize, usize),
    #[error("unsafe ZIP entry '{entry}': {reason}")]
    UnsafeArchiveEntry { entry: String, reason: String },
    #[error("invalid ZIP archive: {0}")]
    InvalidArchive(String),
    #[error("lifecycle stage '{stage}' failed for plugin '{plugin_id}': {reason}")]
    HookFailed {
        plugin_id: String,
        stage: &'static str,
        reason: String,
    },
    #[error("refresh failed for '{0}' ({1}); rollback also failed ({2})")]
    RefreshRollbackFailed(String, String, String),
    #[error("operation cancelled for plugin '{0}'")]
    Cancelled(String),
    #[error("corrupt plugin state file {0}: {1}")]
    CorruptState(PathBuf, String),
    #[error("I/O error for {0}: {1}")]
    Io(PathBuf, #[source] io::Error),
}

#[derive(Default)]
struct LifecycleRegistry {
    active: HashMap<String, watch::Sender<bool>>,
    states: HashMap<String, InstallStateSnapshot>,
}

struct OperationLease {
    registry: Arc<Mutex<LifecycleRegistry>>,
    plugin_id: String,
    op_id: String,
    cancel_rx: watch::Receiver<bool>,
}

impl OperationLease {
    fn acquire(
        reg: Arc<Mutex<LifecycleRegistry>>,
        id: &str,
        action: &str,
        stage: InstallStage,
        cancellable: bool,
    ) -> Result<Self, LifecycleError> {
        let (op_id, now, (tx, cancel_rx)) =
            (Uuid::new_v4().to_string(), now_utc(), watch::channel(false));
        let mut g = reg.lock().unwrap_or_else(|e| e.into_inner());
        if g.active.contains_key(id) {
            return Err(conflict(id, "operation already in progress"));
        }
        g.active.insert(id.into(), tx);
        g.states.insert(
            id.into(),
            InstallStateSnapshot {
                plugin_id: id.into(),
                operation_id: op_id.clone(),
                action: action.into(),
                target_version: None,
                stage,
                cancellable,
                started_at: now.clone(),
                updated_at: now,
                error: None,
            },
        );
        drop(g);
        Ok(Self {
            registry: reg,
            plugin_id: id.into(),
            op_id,
            cancel_rx,
        })
    }

    fn set_stage(&self, stage: InstallStage, cancellable: bool, error: Option<String>) {
        if let Some(s) = self
            .registry
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .states
            .get_mut(&self.plugin_id)
        {
            (s.stage, s.cancellable, s.updated_at, s.error) =
                (stage, cancellable, now_utc(), error);
        }
    }

    fn set_version(&self, ver: &str) {
        if let Some(s) = self
            .registry
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .states
            .get_mut(&self.plugin_id)
        {
            (s.target_version, s.updated_at) = (Some(ver.into()), now_utc());
        }
    }

    fn check_cancel(&self) -> Result<(), LifecycleError> {
        if *self.cancel_rx.borrow() {
            Err(LifecycleError::Cancelled(self.plugin_id.clone()))
        } else {
            Ok(())
        }
    }

    fn enter_switching(&self) -> Result<(), LifecycleError> {
        let mut g = self.registry.lock().unwrap_or_else(|e| e.into_inner());
        if g.active.get(&self.plugin_id).is_some_and(|tx| *tx.borrow()) {
            return Err(LifecycleError::Cancelled(self.plugin_id.clone()));
        }
        if let Some(s) = g.states.get_mut(&self.plugin_id) {
            (s.stage, s.cancellable, s.updated_at) = (InstallStage::Switching, false, now_utc());
        }
        Ok(())
    }

    fn finish<T>(&self, res: Result<T, LifecycleError>) -> Result<T, LifecycleError> {
        if let Err(err) = &res {
            let st = if matches!(err, LifecycleError::Cancelled(_)) {
                InstallStage::Cancelled
            } else {
                InstallStage::Failed
            };
            self.set_stage(st, false, Some(err.to_string()));
        }
        res
    }

    fn snapshot(&self) -> InstallStateSnapshot {
        self.registry
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .states
            .get(&self.plugin_id)
            .cloned()
            .unwrap_or_else(|| idle_snapshot(&self.plugin_id))
    }
}

impl Drop for OperationLease {
    fn drop(&mut self) {
        let mut g = self.registry.lock().unwrap_or_else(|e| e.into_inner());
        g.active.remove(&self.plugin_id);
        if let Some(s) = g.states.get_mut(&self.plugin_id) {
            s.cancellable = false;
        }
    }
}

pub struct PluginLifecycleManager {
    data_dir: PathBuf,
    host_version: String,
    store_client: StoreIndexClient,
    hooks: Arc<dyn PluginLifecycleHooks>,
    zip_limits: ZipLimits,
    registry: Arc<Mutex<LifecycleRegistry>>,
}

struct ActivationSpec<'a> {
    archive_path: &'a Path,
    source: &'a str,
    sha256: String,
    expected_id: Option<&'a str>,
    expected_ver: Option<&'a str>,
}

impl PluginLifecycleManager {
    pub fn new(
        data_dir: PathBuf,
        host_version: String,
        store_client: StoreIndexClient,
        hooks: Arc<dyn PluginLifecycleHooks>,
    ) -> Self {
        Self {
            data_dir,
            host_version,
            store_client,
            hooks,
            zip_limits: ZipLimits::default(),
            registry: Arc::new(Mutex::new(LifecycleRegistry::default())),
        }
    }

    pub fn with_zip_limits(mut self, limits: ZipLimits) -> Self {
        self.zip_limits = limits;
        self
    }

    pub fn store_client(&self) -> &StoreIndexClient {
        &self.store_client
    }

    pub fn plugin_dir(&self, id: &str) -> PathBuf {
        self.data_dir.join("plugins").join(id)
    }

    pub fn plugin_data_dir(&self, id: &str) -> PathBuf {
        self.data_dir.join("plugins-data").join(id)
    }

    pub fn install_state(&self, plugin_id: &str) -> InstallStateSnapshot {
        self.registry
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .states
            .get(plugin_id)
            .cloned()
            .unwrap_or_else(|| idle_snapshot(plugin_id))
    }

    pub fn read_current_record(
        &self,
        id: &str,
    ) -> Result<Option<PluginCurrentRecord>, LifecycleError> {
        validate_plugin_id(id)?;
        read_json_optional(&self.plugin_dir(id).join("current.json"))
    }

    pub fn read_state_record(&self, id: &str) -> Result<Option<PluginStateRecord>, LifecycleError> {
        validate_plugin_id(id)?;
        read_json_optional(&self.plugin_data_dir(id).join("state.json"))
    }

    pub fn reconcile_interrupted_staging(&self) -> Result<ReconcileReport, LifecycleError> {
        let mut report = ReconcileReport::default();
        let root = self.data_dir.join("plugins");
        if !root.exists() {
            return Ok(report);
        }
        for entry in fs::read_dir(&root).map_err(io_err(&root))? {
            let pdir = entry.map_err(io_err(&root))?.path();
            if !pdir.is_dir() {
                continue;
            }
            for name in [".staging", ".downloads"] {
                let p = pdir.join(name);
                if p.exists() {
                    fs::remove_dir_all(&p).map_err(io_err(&p))?;
                    report.cleaned_paths.push(p);
                }
            }
            reconcile_plugin_dir_artifacts(&pdir, &mut report)?;
        }
        Ok(report)
    }

    pub async fn import_zip_bytes(
        &self,
        zip_bytes: &[u8],
    ) -> Result<InstallResult, LifecycleError> {
        if zip_bytes.len() as u64 > self.zip_limits.max_archive_bytes {
            return Err(LifecycleError::ArchiveTooLarge(
                self.zip_limits.max_archive_bytes,
                zip_bytes.len() as u64,
            ));
        }
        let id = peek_plugin_id_from_zip(zip_bytes, self.zip_limits)?;
        let lease = OperationLease::acquire(
            Arc::clone(&self.registry),
            &id,
            "import",
            InstallStage::Preparing,
            true,
        )?;
        let sroot = self.plugin_dir(&id).join(".staging");
        fs::create_dir_all(&sroot).map_err(io_err(&sroot))?;
        let zip_path = sroot.join(format!("{}.zip", lease.op_id));
        let _guard = CleanupGuard(zip_path.clone());
        fs::write(&zip_path, zip_bytes).map_err(io_err(&zip_path))?;
        let res = self
            .activate(
                &lease,
                ActivationSpec {
                    archive_path: &zip_path,
                    source: "import",
                    sha256: sha256_hex(zip_bytes),
                    expected_id: Some(&id),
                    expected_ver: None,
                },
            )
            .await;
        let _ = fs::remove_dir(sroot);
        lease.finish(res)
    }

    pub async fn install_from_store(
        &self,
        id: &str,
        ver: Option<&str>,
    ) -> Result<InstallResult, LifecycleError> {
        self.run_store_op(id, ver, "install", false).await
    }

    pub async fn update_from_store(
        &self,
        id: &str,
        ver: Option<&str>,
    ) -> Result<InstallResult, LifecycleError> {
        self.run_store_op(id, ver, "update", true).await
    }

    async fn run_store_op(
        &self,
        id: &str,
        req_ver: Option<&str>,
        action: &str,
        require_installed: bool,
    ) -> Result<InstallResult, LifecycleError> {
        validate_plugin_id(id)?;
        let lease = OperationLease::acquire(
            Arc::clone(&self.registry),
            id,
            action,
            InstallStage::Downloading,
            true,
        )?;
        let res = async {
            let current = self.read_current_record(id)?;
            if require_installed && current.is_none() {
                return Err(LifecycleError::NotInstalled(id.into()));
            }
            let catalog = self.store_client.fetch_catalog().await?;
            let entry = catalog
                .plugins
                .iter()
                .find(|p| p.id == id)
                .ok_or_else(|| StoreError::PluginNotFound(id.into()))?;
            let resolved = select_best_version(
                entry,
                &self.host_version,
                std::env::consts::OS,
                std::env::consts::ARCH,
                req_ver,
            )?;
            if require_installed
                && req_ver.is_none()
                && let Some(cur) = &current
                && let (Ok(cv), Ok(nv)) = (
                    Version::parse(&cur.version),
                    Version::parse(&resolved.version.version),
                )
                && nv <= cv
            {
                return Err(LifecycleError::AlreadyUpToDate(
                    id.into(),
                    cur.version.clone(),
                ));
            }
            lease.set_version(&resolved.version.version);
            let dl = self
                .store_client
                .download_verified_artifact(
                    resolved.artifact,
                    &self.plugin_dir(id).join(".downloads"),
                    Some(lease.cancel_rx.clone()),
                )
                .await
                .map_err(|e| {
                    if matches!(e, StoreError::Cancelled) {
                        LifecycleError::Cancelled(id.into())
                    } else {
                        LifecycleError::Store(e)
                    }
                })?;
            let _dl_guard = CleanupGuard(dl.path.clone());
            self.activate(
                &lease,
                ActivationSpec {
                    archive_path: &dl.path,
                    source: "store",
                    sha256: dl.sha256,
                    expected_id: Some(id),
                    expected_ver: Some(&resolved.version.version),
                },
            )
            .await
        }
        .await;
        let _ = fs::remove_dir(self.plugin_dir(id).join(".staging"));
        lease.finish(res)
    }

    async fn activate(
        &self,
        lease: &OperationLease,
        spec: ActivationSpec<'_>,
    ) -> Result<InstallResult, LifecycleError> {
        let (id, pdir) = (&lease.plugin_id, self.plugin_dir(&lease.plugin_id));
        let staging = pdir.join(".staging").join(&lease.op_id);
        let _staging_guard = CleanupGuard(staging.clone());

        lease.set_stage(InstallStage::Preparing, true, None);
        lease.check_cancel()?;
        extract_verified_zip(spec.archive_path, &staging, self.zip_limits)?;
        let mpath = staging.join("manifest.json");
        let manifest: PluginManifest = serde_json::from_str(
            &fs::read_to_string(&mpath).map_err(|e| ManifestError::Io(mpath.clone(), e))?,
        )
        .map_err(|e| ManifestError::InvalidJson(mpath, e))?;
        validate_manifest(&manifest, &self.host_version)?;
        if let Some(exp) = spec.expected_id
            && manifest.id != exp
        {
            return Err(LifecycleError::PluginIdMismatch {
                expected: exp.into(),
                actual: manifest.id,
            });
        }
        if let Some(exp_v) = spec.expected_ver
            && manifest.version != exp_v
        {
            return Err(LifecycleError::VersionMismatch {
                expected: exp_v.into(),
                actual: manifest.version,
            });
        }
        lease.set_version(&manifest.version);
        set_unix_mode(&resolve_current_binary(&manifest, &staging)?, 0o755)?;
        let existing_state = self.read_state_record(id)?;
        let empty = BTreeMap::new();
        let merged_cfg = load_and_merge_config(
            &staging.join("config.json"),
            existing_state.as_ref().map_or(&empty, |s| &s.user_config),
            manifest.config_schema.as_ref(),
        )?;
        lease.check_cancel()?;

        let cur_path = pdir.join("current.json");
        let prev_raw = read_bytes_optional(&cur_path)?;
        let prev_cur: Option<PluginCurrentRecord> = prev_raw
            .as_deref()
            .map(|b| {
                serde_json::from_slice(b)
                    .map_err(|e| LifecycleError::CorruptState(cur_path.clone(), e.to_string()))
            })
            .transpose()?;
        let had_prev = prev_cur.is_some();

        lease.set_stage(InstallStage::Draining, true, None);
        self.hooks
            .drain_and_stop(id)
            .await
            .map_err(hook_err(id, "draining"))?;
        if let Err(e) = lease.check_cancel() {
            if had_prev {
                let _ = self.hooks.refresh_plugin(id).await;
            }
            return Err(e);
        }

        let vdir = pdir.join("versions").join(&manifest.version);
        let mut placed = VersionPlacement::place(&staging, &vdir, &manifest.version, &lease.op_id)?;

        lease.set_stage(InstallStage::Probing, true, None);
        let mut rx = lease.cancel_rx.clone();
        let probe = tokio::select! {
            biased;
            Ok(_) = rx.wait_for(|&v| v) => Err(LifecycleError::Cancelled(id.clone())),
            r = self.hooks.probe_staged_binary(&manifest, &vdir, &merged_cfg) => r.map_err(hook_err(id, "probing")),
        };
        if let Err(err) = probe.and_then(|()| lease.check_cancel()) {
            return Err(self.abort_staged(id, &mut placed, had_prev, err).await);
        }

        lease.set_stage(InstallStage::Migrating, true, None);
        let rt_dir = self.plugin_data_dir(id).join("runtime");
        fs::create_dir_all(&rt_dir).map_err(io_err(&rt_dir))?;
        let migrated = self
            .hooks
            .migrate_plugin_data(&manifest, &vdir, &rt_dir)
            .await
            .map_err(hook_err(id, "migrating"));
        if let Err(err) = migrated.and_then(|()| lease.enter_switching()) {
            return Err(self.abort_staged(id, &mut placed, had_prev, err).await);
        }

        let now = now_utc();
        let new_cur = PluginCurrentRecord {
            plugin_id: id.clone(),
            version: manifest.version.clone(),
            source: spec.source.into(),
            sha256: Some(spec.sha256),
            installed_at: prev_cur
                .as_ref()
                .map_or_else(|| now.clone(), |c| c.installed_at.clone()),
            updated_at: now.clone(),
        };
        write_json_atomic(&cur_path, &new_cur)?;
        let state_path = self.plugin_data_dir(id).join("state.json");
        let created_state = existing_state.is_none();
        if created_state {
            write_json_atomic(
                &state_path,
                &PluginStateRecord {
                    enabled: true,
                    user_config: BTreeMap::new(),
                    updated_at: now,
                },
            )?;
        }

        lease.set_stage(InstallStage::Refreshing, false, None);
        if let Err(primary) = self.hooks.refresh_plugin(id).await {
            let _ = match &prev_raw {
                Some(b) => write_bytes_atomic(&cur_path, b),
                None => fs::remove_file(&cur_path).map_err(io_err(&cur_path)),
            };
            if created_state {
                let _ = fs::remove_file(&state_path);
            }
            placed.rollback();
            if had_prev && let Err(rb) = self.hooks.refresh_plugin(id).await {
                return Err(LifecycleError::RefreshRollbackFailed(
                    id.clone(),
                    primary,
                    rb,
                ));
            }
            return Err(hook_err(id, "refreshing")(primary));
        }

        placed.commit();
        lease.set_stage(InstallStage::Completed, false, None);
        Ok(InstallResult {
            plugin_id: id.clone(),
            version: manifest.version.clone(),
            previous_version: prev_cur.map(|c| c.version),
            current: new_cur,
            manifest,
            state: lease.snapshot(),
        })
    }

    async fn abort_staged(
        &self,
        id: &str,
        placed: &mut VersionPlacement,
        had_prev: bool,
        err: LifecycleError,
    ) -> LifecycleError {
        placed.rollback();
        if had_prev {
            let _ = self.hooks.refresh_plugin(id).await;
        }
        err
    }

    pub fn cancel_operation(&self, id: &str) -> Result<InstallStateSnapshot, LifecycleError> {
        validate_plugin_id(id)?;
        let g = self.registry.lock().unwrap_or_else(|e| e.into_inner());
        if !g.states.get(id).is_some_and(|s| s.cancellable) {
            return Err(conflict(id, "no cancellable operation active"));
        }
        let tx = g
            .active
            .get(id)
            .ok_or_else(|| conflict(id, "operation not active"))?;
        let _ = tx.send(true);
        Ok(g.states
            .get(id)
            .cloned()
            .unwrap_or_else(|| idle_snapshot(id)))
    }

    pub async fn uninstall_plugin(&self, id: &str, purge_data: bool) -> Result<(), LifecycleError> {
        validate_plugin_id(id)?;
        let lease = OperationLease::acquire(
            Arc::clone(&self.registry),
            id,
            "uninstall",
            InstallStage::Draining,
            false,
        )?;
        let (pdir, ddir) = (self.plugin_dir(id), self.plugin_data_dir(id));
        if !pdir.exists() && (!purge_data || !ddir.exists()) {
            return Err(LifecycleError::NotInstalled(id.into()));
        }
        self.hooks
            .drain_and_stop(id)
            .await
            .map_err(hook_err(id, "draining"))?;
        if pdir.exists() {
            fs::remove_dir_all(&pdir).map_err(io_err(&pdir))?;
        }
        if purge_data && ddir.exists() {
            fs::remove_dir_all(&ddir).map_err(io_err(&ddir))?;
        }
        self.hooks
            .remove_plugin(id)
            .await
            .map_err(hook_err(id, "removing"))?;
        lease.set_stage(InstallStage::Idle, false, None);
        Ok(())
    }
}

fn conflict(id: &str, reason: &str) -> LifecycleError {
    LifecycleError::Conflict {
        plugin_id: id.into(),
        reason: reason.into(),
    }
}

fn io_err(path: &Path) -> impl FnOnce(io::Error) -> LifecycleError {
    let p = path.to_path_buf();
    move |e| LifecycleError::Io(p, e)
}

fn hook_err(id: &str, stage: &'static str) -> impl FnOnce(String) -> LifecycleError {
    let p = id.to_string();
    move |r| LifecycleError::HookFailed {
        plugin_id: p,
        stage,
        reason: r,
    }
}

fn now_utc() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true)
}

fn idle_snapshot(id: &str) -> InstallStateSnapshot {
    InstallStateSnapshot {
        plugin_id: id.into(),
        operation_id: String::new(),
        action: String::new(),
        target_version: None,
        stage: InstallStage::Idle,
        cancellable: false,
        started_at: String::new(),
        updated_at: String::new(),
        error: None,
    }
}

#[cfg(test)]
#[path = "lifecycle_tests.rs"]
mod tests;
