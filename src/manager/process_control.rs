use std::time::Duration;

use crate::plugin::process_registry::RunningProcessesReport;
use crate::session::SessionHandle;

use super::{ManagerError, SessionManager};

const UNSOLICITED_SESSION_CLOSE_GRACE: Duration = Duration::from_millis(500);

impl SessionManager {
    /// Lists all running plugin adapter host processes and their plugin-reported
    /// managed agent processes with live memory usage and deduplicated totals.
    pub fn list_running_processes(&self) -> RunningProcessesReport {
        self.plugin_host.list_running_processes()
    }

    /// Stops all active sessions belonging to `plugin_id`, waits for them to reach
    /// `Stopped` without deleting history, and returns the sorted list of closed session IDs.
    pub async fn drain_session_ids_for_plugin(
        &self,
        plugin_id: &str,
    ) -> Result<Vec<String>, ManagerError> {
        let (mut closed_ids, matching): (Vec<String>, Vec<SessionHandle>) = {
            let mut guard = self.lock_active()?;
            guard.retain(|_, entry| !entry.handle.is_finished());
            let mut ids: Vec<String> = guard
                .iter()
                .filter(|(_, entry)| entry.plugin_id == plugin_id)
                .map(|(id, _)| id.clone())
                .collect();
            ids.sort();
            let handles = ids
                .iter()
                .filter_map(|id| guard.remove(id).map(|entry| entry.handle))
                .collect();
            (ids, handles)
        };

        if matching.is_empty() {
            return Ok(Vec::new());
        }

        let reason = format!("plugin '{plugin_id}' drained");
        let tasks: Vec<_> = matching
            .into_iter()
            .map(|handle| {
                let stop_reason = reason.clone();
                tokio::spawn(async move {
                    let _ = handle.stop(stop_reason).await;
                })
            })
            .collect();
        for task in tasks {
            let _ = task.await;
        }
        closed_ids.sort();
        Ok(closed_ids)
    }

    /// Cleanly stops all active sessions belonging to `plugin_id` (preserving history)
    /// and then stops the plugin adapter host process while keeping the plugin enabled.
    pub async fn stop_plugin_host(&self, plugin_id: &str) -> Result<Vec<String>, ManagerError> {
        if self.plugin_host.get_plugin(plugin_id).is_none() {
            return Err(ManagerError::UnknownPlugin(plugin_id.to_string()));
        }
        let closed_session_ids = self.drain_session_ids_for_plugin(plugin_id).await?;
        self.plugin_host.stop_plugin_host(plugin_id).await?;
        Ok(closed_session_ids)
    }

    /// Stops a specific plugin-managed agent subprocess via the running plugin adapter host,
    /// then waits for affected active sessions to transition cleanly to `Stopped` (falling
    /// back to explicit handle stop for older plugins that do not push unsolicited `session_closed`).
    pub async fn stop_managed_process(
        &self,
        plugin_id: &str,
        process_id: &str,
    ) -> Result<bool, ManagerError> {
        let trimmed = process_id.trim();
        if trimmed.is_empty() {
            return Err(ManagerError::InvalidInput(
                "process_id must not be empty".to_string(),
            ));
        }
        let affected_session_ids = self
            .plugin_host
            .managed_process_session_ids(plugin_id, trimmed);
        let stopped = self
            .plugin_host
            .stop_managed_process(plugin_id, trimmed, "stopped by operator")
            .await?;
        if stopped && !affected_session_ids.is_empty() {
            self.wait_or_stop_affected_sessions(&affected_session_ids)
                .await?;
        }
        Ok(stopped)
    }

    async fn wait_or_stop_affected_sessions(
        &self,
        session_ids: &[String],
    ) -> Result<(), ManagerError> {
        let handles: Vec<SessionHandle> = {
            let mut guard = self.lock_active()?;
            guard.retain(|_, entry| !entry.handle.is_finished());
            session_ids
                .iter()
                .filter_map(|sid| guard.get(sid).map(|entry| entry.handle.clone()))
                .collect()
        };

        let tasks: Vec<_> = handles
            .into_iter()
            .map(|handle| {
                tokio::spawn(async move {
                    if tokio::time::timeout(UNSOLICITED_SESSION_CLOSE_GRACE, handle.wait_finished())
                        .await
                        .is_err()
                    {
                        let _ = handle.stop("underlying process stopped").await;
                    }
                })
            })
            .collect();
        for task in tasks {
            let _ = task.await;
        }

        let mut guard = self.lock_active()?;
        guard.retain(|_, entry| !entry.handle.is_finished());
        Ok(())
    }
}
