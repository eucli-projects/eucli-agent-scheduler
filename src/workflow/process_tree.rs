//! Cross-platform process-tree containment and termination for workflow program nodes.
//!
//! - On Windows: creates a Job Object with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`, assigns
//!   the spawned child immediately, and calls `TerminateJobObject` (with `taskkill /T /F`
//!   fallback) so the child and all descendant grandchildren are terminated cleanly.
//! - On Unix: places the spawned child into its own process group (`setpgid(0, 0)`) via
//!   `pre_exec`, and terminates the entire process group via `SIGTERM` -> grace -> `SIGKILL`.

use std::time::Duration;

use tokio::process::{Child, Command};

#[cfg(unix)]
const PROGRAM_STOP_GRACE: Duration = Duration::from_millis(500);
#[cfg(windows)]
const WINDOWS_TASKKILL_TIMEOUT: Duration = Duration::from_secs(5);

pub struct ProcessTreeGuard {
    #[cfg(windows)]
    job: Option<windows_job::JobHandle>,
    #[cfg(windows)]
    assigned: bool,
    #[cfg(unix)]
    pgid: Option<i32>,
}

impl ProcessTreeGuard {
    /// Configures `cmd` before spawning (sets Unix `setpgid` or creates Windows Job Object).
    pub fn prepare(cmd: &mut Command) -> Result<Self, std::io::Error> {
        #[cfg(windows)]
        {
            let _ = cmd;
            let job = windows_job::JobHandle::create_kill_on_close()?;
            Ok(Self {
                job: Some(job),
                assigned: false,
            })
        }

        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            // SAFETY: `setpgid(0, 0)` is async-signal-safe per POSIX.
            unsafe {
                cmd.pre_exec(|| {
                    if unix_pg::setpgid(0, 0) != 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
            Ok(Self { pgid: None })
        }
    }

    /// Attaches the spawned child process to the process-tree guard.
    pub fn attach(&mut self, child: &Child) {
        #[cfg(windows)]
        {
            if let (Some(job), Some(handle)) = (&self.job, child.raw_handle()) {
                match job.assign_process(handle) {
                    Ok(()) => self.assigned = true,
                    Err(err) => {
                        tracing::warn!(
                            pid = ?child.id(),
                            error = %err,
                            "failed to assign program child to Windows Job Object; taskkill fallback armed"
                        );
                    }
                }
            }
        }

        #[cfg(unix)]
        {
            if let Some(pid) = child.id()
                && let Ok(pgid) = i32::try_from(pid)
            {
                self.pgid = Some(pgid);
            }
        }
    }

    /// Terminates the child and its entire descendant process tree, then reaps the child.
    pub async fn terminate_tree(&mut self, child: &mut Child) {
        #[cfg(windows)]
        {
            let pid = child.id();
            if let Some(job) = self.job.take() {
                job.terminate();
                drop(job);
            }
            if !self.assigned
                && let Some(pid) = pid
            {
                let mut tk = Command::new("taskkill");
                tk.args(["/PID", &pid.to_string(), "/T", "/F"])
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null());
                let _ = tokio::time::timeout(WINDOWS_TASKKILL_TIMEOUT, tk.status()).await;
            }
            let _ = child.kill().await;
            let _ = child.wait().await;
        }

        #[cfg(unix)]
        {
            if let Some(pgid) = self.pgid {
                unix_pg::signal_group(pgid, unix_pg::SIGTERM);
                if tokio::time::timeout(PROGRAM_STOP_GRACE, child.wait())
                    .await
                    .is_ok()
                {
                    // Sweep any lingering grandchildren even after root exits.
                    unix_pg::signal_group(pgid, unix_pg::SIGKILL);
                    return;
                }
                unix_pg::signal_group(pgid, unix_pg::SIGKILL);
            } else {
                let _ = child.kill().await;
            }
            let _ = child.wait().await;
        }
    }
}

#[cfg(windows)]
mod windows_job {
    use std::ffi::c_void;
    use std::mem::{size_of, zeroed};
    use std::ptr::null_mut;

    const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS: u32 = 9;
    const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;

    #[repr(C)]
    struct JobObjectBasicLimitInformation {
        per_process_user_time_limit: i64,
        per_job_user_time_limit: i64,
        limit_flags: u32,
        minimum_working_set_size: usize,
        maximum_working_set_size: usize,
        active_process_limit: u32,
        affinity: usize,
        priority_class: u32,
        scheduling_class: u32,
    }

    #[repr(C)]
    struct IoCounters {
        read_operation_count: u64,
        write_operation_count: u64,
        other_operation_count: u64,
        read_transfer_count: u64,
        write_transfer_count: u64,
        other_transfer_count: u64,
    }

    #[repr(C)]
    struct JobObjectExtendedLimitInformation {
        basic_limit_information: JobObjectBasicLimitInformation,
        io_info: IoCounters,
        process_memory_limit: usize,
        job_memory_limit: usize,
        peak_process_memory_used: usize,
        peak_job_memory_used: usize,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateJobObjectW(lp_job_attributes: *mut c_void, lp_name: *const u16) -> *mut c_void;
        fn SetInformationJobObject(
            h_job: *mut c_void,
            job_object_information_class: u32,
            lp_job_object_information: *const c_void,
            cb_job_object_information_length: u32,
        ) -> i32;
        fn AssignProcessToJobObject(h_job: *mut c_void, h_process: *mut c_void) -> i32;
        fn TerminateJobObject(h_job: *mut c_void, u_exit_code: u32) -> i32;
        fn CloseHandle(h_object: *mut c_void) -> i32;
    }

    pub(super) struct JobHandle(*mut c_void);

    // SAFETY: Windows kernel HANDLEs are process-wide opaque identifiers safe to send across threads.
    unsafe impl Send for JobHandle {}

    impl JobHandle {
        pub(super) fn create_kill_on_close() -> Result<Self, std::io::Error> {
            // SAFETY: Valid null pointers request an anonymous Job Object with default security.
            let raw = unsafe { CreateJobObjectW(null_mut(), std::ptr::null()) };
            if raw.is_null() {
                return Err(std::io::Error::last_os_error());
            }
            let handle = Self(raw);

            // SAFETY: `JobObjectExtendedLimitInformation` is a C ABI POD struct; zero-init is valid.
            let mut info: JobObjectExtendedLimitInformation = unsafe { zeroed() };
            info.basic_limit_information.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;

            let ok = unsafe {
                SetInformationJobObject(
                    handle.0,
                    JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS,
                    (&raw const info).cast::<c_void>(),
                    size_of::<JobObjectExtendedLimitInformation>() as u32,
                )
            };
            if ok == 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(handle)
        }

        pub(super) fn assign_process(
            &self,
            process_handle: *mut c_void,
        ) -> Result<(), std::io::Error> {
            // SAFETY: Both handles are valid Windows kernel handles owned by this process.
            let ok = unsafe { AssignProcessToJobObject(self.0, process_handle) };
            if ok == 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        }

        pub(super) fn terminate(&self) {
            // SAFETY: `self.0` is an open Job Object handle until `Drop`.
            unsafe {
                let _ = TerminateJobObject(self.0, 1);
            }
        }
    }

    impl Drop for JobHandle {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: Closing our owned Job Object handle once on drop.
                unsafe {
                    let _ = CloseHandle(self.0);
                }
                self.0 = null_mut();
            }
        }
    }
}

#[cfg(unix)]
mod unix_pg {
    pub(super) const SIGTERM: i32 = 15;
    pub(super) const SIGKILL: i32 = 9;

    unsafe extern "C" {
        pub(super) fn setpgid(pid: i32, pgid: i32) -> i32;
        fn kill(pid: i32, sig: i32) -> i32;
    }

    pub(super) fn signal_group(pgid: i32, sig: i32) {
        if pgid > 0 {
            // SAFETY: Negative PID targets the child's dedicated process group created via setpgid.
            unsafe {
                let _ = kill(-pgid, sig);
            }
        }
    }
}
