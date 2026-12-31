use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::plugin::host::{HostResult, PluginEntry, PluginHost, PluginHostError};
use crate::plugin::process_metrics::ProcessTableSnapshot;
use crate::plugin::protocol::{WireManagedProcess, WireManagedProcessKind};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagedProcessSummary {
    pub process_id: String,
    pub kind: WireManagedProcessKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub child_process_count: Option<usize>,
    pub command: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default)]
    pub session_ids: Vec<String>,
    pub started_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginProcessGroup {
    pub plugin_id: String,
    pub plugin_name: String,
    pub running: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_memory_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_started_at: Option<String>,
    #[serde(default)]
    pub processes: Vec<ManagedProcessSummary>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunningProcessesReport {
    pub plugins: Vec<PluginProcessGroup>,
    pub total_host_processes: usize,
    pub total_agent_processes: usize,
    pub total_memory_bytes: u64,
}

impl RunningProcessesReport {
    /// Computes aggregate host/agent process counts and PID-deduplicated memory totals
    /// from the provided plugin groups (excluding inactive groups with no processes).
    pub fn from_groups(mut plugins: Vec<PluginProcessGroup>) -> Self {
        plugins.retain(|g| g.running || !g.processes.is_empty());
        plugins.sort_by(|a, b| a.plugin_id.cmp(&b.plugin_id));

        let mut seen_pids = HashSet::new();
        let mut total_host_processes = 0usize;
        let mut total_agent_processes = 0usize;
        let mut total_memory_bytes = 0u64;

        for group in &plugins {
            if group.running {
                total_host_processes += 1;
            }
            add_dedup_memory(
                group.host_pid,
                group.host_memory_bytes,
                &mut seen_pids,
                &mut total_memory_bytes,
            );
            total_agent_processes += group.processes.len();
            for proc in &group.processes {
                add_dedup_memory(
                    proc.pid,
                    proc.memory_bytes,
                    &mut seen_pids,
                    &mut total_memory_bytes,
                );
            }
        }

        Self {
            plugins,
            total_host_processes,
            total_agent_processes,
            total_memory_bytes,
        }
    }
}

fn add_dedup_memory(
    pid: Option<u32>,
    memory_bytes: Option<u64>,
    seen_pids: &mut HashSet<u32>,
    total: &mut u64,
) {
    let Some(mem) = memory_bytes else {
        return;
    };
    let should_add = match pid {
        Some(p) => seen_pids.insert(p),
        None => true,
    };
    if should_add {
        *total = total.saturating_add(mem);
    }
}

struct RawPluginProcessSnapshot {
    plugin_id: String,
    plugin_name: String,
    running: bool,
    host_pid: Option<u32>,
    host_started_at: Option<String>,
    reported: Vec<WireManagedProcess>,
}

fn collect_raw_snapshot(entry: &PluginEntry) -> Option<RawPluginProcessSnapshot> {
    let handles = entry.alive_handles();
    let primary = handles.first();
    let running = primary.is_some();
    let host_pid = primary.and_then(|h| h.pid());
    let host_started_at = primary.map(|h| h.started_at().to_string());

    let mut seen_proc_ids = HashSet::new();
    let mut reported = Vec::new();
    for handle in &handles {
        for proc in handle.reported_processes() {
            if seen_proc_ids.insert(proc.process_id.clone()) {
                reported.push(proc);
            }
        }
    }

    if !running && reported.is_empty() {
        return None;
    }

    Some(RawPluginProcessSnapshot {
        plugin_id: entry.id.clone(),
        plugin_name: entry.name.clone(),
        running,
        host_pid,
        host_started_at,
        reported,
    })
}

fn build_plugin_process_group(
    snap: RawPluginProcessSnapshot,
    table: &ProcessTableSnapshot,
    managed_root_pids: &HashSet<u32>,
    all_host_pids: &HashSet<u32>,
    mem_cache: &mut HashMap<u32, Option<u64>>,
    all_counted_pids: &mut HashSet<u32>,
) -> PluginProcessGroup {
    let mut host_excludes = managed_root_pids.clone();
    for &other_host in all_host_pids {
        if Some(other_host) != snap.host_pid {
            host_excludes.insert(other_host);
        }
    }
    let host_memory_bytes = snap.host_pid.and_then(|pid| {
        let sub = table.measure_subtree(pid, &host_excludes, mem_cache);
        all_counted_pids.extend(sub.counted_pids);
        sub.memory_bytes
    });

    let processes = snap
        .reported
        .into_iter()
        .map(|proc| {
            let (memory_bytes, child_process_count) = match proc.pid {
                Some(pid) => {
                    let mut excludes = managed_root_pids.clone();
                    excludes.remove(&pid);
                    let sub = table.measure_subtree(pid, &excludes, mem_cache);
                    all_counted_pids.extend(sub.counted_pids);
                    let children = sub.memory_bytes.map(|_| sub.child_process_count);
                    (sub.memory_bytes, children)
                }
                None => (None, None),
            };
            ManagedProcessSummary {
                process_id: proc.process_id,
                kind: proc.kind,
                pid: proc.pid,
                memory_bytes,
                child_process_count,
                command: proc.command,
                cwd: proc.cwd,
                session_ids: proc.session_ids,
                started_at: proc.started_at,
            }
        })
        .collect();

    PluginProcessGroup {
        plugin_id: snap.plugin_id,
        plugin_name: snap.plugin_name,
        running: snap.running,
        host_pid: snap.host_pid,
        host_memory_bytes,
        host_started_at: snap.host_started_at,
        processes,
    }
}

fn sum_counted_pid_memory(
    counted_pids: &HashSet<u32>,
    mem_cache: &HashMap<u32, Option<u64>>,
) -> u64 {
    counted_pids
        .iter()
        .filter_map(|pid| mem_cache.get(pid).copied().flatten())
        .fold(0u64, u64::saturating_add)
}

impl PluginHost {
    /// Lists all running plugin adapter hosts and their plugin-reported managed agent processes,
    /// enriched with live OS subtree memory usage and PID-deduplicated totals.
    pub fn list_running_processes(&self) -> RunningProcessesReport {
        let snapshots: Vec<RawPluginProcessSnapshot> = {
            let entries = self.inner.entries.read().unwrap();
            entries.values().filter_map(collect_raw_snapshot).collect()
        };

        let table = ProcessTableSnapshot::capture();
        let managed_root_pids: HashSet<u32> = snapshots
            .iter()
            .flat_map(|snap| snap.reported.iter().filter_map(|p| p.pid))
            .collect();
        let all_host_pids: HashSet<u32> = snapshots.iter().filter_map(|s| s.host_pid).collect();

        let mut mem_cache: HashMap<u32, Option<u64>> = HashMap::new();
        let mut all_counted_pids: HashSet<u32> = HashSet::new();
        let groups: Vec<PluginProcessGroup> = snapshots
            .into_iter()
            .map(|snap| {
                build_plugin_process_group(
                    snap,
                    &table,
                    &managed_root_pids,
                    &all_host_pids,
                    &mut mem_cache,
                    &mut all_counted_pids,
                )
            })
            .collect();

        let mut report = RunningProcessesReport::from_groups(groups);
        report.total_memory_bytes = sum_counted_pid_memory(&all_counted_pids, &mem_cache);
        report
    }

    /// Returns the deduplicated session IDs currently reported as attached to `(plugin_id, process_id)`.
    pub fn managed_process_session_ids(&self, plugin_id: &str, process_id: &str) -> Vec<String> {
        let entries = self.inner.entries.read().unwrap();
        let Some(entry) = entries.get(plugin_id) else {
            return Vec::new();
        };
        let mut seen = HashSet::new();
        let mut session_ids = Vec::new();
        for handle in entry.alive_handles() {
            for proc in handle.reported_processes() {
                if proc.process_id == process_id {
                    for sid in proc.session_ids {
                        if seen.insert(sid.clone()) {
                            session_ids.push(sid);
                        }
                    }
                }
            }
        }
        session_ids
    }

    /// Stops all running adapter host processes for `plugin_id` without disabling the plugin.
    pub async fn stop_plugin_host(&self, plugin_id: &str) -> HostResult<()> {
        let _lock = self.lock_for_op(plugin_id).await?;
        let taken = self
            .inner
            .entries
            .write()
            .unwrap()
            .get_mut(plugin_id)
            .map(PluginEntry::take_handles);
        let Some((handles, timeout)) = taken else {
            return Err(PluginHostError::NotFound(plugin_id.into()));
        };
        for handle in handles {
            let _ = handle.stop_gracefully(timeout).await;
        }
        Ok(())
    }

    /// Delegates a `process_stop` RPC to the running plugin host for `plugin_id`.
    pub async fn stop_managed_process(
        &self,
        plugin_id: &str,
        process_id: &str,
        reason: &str,
    ) -> HostResult<bool> {
        self.check_maintenance(plugin_id)?;
        let handle = {
            let entries = self.inner.entries.read().unwrap();
            let entry = entries
                .get(plugin_id)
                .ok_or_else(|| PluginHostError::NotFound(plugin_id.into()))?;
            let alive = entry.alive_handles();
            if alive.is_empty() {
                return Err(PluginHostError::Unavailable {
                    plugin_id: plugin_id.into(),
                    reason: "plugin host process is not running".into(),
                });
            }
            alive
                .iter()
                .find(|h| {
                    h.reported_processes()
                        .iter()
                        .any(|p| p.process_id == process_id)
                })
                .cloned()
                .unwrap_or_else(|| Arc::clone(&alive[0]))
        };
        Ok(handle.stop_managed_process(process_id, reason).await?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_managed(id: &str, pid: Option<u32>, mem: Option<u64>) -> ManagedProcessSummary {
        ManagedProcessSummary {
            process_id: id.into(),
            kind: WireManagedProcessKind::Session,
            pid,
            memory_bytes: mem,
            child_process_count: pid.map(|_| 0),
            command: "agent-cli".into(),
            cwd: Some("/repo".into()),
            session_ids: vec!["s1".into()],
            started_at: "2026-12-31T00:00:00Z".into(),
        }
    }

    #[test]
    fn report_filters_idle_groups_sorts_and_deduplicates_pid_memory() {
        let inactive = PluginProcessGroup {
            plugin_id: "idle-plugin".into(),
            plugin_name: "Idle".into(),
            running: false,
            host_pid: None,
            host_memory_bytes: None,
            host_started_at: None,
            processes: Vec::new(),
        };
        let active_b = PluginProcessGroup {
            plugin_id: "plugin-b".into(),
            plugin_name: "Plugin B".into(),
            running: true,
            host_pid: Some(100),
            host_memory_bytes: Some(1_000),
            host_started_at: Some("2026-12-31T00:00:00Z".into()),
            processes: vec![
                // Same PID as host_pid -> must NOT be double counted!
                sample_managed("proc-same-pid", Some(100), Some(1_000)),
                // Distinct PID -> counted once
                sample_managed("proc-child", Some(200), Some(2_500)),
                // Duplicate child PID -> NOT double counted
                sample_managed("proc-child-dup", Some(200), Some(2_500)),
            ],
        };
        let orphan_a = PluginProcessGroup {
            plugin_id: "plugin-a".into(),
            plugin_name: "Plugin A".into(),
            running: false,
            host_pid: None,
            host_memory_bytes: None,
            host_started_at: None,
            processes: vec![sample_managed("proc-no-pid", None, Some(500))],
        };

        let report = RunningProcessesReport::from_groups(vec![inactive, active_b, orphan_a]);
        assert_eq!(report.plugins.len(), 2);
        assert_eq!(report.plugins[0].plugin_id, "plugin-a");
        assert_eq!(report.plugins[1].plugin_id, "plugin-b");
        assert_eq!(report.total_host_processes, 1);
        assert_eq!(report.total_agent_processes, 4);
        // 1_000 (pid 100) + 2_500 (pid 200) + 500 (pid None) = 4_000
        assert_eq!(report.total_memory_bytes, 4_000);
    }
}
