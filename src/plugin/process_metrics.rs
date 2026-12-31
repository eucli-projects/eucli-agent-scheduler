//! Zero-dependency OS process memory probing and process-tree subtree aggregation
//! (resident working set on Windows, RSS on Unix, in bytes).

use std::collections::{HashMap, HashSet, VecDeque};

#[cfg(any(target_os = "linux", test))]
const LINUX_PAGE_SIZE_BYTES: u64 = 4096;

#[cfg(any(target_os = "macos", test))]
const KIB_BYTES: u64 = 1024;

/// Aggregated resident memory and descendant metadata for a process subtree.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SubtreeMemory {
    pub memory_bytes: Option<u64>,
    pub child_process_count: usize,
    pub counted_pids: Vec<u32>,
}

/// Point-in-time snapshot of OS parent-child process relationships (and RSS on platforms
/// whose snapshot query already collects RSS in a single pass).
#[derive(Debug, Clone, Default)]
pub struct ProcessTableSnapshot {
    children_by_ppid: HashMap<u32, Vec<u32>>,
    rss_by_pid: HashMap<u32, u64>,
}

impl ProcessTableSnapshot {
    /// Captures the current OS process tree once for reuse across multiple subtree queries.
    pub fn capture() -> Self {
        platform::capture_process_table()
    }

    #[cfg(test)]
    fn from_parts(children_by_ppid: HashMap<u32, Vec<u32>>, rss_by_pid: HashMap<u32, u64>) -> Self {
        Self {
            children_by_ppid,
            rss_by_pid,
        }
    }

    /// Walks the process subtree rooted at `root_pid` using BFS, skipping any descendant
    /// present in `exclude_roots` (without traversing into excluded subtrees) and guarding
    /// against PID cycles.
    pub fn measure_subtree(
        &self,
        root_pid: u32,
        exclude_roots: &HashSet<u32>,
        mem_cache: &mut HashMap<u32, Option<u64>>,
    ) -> SubtreeMemory {
        if root_pid == 0 {
            return SubtreeMemory::default();
        }

        let mut visited = HashSet::new();
        let mut queue = VecDeque::new();
        visited.insert(root_pid);
        queue.push_back(root_pid);

        let mut counted_pids = Vec::new();
        let mut total_memory: Option<u64> = None;

        while let Some(pid) = queue.pop_front() {
            if let Some(mem) = self.memory_for_pid(pid, mem_cache) {
                total_memory = Some(total_memory.unwrap_or(0).saturating_add(mem));
            }
            counted_pids.push(pid);

            if let Some(children) = self.children_by_ppid.get(&pid) {
                for &child_pid in children {
                    if child_pid == 0 || exclude_roots.contains(&child_pid) {
                        continue;
                    }
                    if visited.insert(child_pid) {
                        queue.push_back(child_pid);
                    }
                }
            }
        }

        let child_process_count = counted_pids.len().saturating_sub(1);
        SubtreeMemory {
            memory_bytes: total_memory,
            child_process_count,
            counted_pids,
        }
    }

    fn memory_for_pid(&self, pid: u32, mem_cache: &mut HashMap<u32, Option<u64>>) -> Option<u64> {
        if let Some(&cached) = mem_cache.get(&pid) {
            return cached;
        }
        let measured = self
            .rss_by_pid
            .get(&pid)
            .copied()
            .or_else(|| query_process_memory_bytes(pid));
        mem_cache.insert(pid, measured);
        measured
    }
}

/// Queries the current resident memory (working set on Windows, RSS on Unix) of `pid` in bytes.
/// Returns `None` if `pid` is `0`, exited, inaccessible, or unsupported on the current platform.
pub fn query_process_memory_bytes(pid: u32) -> Option<u64> {
    if pid == 0 {
        return None;
    }
    platform::query_process_memory_bytes(pid)
}

#[cfg(any(target_os = "linux", test))]
fn parse_linux_statm_rss_bytes(statm: &str) -> Option<u64> {
    let rss_pages: u64 = statm.split_whitespace().nth(1)?.parse().ok()?;
    rss_pages.checked_mul(LINUX_PAGE_SIZE_BYTES)
}

#[cfg(any(target_os = "linux", test))]
fn parse_linux_proc_stat_ppid(stat: &str) -> Option<u32> {
    // Parse after the LAST ')' so comm names containing spaces or parentheses never break fields.
    let rparen = stat.rfind(')')?;
    let mut fields = stat.get(rparen + 1..)?.split_whitespace();
    let state = fields.next()?;
    if matches!(state, "Z" | "X" | "x") {
        return None;
    }
    let ppid: u32 = fields.next()?.parse().ok()?;
    (ppid != 0).then_some(ppid)
}

#[cfg(any(target_os = "macos", test))]
fn parse_macos_ps_rss_bytes(output: &str) -> Option<u64> {
    let rss_kib: u64 = output.trim().parse().ok()?;
    rss_kib.checked_mul(KIB_BYTES)
}

#[cfg(any(target_os = "macos", test))]
fn parse_macos_ps_tree_line(line: &str) -> Option<(u32, u32, u64)> {
    let mut fields = line.split_whitespace();
    let pid: u32 = fields.next()?.parse().ok()?;
    let ppid: u32 = fields.next()?.parse().ok()?;
    let rss_kib: u64 = fields.next()?.parse().ok()?;
    if pid == 0 {
        return None;
    }
    let rss_bytes = rss_kib.checked_mul(KIB_BYTES)?;
    Some((pid, ppid, rss_bytes))
}

#[cfg(windows)]
mod platform {
    use std::collections::HashMap;
    use std::ffi::c_void;
    use std::mem::size_of;

    use super::ProcessTableSnapshot;

    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    const TH32CS_SNAPPROCESS: u32 = 0x0000_0002;
    const MAX_PATH: usize = 260;
    const INVALID_HANDLE_VALUE: *mut c_void = (-1isize) as *mut c_void;

    #[repr(C)]
    #[derive(Default)]
    struct ProcessMemoryCounters {
        cb: u32,
        page_fault_count: u32,
        peak_working_set_size: usize,
        working_set_size: usize,
        quota_peak_paged_pool_usage: usize,
        quota_paged_pool_usage: usize,
        quota_peak_non_paged_pool_usage: usize,
        quota_non_paged_pool_usage: usize,
        pagefile_usage: usize,
        peak_pagefile_usage: usize,
    }

    #[repr(C)]
    pub(super) struct ProcessEntry32W {
        dw_size: u32,
        cnt_usage: u32,
        th32_process_id: u32,
        th32_default_heap_id: usize,
        th32_module_id: u32,
        cnt_threads: u32,
        th32_parent_process_id: u32,
        pc_pri_class_base: i32,
        dw_flags: u32,
        sz_exe_file: [u16; MAX_PATH],
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn OpenProcess(desired_access: u32, inherit_handle: i32, process_id: u32) -> *mut c_void;
        fn K32GetProcessMemoryInfo(
            process: *mut c_void,
            ppsmem_counters: *mut ProcessMemoryCounters,
            cb: u32,
        ) -> i32;
        fn CreateToolhelp32Snapshot(dw_flags: u32, th32_process_id: u32) -> *mut c_void;
        fn Process32FirstW(h_snapshot: *mut c_void, lppe: *mut ProcessEntry32W) -> i32;
        fn Process32NextW(h_snapshot: *mut c_void, lppe: *mut ProcessEntry32W) -> i32;
        fn CloseHandle(object: *mut c_void) -> i32;
    }

    struct KernelHandle(*mut c_void);

    impl Drop for KernelHandle {
        fn drop(&mut self) {
            if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
                // SAFETY: `self.0` is a valid non-null, non-invalid kernel handle.
                unsafe {
                    CloseHandle(self.0);
                }
            }
        }
    }

    pub(super) fn query_process_memory_bytes(pid: u32) -> Option<u64> {
        // SAFETY: `OpenProcess` is called with read-only `PROCESS_QUERY_LIMITED_INFORMATION`.
        let raw_handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if raw_handle.is_null() {
            return None;
        }
        let handle = KernelHandle(raw_handle);
        let mut counters = ProcessMemoryCounters {
            cb: size_of::<ProcessMemoryCounters>() as u32,
            ..ProcessMemoryCounters::default()
        };
        // SAFETY: `handle.0` is valid and `counters` is initialized with exact struct byte size.
        let ok = unsafe { K32GetProcessMemoryInfo(handle.0, &raw mut counters, counters.cb) };
        if ok == 0 {
            return None;
        }
        Some(counters.working_set_size as u64)
    }

    pub(super) fn capture_process_table() -> ProcessTableSnapshot {
        // SAFETY: `CreateToolhelp32Snapshot` takes read-only process snapshot flags.
        let raw_handle = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
        if raw_handle.is_null() || raw_handle == INVALID_HANDLE_VALUE {
            return ProcessTableSnapshot::default();
        }
        let handle = KernelHandle(raw_handle);
        let mut entry = ProcessEntry32W {
            dw_size: size_of::<ProcessEntry32W>() as u32,
            cnt_usage: 0,
            th32_process_id: 0,
            th32_default_heap_id: 0,
            th32_module_id: 0,
            cnt_threads: 0,
            th32_parent_process_id: 0,
            pc_pri_class_base: 0,
            dw_flags: 0,
            sz_exe_file: [0u16; MAX_PATH],
        };

        let mut children_by_ppid: HashMap<u32, Vec<u32>> = HashMap::new();
        // SAFETY: `handle.0` is valid and `entry.dw_size` is initialized to exact struct byte size.
        let mut ok = unsafe { Process32FirstW(handle.0, &raw mut entry) };
        while ok != 0 {
            if entry.th32_process_id != 0
                && entry.th32_parent_process_id != 0
                && entry.th32_process_id != entry.th32_parent_process_id
            {
                children_by_ppid
                    .entry(entry.th32_parent_process_id)
                    .or_default()
                    .push(entry.th32_process_id);
            }
            // SAFETY: `handle.0` and `entry` remain valid for subsequent enumeration calls.
            ok = unsafe { Process32NextW(handle.0, &raw mut entry) };
        }

        ProcessTableSnapshot {
            children_by_ppid,
            rss_by_pid: HashMap::new(),
        }
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use std::collections::HashMap;

    use super::{ProcessTableSnapshot, parse_linux_proc_stat_ppid, parse_linux_statm_rss_bytes};

    pub(super) fn query_process_memory_bytes(pid: u32) -> Option<u64> {
        let raw = std::fs::read_to_string(format!("/proc/{pid}/statm")).ok()?;
        parse_linux_statm_rss_bytes(&raw)
    }

    pub(super) fn capture_process_table() -> ProcessTableSnapshot {
        let Ok(entries) = std::fs::read_dir("/proc") else {
            return ProcessTableSnapshot::default();
        };
        let mut children_by_ppid: HashMap<u32, Vec<u32>> = HashMap::new();
        for entry in entries.flatten() {
            let Some(pid) = entry
                .file_name()
                .to_str()
                .and_then(|name| name.parse::<u32>().ok())
            else {
                continue;
            };
            if pid == 0 {
                continue;
            }
            let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else {
                continue;
            };
            if let Some(ppid) = parse_linux_proc_stat_ppid(&stat)
                && ppid != pid
            {
                children_by_ppid.entry(ppid).or_default().push(pid);
            }
        }
        ProcessTableSnapshot {
            children_by_ppid,
            rss_by_pid: HashMap::new(),
        }
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use std::collections::HashMap;
    use std::process::Command;

    use super::{ProcessTableSnapshot, parse_macos_ps_rss_bytes, parse_macos_ps_tree_line};

    pub(super) fn query_process_memory_bytes(pid: u32) -> Option<u64> {
        let output = Command::new("ps")
            .args(["-o", "rss=", "-p", &pid.to_string()])
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let stdout = String::from_utf8(output.stdout).ok()?;
        parse_macos_ps_rss_bytes(&stdout)
    }

    pub(super) fn capture_process_table() -> ProcessTableSnapshot {
        let Ok(output) = Command::new("ps")
            .args(["-axo", "pid=,ppid=,rss="])
            .output()
        else {
            return ProcessTableSnapshot::default();
        };
        if !output.status.success() {
            return ProcessTableSnapshot::default();
        }
        let Ok(stdout) = String::from_utf8(output.stdout) else {
            return ProcessTableSnapshot::default();
        };
        let mut children_by_ppid: HashMap<u32, Vec<u32>> = HashMap::new();
        let mut rss_by_pid: HashMap<u32, u64> = HashMap::new();
        for line in stdout.lines() {
            if let Some((pid, ppid, rss_bytes)) = parse_macos_ps_tree_line(line) {
                rss_by_pid.insert(pid, rss_bytes);
                if ppid != 0 && ppid != pid {
                    children_by_ppid.entry(ppid).or_default().push(pid);
                }
            }
        }
        ProcessTableSnapshot {
            children_by_ppid,
            rss_by_pid,
        }
    }
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
mod platform {
    use super::ProcessTableSnapshot;

    pub(super) fn query_process_memory_bytes(_pid: u32) -> Option<u64> {
        None
    }

    pub(super) fn capture_process_table() -> ProcessTableSnapshot {
        ProcessTableSnapshot::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn current_process_memory_probe_returns_positive_bytes() {
        let mem = query_process_memory_bytes(std::process::id())
            .expect("current process memory probe should succeed");
        assert!(mem > 0, "expected positive memory bytes, got {mem}");

        let snapshot = ProcessTableSnapshot::capture();
        let mut cache = HashMap::new();
        let sub = snapshot.measure_subtree(std::process::id(), &HashSet::new(), &mut cache);
        assert!(sub.memory_bytes.unwrap_or(0) >= mem);
        assert!(sub.counted_pids.contains(&std::process::id()));
    }

    #[test]
    fn zero_pid_returns_none_and_empty_subtree() {
        assert_eq!(query_process_memory_bytes(0), None);
        let snap = ProcessTableSnapshot::default();
        let mut cache = HashMap::new();
        assert_eq!(
            snap.measure_subtree(0, &HashSet::new(), &mut cache),
            SubtreeMemory::default()
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_process_entry_struct_matches_exact_win32_win64_layout() {
        let expected = if cfg!(target_pointer_width = "64") {
            568
        } else {
            556
        };
        assert_eq!(std::mem::size_of::<platform::ProcessEntry32W>(), expected);
    }

    #[test]
    fn parses_linux_statm_stat_ppid_and_macos_ps_lines() {
        assert_eq!(
            parse_linux_statm_rss_bytes("10000 512 200 10 0 400 0\n"),
            Some(512 * 4096)
        );
        assert_eq!(parse_linux_statm_rss_bytes("10000"), None);
        assert_eq!(parse_linux_statm_rss_bytes("10000 nope"), None);

        // Tricky process names with spaces and nested parentheses must parse after LAST ')'.
        assert_eq!(
            parse_linux_proc_stat_ppid("12345 (foo (bar) baz) S 6789 12345 12345 0 -1"),
            Some(6789)
        );
        assert_eq!(parse_linux_proc_stat_ppid("999 (a)b)c) R 42 1 1"), Some(42));
        assert_eq!(
            parse_linux_proc_stat_ppid("777 (defunct worker) Z 6789 1 1"),
            None
        );
        assert_eq!(parse_linux_proc_stat_ppid("1 (systemd) S 0 1 1"), None);
        assert_eq!(parse_linux_proc_stat_ppid("malformed line"), None);

        assert_eq!(parse_macos_ps_rss_bytes("  8192 \n"), Some(8192 * 1024));
        assert_eq!(parse_macos_ps_rss_bytes(""), None);
        assert_eq!(parse_macos_ps_rss_bytes("not-a-number"), None);

        assert_eq!(
            parse_macos_ps_tree_line("  200   100   4096  "),
            Some((200, 100, 4096 * 1024))
        );
        assert_eq!(parse_macos_ps_tree_line("0 0 100"), None);
        assert_eq!(parse_macos_ps_tree_line("bad"), None);
    }

    #[test]
    fn subtree_bfs_aggregates_grandchildren_prunes_exclude_roots_and_guards_cycles() {
        // Tree topology mirroring Windows `agy acp`:
        //   100 (plugin adapter host, 10 MB)
        //   ├── 101 (internal adapter helper, 2 MB)
        //   └── 200 (launcher bin/agy.exe, 5 MB)   [managed root]
        //       └── 201 (core/agy.exe, 210 MB)
        //           ├── 202 (colab-mcp.exe, 40 MB)
        //           │   └── 203 (python.exe, 80 MB)
        //           └── 200 (synthetic PID reuse cycle back to 200!)
        let children = HashMap::from([
            (100, vec![101, 200]),
            (200, vec![201]),
            (201, vec![202, 200]),
            (202, vec![203]),
        ]);
        let rss = HashMap::from([
            (100, 10_000_000),
            (101, 2_000_000),
            (200, 5_000_000),
            (201, 210_000_000),
            (202, 40_000_000),
            (203, 80_000_000),
        ]);
        let snap = ProcessTableSnapshot::from_parts(children, rss);
        let managed_roots = HashSet::from([200]);
        let mut cache = HashMap::new();

        // Adapter host excludes managed root 200 -> counts only 100 + 101 = 12 MB.
        let host = snap.measure_subtree(100, &managed_roots, &mut cache);
        assert_eq!(host.memory_bytes, Some(12_000_000));
        assert_eq!(host.child_process_count, 1);
        assert_eq!(host.counted_pids, vec![100, 101]);

        // Managed agent root 200 excludes managed_roots - {200} = {} -> counts 200+201+202+203 = 335 MB,
        // and does not infinite-loop on the synthetic 201 -> 200 cycle!
        let agent = snap.measure_subtree(200, &HashSet::new(), &mut cache);
        assert_eq!(agent.memory_bytes, Some(335_000_000));
        assert_eq!(agent.child_process_count, 3);
        assert_eq!(agent.counted_pids, vec![200, 201, 202, 203]);
    }
}
