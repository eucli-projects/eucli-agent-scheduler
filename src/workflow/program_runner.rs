use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::sync::watch;

use super::process_tree::ProcessTreeGuard;

const MAX_CAPTURED_STREAM_BYTES: usize = 16 * 1024 * 1024;
const PIPE_READ_CHUNK_BYTES: usize = 8192;
const ETXTBSY_MAX_RETRIES: u32 = 8;
const ETXTBSY_BASE_BACKOFF_MS: u64 = 10;

pub type OutputChunkCallback = Arc<dyn Fn(&'static str, String) + Send + Sync>;

#[derive(Debug, Clone)]
pub struct ProgramRunRequest {
    pub command: String,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub stdin: Option<String>,
    pub env: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProgramOutcome {
    Completed {
        exit_code: i32,
        stdout: String,
        stderr: String,
    },
    Failed {
        exit_code: Option<i32>,
        stdout: String,
        stderr: String,
        error: String,
    },
    Cancelled {
        stdout: String,
        stderr: String,
    },
}

/// Runs a real OS subprocess inside a `ProcessTreeGuard` (Windows Job Object / Unix process group),
/// streaming stdout/stderr chunks while capturing full output and enforcing tree termination on cancel.
///
/// Intentionally imposes NO hardcoded execution timeout; liveness is governed by actual process exit
/// or explicit workflow cancellation.
pub async fn run_program_node(
    req: ProgramRunRequest,
    mut cancel_rx: watch::Receiver<bool>,
    on_output: OutputChunkCallback,
) -> ProgramOutcome {
    if *cancel_rx.borrow() {
        return ProgramOutcome::Cancelled {
            stdout: String::new(),
            stderr: String::new(),
        };
    }

    let mut cmd = Command::new(&req.command);
    cmd.args(&req.args)
        .current_dir(&req.cwd)
        .envs(&req.env)
        .stdin(if req.stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let mut tree_guard = match ProcessTreeGuard::prepare(&mut cmd) {
        Ok(guard) => guard,
        Err(err) => {
            return ProgramOutcome::Failed {
                exit_code: None,
                stdout: String::new(),
                stderr: String::new(),
                error: format!("failed to prepare process tree guard: {err}"),
            };
        }
    };

    let mut child = match spawn_program_command(&mut cmd).await {
        Ok(child) => child,
        Err(err) => {
            return ProgramOutcome::Failed {
                exit_code: None,
                stdout: String::new(),
                stderr: String::new(),
                error: format!("failed to spawn program '{}': {err}", req.command),
            };
        }
    };
    tree_guard.attach(&child);

    let stdin_task = spawn_stdin_writer(child.stdin.take(), req.stdin);
    let stdout_task = child
        .stdout
        .take()
        .map(|pipe| tokio::spawn(drain_stream(pipe, "stdout", Arc::clone(&on_output))));
    let stderr_task = child
        .stderr
        .take()
        .map(|pipe| tokio::spawn(drain_stream(pipe, "stderr", on_output)));

    let wait_res = tokio::select! {
        biased;
        _ = wait_cancelled(&mut cancel_rx) => None,
        status = child.wait() => Some(status),
    };

    if let Some(task) = stdin_task {
        task.abort();
    }

    let Some(status_res) = wait_res else {
        tree_guard.terminate_tree(&mut child).await;
        let stdout = join_output_after_cancel(stdout_task).await;
        let stderr = join_output_after_cancel(stderr_task).await;
        return ProgramOutcome::Cancelled { stdout, stderr };
    };

    let stdout = join_output(stdout_task).await;
    let stderr = join_output(stderr_task).await;

    match status_res {
        Ok(status) => match status.code() {
            Some(0) => ProgramOutcome::Completed {
                exit_code: 0,
                stdout,
                stderr,
            },
            code => {
                let error = match code {
                    Some(c) => format!("program '{}' exited with status code {c}", req.command),
                    None => format!("program '{}' terminated by signal", req.command),
                };
                ProgramOutcome::Failed {
                    exit_code: code,
                    stdout,
                    stderr,
                    error,
                }
            }
        },
        Err(err) => ProgramOutcome::Failed {
            exit_code: None,
            stdout,
            stderr,
            error: format!("failed waiting for program '{}': {err}", req.command),
        },
    }
}

async fn spawn_program_command(cmd: &mut Command) -> std::io::Result<tokio::process::Child> {
    let mut attempt: u32 = 0;
    loop {
        match cmd.spawn() {
            Ok(child) => return Ok(child),
            Err(err)
                if err.kind() == std::io::ErrorKind::ExecutableFileBusy
                    && attempt < ETXTBSY_MAX_RETRIES =>
            {
                attempt += 1;
                tokio::time::sleep(std::time::Duration::from_millis(
                    ETXTBSY_BASE_BACKOFF_MS * u64::from(attempt),
                ))
                .await;
            }
            Err(err) => return Err(err),
        }
    }
}

fn spawn_stdin_writer(
    stdin: Option<tokio::process::ChildStdin>,
    payload: Option<String>,
) -> Option<tokio::task::JoinHandle<()>> {
    let (mut pipe, data) = (stdin?, payload?);
    Some(tokio::spawn(async move {
        let _ = pipe.write_all(data.as_bytes()).await;
        let _ = pipe.shutdown().await;
    }))
}

async fn drain_stream<R>(
    mut reader: R,
    stream_name: &'static str,
    on_output: OutputChunkCallback,
) -> String
where
    R: AsyncRead + Unpin,
{
    let mut captured = Vec::new();
    let mut buf = [0u8; PIPE_READ_CHUNK_BYTES];
    loop {
        match reader.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let slice = &buf[..n];
                let remaining = MAX_CAPTURED_STREAM_BYTES.saturating_sub(captured.len());
                if remaining > 0 {
                    captured.extend_from_slice(&slice[..n.min(remaining)]);
                }
                let text = String::from_utf8_lossy(slice).into_owned();
                if !text.is_empty() {
                    on_output(stream_name, text);
                }
            }
        }
    }
    String::from_utf8_lossy(&captured).into_owned()
}

async fn join_output(handle: Option<tokio::task::JoinHandle<String>>) -> String {
    match handle {
        Some(h) => h.await.unwrap_or_default(),
        None => String::new(),
    }
}

async fn join_output_after_cancel(handle: Option<tokio::task::JoinHandle<String>>) -> String {
    const CANCEL_PIPE_DRAIN_GRACE: std::time::Duration = std::time::Duration::from_millis(250);
    let Some(mut h) = handle else {
        return String::new();
    };
    match tokio::time::timeout(CANCEL_PIPE_DRAIN_GRACE, &mut h).await {
        Ok(Ok(out)) => out,
        _ => {
            h.abort();
            String::new()
        }
    }
}

async fn wait_cancelled(rx: &mut watch::Receiver<bool>) {
    while !*rx.borrow() {
        if rx.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use tempfile::tempdir;

    use super::*;

    fn echo_program_request(cwd: PathBuf, text: &str) -> ProgramRunRequest {
        if cfg!(windows) {
            ProgramRunRequest {
                command: "powershell".into(),
                args: vec![
                    "-NoProfile".into(),
                    "-Command".into(),
                    format!("[Console]::Out.Write('{text}')"),
                ],
                cwd,
                stdin: None,
                env: BTreeMap::new(),
            }
        } else {
            ProgramRunRequest {
                command: "sh".into(),
                args: vec!["-c".into(), format!("printf '%s' '{text}'")],
                cwd,
                stdin: None,
                env: BTreeMap::new(),
            }
        }
    }

    #[tokio::test]
    async fn runs_program_captures_stdout_and_reports_nonzero_exit() {
        let dir = tempdir().unwrap();
        let (_tx, rx) = watch::channel(false);
        let chunks = Arc::new(Mutex::new(Vec::<(&'static str, String)>::new()));
        let chunks_cb = Arc::clone(&chunks);
        let cb: OutputChunkCallback = Arc::new(move |stream, chunk| {
            chunks_cb.lock().unwrap().push((stream, chunk));
        });

        let outcome = run_program_node(
            echo_program_request(dir.path().to_path_buf(), "hello-program"),
            rx.clone(),
            cb.clone(),
        )
        .await;
        assert_eq!(
            outcome,
            ProgramOutcome::Completed {
                exit_code: 0,
                stdout: "hello-program".into(),
                stderr: String::new(),
            }
        );
        assert!(!chunks.lock().unwrap().is_empty());

        let fail_req = if cfg!(windows) {
            ProgramRunRequest {
                command: "cmd".into(),
                args: vec!["/C".into(), "exit 7".into()],
                cwd: dir.path().to_path_buf(),
                stdin: None,
                env: BTreeMap::new(),
            }
        } else {
            ProgramRunRequest {
                command: "sh".into(),
                args: vec!["-c".into(), "exit 7".into()],
                cwd: dir.path().to_path_buf(),
                stdin: None,
                env: BTreeMap::new(),
            }
        };
        let failed = run_program_node(fail_req, rx, cb).await;
        assert!(matches!(
            failed,
            ProgramOutcome::Failed {
                exit_code: Some(7),
                ..
            }
        ));
    }
}
