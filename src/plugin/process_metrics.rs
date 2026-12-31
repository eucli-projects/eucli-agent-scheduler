//! Zero-dependency OS process memory probing (resident working set / RSS in bytes).

#[cfg(any(target_os = "linux", test))]
const LINUX_PAGE_SIZE_BYTES: u64 = 4096;

#[cfg(any(target_os = "macos", test))]
const KIB_BYTES: u64 = 1024;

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

#[cfg(any(target_os = "macos", test))]
fn parse_macos_ps_rss_bytes(output: &str) -> Option<u64> {
    let rss_kib: u64 = output.trim().parse().ok()?;
    rss_kib.checked_mul(KIB_BYTES)
}

#[cfg(windows)]
mod platform {
    use std::ffi::c_void;
    use std::mem::size_of;

    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;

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

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn OpenProcess(desired_access: u32, inherit_handle: i32, process_id: u32) -> *mut c_void;
        fn K32GetProcessMemoryInfo(
            process: *mut c_void,
            ppsmem_counters: *mut ProcessMemoryCounters,
            cb: u32,
        ) -> i32;
        fn CloseHandle(object: *mut c_void) -> i32;
    }

    struct ProcessHandle(*mut c_void);

    impl Drop for ProcessHandle {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` was returned as a valid non-null handle by `OpenProcess`.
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
        let handle = ProcessHandle(raw_handle);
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
}

#[cfg(target_os = "linux")]
mod platform {
    use super::parse_linux_statm_rss_bytes;

    pub(super) fn query_process_memory_bytes(pid: u32) -> Option<u64> {
        let raw = std::fs::read_to_string(format!("/proc/{pid}/statm")).ok()?;
        parse_linux_statm_rss_bytes(&raw)
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use std::process::Command;

    use super::parse_macos_ps_rss_bytes;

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
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
mod platform {
    pub(super) fn query_process_memory_bytes(_pid: u32) -> Option<u64> {
        None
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
    }

    #[test]
    fn zero_pid_returns_none() {
        assert_eq!(query_process_memory_bytes(0), None);
    }

    #[test]
    fn parses_linux_statm_and_macos_ps_rss() {
        assert_eq!(
            parse_linux_statm_rss_bytes("10000 512 200 10 0 400 0\n"),
            Some(512 * 4096)
        );
        assert_eq!(parse_linux_statm_rss_bytes("10000"), None);
        assert_eq!(parse_linux_statm_rss_bytes("10000 nope"), None);

        assert_eq!(parse_macos_ps_rss_bytes("  8192 \n"), Some(8192 * 1024));
        assert_eq!(parse_macos_ps_rss_bytes(""), None);
        assert_eq!(parse_macos_ps_rss_bytes("not-a-number"), None);
    }
}
