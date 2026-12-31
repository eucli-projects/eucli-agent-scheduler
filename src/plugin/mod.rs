pub mod driver;
pub mod host;
pub mod lifecycle;
pub mod manifest;
pub mod process;
pub mod process_metrics;
mod process_ops;
pub mod process_registry;
pub mod protocol;
pub mod store_index;

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use serde_json::Value;

use crate::plugin::host::PluginHost;
use crate::plugin::lifecycle::{BoxFuture, PluginLifecycleHooks};
use crate::plugin::manifest::{PluginManifest, resolve_current_binary};
use crate::plugin::process::{
    DEFAULT_HANDSHAKE_TIMEOUT, DEFAULT_MIGRATION_TIMEOUT, probe_plugin_binary, run_plugin_migration,
};

/// Callback invoked before stopping a plugin so active scheduler sessions can
/// be drained cleanly without leaving orphaned turns.
pub type DrainSessionsHook =
    Arc<dyn Fn(String) -> BoxFuture<'static, Result<(), String>> + Send + Sync>;

/// Bridges [`PluginLifecycleManager`] activation pipeline hooks onto a live
/// [`PluginHost`] and optional active-session drainer.
#[derive(Clone)]
pub struct HostLifecycleHooks {
    host: PluginHost,
    drain_sessions: Option<DrainSessionsHook>,
}

impl HostLifecycleHooks {
    pub fn new(host: PluginHost, drain_sessions: Option<DrainSessionsHook>) -> Self {
        Self {
            host,
            drain_sessions,
        }
    }
}

impl PluginLifecycleHooks for HostLifecycleHooks {
    fn drain_and_stop(&self, plugin_id: &str) -> BoxFuture<'_, Result<(), String>> {
        let host = self.host.clone();
        let drain_sessions = self.drain_sessions.clone();
        let plugin_id = plugin_id.to_string();
        Box::pin(async move {
            if let Some(drainer) = drain_sessions {
                drainer(plugin_id.clone()).await?;
            }
            host.drain_and_stop_plugin(&plugin_id)
                .await
                .map_err(|err| err.to_string())
        })
    }

    fn probe_staged_binary(
        &self,
        manifest: &PluginManifest,
        version_dir: &Path,
        config: &BTreeMap<String, Value>,
    ) -> BoxFuture<'_, Result<(), String>> {
        let manifest = manifest.clone();
        let version_dir = version_dir.to_path_buf();
        let config = config.clone();
        let host_version = self.host.host_version().to_string();
        Box::pin(async move {
            let binary =
                resolve_current_binary(&manifest, &version_dir).map_err(|err| err.to_string())?;
            probe_plugin_binary(
                &binary,
                &manifest,
                &config,
                &host_version,
                DEFAULT_HANDSHAKE_TIMEOUT,
            )
            .await
            .map(|_| ())
            .map_err(|err| err.to_string())
        })
    }

    fn migrate_plugin_data(
        &self,
        manifest: &PluginManifest,
        version_dir: &Path,
        data_dir: &Path,
    ) -> BoxFuture<'_, Result<(), String>> {
        let manifest = manifest.clone();
        let version_dir = version_dir.to_path_buf();
        let data_dir = data_dir.to_path_buf();
        Box::pin(async move {
            let binary =
                resolve_current_binary(&manifest, &version_dir).map_err(|err| err.to_string())?;
            run_plugin_migration(&binary, &data_dir, DEFAULT_MIGRATION_TIMEOUT)
                .await
                .map(|_| ())
                .map_err(|err| err.to_string())
        })
    }

    fn refresh_plugin(&self, plugin_id: &str) -> BoxFuture<'_, Result<(), String>> {
        let host = self.host.clone();
        let plugin_id = plugin_id.to_string();
        Box::pin(async move {
            host.reload_plugin(&plugin_id)
                .await
                .map(|_| ())
                .map_err(|err| err.to_string())
        })
    }

    fn remove_plugin(&self, plugin_id: &str) -> BoxFuture<'_, Result<(), String>> {
        let host = self.host.clone();
        let plugin_id = plugin_id.to_string();
        Box::pin(async move {
            host.remove_plugin_state(&plugin_id)
                .await
                .map_err(|err| err.to_string())
        })
    }
}
