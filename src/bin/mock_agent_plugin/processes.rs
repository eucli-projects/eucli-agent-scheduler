use std::io::{BufRead, BufReader, Write};
use std::process::ExitCode;

use eucli_agent_scheduler::event::now_rfc3339;
use eucli_agent_scheduler::plugin::protocol::{
    PluginMessage, WireManagedProcess, WireManagedProcessKind,
};

use super::{MockState, OutTx, SharedState};

pub(super) struct ManagedMockProcess {
    pub(super) info: WireManagedProcess,
    child: Option<std::process::Child>,
}

impl Drop for ManagedMockProcess {
    fn drop(&mut self) {
        if let Some(child) = self.child.as_mut() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

pub(super) fn run_sleep_tree(depth: usize) -> ExitCode {
    let mut child_guard: Option<std::process::Child> = None;
    let mut pids = vec![std::process::id().to_string()];
    if depth > 0
        && let Ok(exe) = std::env::current_exe()
        && let Ok(mut child) = std::process::Command::new(exe)
            .arg("--sleep-tree")
            .arg((depth - 1).to_string())
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
    {
        if let Some(stdout) = child.stdout.take() {
            let mut reader = BufReader::new(stdout);
            let mut ready_line = String::new();
            let _ = reader.read_line(&mut ready_line);
            if let Some(rest) = ready_line.trim().strip_prefix("ready:") {
                for pid in rest.split(',').filter(|s| !s.is_empty()) {
                    pids.push(pid.to_string());
                }
            }
        }
        child_guard = Some(child);
    }
    println!("ready:{}", pids.join(","));
    let _ = std::io::stdout().flush();
    let mut line = String::new();
    let _ = std::io::stdin().read_line(&mut line);
    if let Some(mut child) = child_guard {
        let _ = child.kill();
        let _ = child.wait();
    }
    ExitCode::SUCCESS
}

fn spawn_sleep_worker() -> Option<std::process::Child> {
    let exe = std::env::current_exe().ok()?;
    std::process::Command::new(exe)
        .arg("--sleep-worker")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()
}

fn spawn_sleep_tree(depth: usize) -> Option<std::process::Child> {
    let exe = std::env::current_exe().ok()?;
    let mut child = std::process::Command::new(exe)
        .arg("--sleep-tree")
        .arg(depth.to_string())
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()?;
    if let Some(stdout) = child.stdout.take() {
        let mut reader = BufReader::new(stdout);
        let mut ready_line = String::new();
        let _ = reader.read_line(&mut ready_line);
    }
    Some(child)
}

fn emit_processes_updated(g: &MockState, out: &OutTx) {
    let processes = g
        .managed_processes
        .values()
        .map(|entry| entry.info.clone())
        .collect();
    let _ = out.send(PluginMessage::ProcessesUpdated { processes });
}

fn new_managed_proc(
    id: impl Into<String>,
    kind: WireManagedProcessKind,
    command: String,
    cwd: Option<String>,
    session_ids: Vec<String>,
    tree_depth: Option<usize>,
) -> ManagedMockProcess {
    let child = match tree_depth {
        Some(0) => spawn_sleep_worker(),
        Some(depth) => spawn_sleep_tree(depth),
        None => None,
    };
    let pid = if tree_depth.is_some() {
        child.as_ref().map(std::process::Child::id)
    } else {
        Some(std::process::id())
    };
    ManagedMockProcess {
        info: WireManagedProcess {
            process_id: id.into(),
            kind,
            pid,
            command,
            cwd,
            session_ids,
            started_at: now_rfc3339(),
        },
        child,
    }
}

pub(super) fn maybe_report_initial_processes(g: &mut MockState, out: &OutTx) {
    if !g.flag("MOCK_PLUGIN_REPORT_PROCESSES", "reportProcesses") {
        return;
    }
    let depth = g.tree_depth();
    if g.flag("MOCK_PLUGIN_REPORT_SHARED_PROCESS", "reportSharedProcess") {
        g.managed_processes.insert(
            "proc-shared".into(),
            new_managed_proc(
                "proc-shared",
                WireManagedProcessKind::Shared,
                "mock-shared-agent --acp".into(),
                None,
                Vec::new(),
                Some(depth),
            ),
        );
    }
    if g.flag(
        "MOCK_PLUGIN_REPORT_SAME_PID_PROCESS",
        "reportSamePidProcess",
    ) {
        g.managed_processes.insert(
            "proc-inprocess".into(),
            new_managed_proc(
                "proc-inprocess",
                WireManagedProcessKind::Shared,
                "mock-inprocess-worker".into(),
                None,
                Vec::new(),
                None,
            ),
        );
    }
    if !g.managed_processes.is_empty() {
        emit_processes_updated(g, out);
    }
}

pub(super) fn maybe_register_session_process(
    g: &mut MockState,
    session_id: &str,
    cwd: &str,
    out: &OutTx,
) {
    if !g.flag("MOCK_PLUGIN_REPORT_PROCESSES", "reportProcesses") {
        return;
    }
    let depth = g.tree_depth();
    if g.flag("MOCK_PLUGIN_SHARED_ONLY", "sharedOnly") {
        let entry = g
            .managed_processes
            .entry("shared:default".into())
            .or_insert_with(|| {
                new_managed_proc(
                    "shared:default",
                    WireManagedProcessKind::Shared,
                    "mock-shared-daemon --acp".into(),
                    None,
                    Vec::new(),
                    Some(depth),
                )
            });
        if !entry.info.session_ids.iter().any(|id| id == session_id) {
            entry.info.session_ids.push(session_id.to_string());
        }
        emit_processes_updated(g, out);
        return;
    }
    if let Some(shared) = g.managed_processes.get_mut("proc-shared")
        && !shared.info.session_ids.iter().any(|id| id == session_id)
    {
        shared.info.session_ids.push(session_id.to_string());
    }
    let proc_id = format!("proc-{session_id}");
    g.managed_processes.insert(
        proc_id.clone(),
        new_managed_proc(
            proc_id,
            WireManagedProcessKind::Session,
            format!("mock-agent-worker --session {session_id}"),
            Some(cwd.to_string()),
            vec![session_id.to_string()],
            Some(depth),
        ),
    );
    emit_processes_updated(g, out);
}

pub(super) fn remove_session_process(g: &mut MockState, session_id: &str, out: &OutTx) {
    let proc_id = format!("proc-{session_id}");
    let mut changed = g.managed_processes.remove(&proc_id).is_some();
    for entry in g.managed_processes.values_mut() {
        let before = entry.info.session_ids.len();
        entry.info.session_ids.retain(|id| id != session_id);
        changed |= entry.info.session_ids.len() != before;
    }
    if changed {
        emit_processes_updated(g, out);
    }
}

fn teardown_managed_process(
    g: &mut MockState,
    process_id: &str,
    req_prefix: &str,
    error: Option<String>,
    out: &OutTx,
) -> bool {
    let Some(removed) = g.managed_processes.remove(process_id) else {
        return false;
    };
    let affected = removed.info.session_ids.clone();
    drop(removed);
    for sid in &affected {
        if let Some(mut s) = g.sessions.remove(sid)
            && let Some(a) = s.active_turn.take()
        {
            let _ = a.cancel_tx.send(true);
        }
        g.managed_processes.remove(&format!("proc-{sid}"));
        for entry in g.managed_processes.values_mut() {
            entry.info.session_ids.retain(|id| id != sid);
        }
    }
    emit_processes_updated(g, out);
    for sid in affected {
        let _ = out.send(PluginMessage::SessionClosed {
            request_id: format!("{req_prefix}:{process_id}"),
            session_id: sid,
            error: error.clone(),
        });
    }
    true
}

pub(super) fn handle_process_stop(
    request_id: String,
    process_id: String,
    state: &SharedState,
    out: &OutTx,
) {
    let mut g = state.lock().unwrap();
    if teardown_managed_process(&mut g, &process_id, "process-stop", None, out) {
        let _ = out.send(PluginMessage::ProcessStopped {
            request_id,
            process_id,
            stopped: true,
            error: None,
        });
    } else {
        let _ = out.send(PluginMessage::ProcessStopped {
            request_id,
            process_id: process_id.clone(),
            stopped: false,
            error: Some(format!("managed process '{process_id}' not found")),
        });
    }
}

pub(super) fn simulate_managed_process_exit(state: &SharedState, session_id: &str, out: &OutTx) {
    let mut g = state.lock().unwrap();
    let target = g
        .managed_processes
        .iter()
        .find(|(_, entry)| entry.info.session_ids.iter().any(|id| id == session_id))
        .map(|(id, _)| id.clone());
    if let Some(process_id) = target {
        teardown_managed_process(
            &mut g,
            &process_id,
            "process-exit",
            Some("simulated crash".into()),
            out,
        );
    }
}
