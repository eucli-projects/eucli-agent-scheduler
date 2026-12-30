use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::{Child, Command};
use uuid::Uuid;

use crate::plugin::manifest::PluginManifest;
use crate::plugin::protocol::{MigrationReport, decode_migration_report};

use super::process::{
    PluginProcessConfig, PluginProcessError, PluginProcessHandle, PluginReadyInfo,
};

pub const DEFAULT_MIGRATION_TIMEOUT: Duration = Duration::from_secs(30);

const MAX_MIGRATION_STDERR_BYTES: usize = 4096;
const ETXTBSY_MAX_RETRIES: u32 = 8;
const ETXTBSY_BASE_BACKOFF_MS: u64 = 10;

type ProcResult<T> = Result<T, PluginProcessError>;

struct TempProbeDir(PathBuf);
impl Drop for TempProbeDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub async fn run_plugin_migration(
    binary: &Path,
    data_dir: &Path,
    timeout: Duration,
) -> ProcResult<MigrationReport> {
    run_plugin_migration_with_env(binary, data_dir, &BTreeMap::new(), timeout).await
}

pub async fn run_plugin_migration_with_env(
    binary: &Path,
    data_dir: &Path,
    extra_env: &BTreeMap<String, String>,
    timeout: Duration,
) -> ProcResult<MigrationReport> {
    use PluginProcessError::*;
    let spawn_err = |source| SpawnFailed {
        binary: binary.into(),
        source,
    };
    tokio::fs::create_dir_all(data_dir)
        .await
        .map_err(spawn_err)?;
    let mut cmd = Command::new(binary);
    cmd.arg("--data-migration").arg(data_dir).envs(extra_env);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = spawn_command(&mut cmd).await.map_err(spawn_err)?;
    let out_task = tokio::spawn(drain_pipe(child.stdout.take().unwrap(), usize::MAX));
    let err_task = tokio::spawn(drain_pipe(
        child.stderr.take().unwrap(),
        MAX_MIGRATION_STDERR_BYTES,
    ));
    let status = match tokio::time::timeout(timeout, child.wait()).await {
        Ok(Ok(s)) => s,
        other => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            return match other {
                Ok(Err(source)) => Err(spawn_err(source)),
                _ => Err(MigrationTimeout {
                    binary: binary.into(),
                    timeout,
                    stderr: err_task.await.unwrap_or_default(),
                }),
            };
        }
    };
    let (out, stderr) = (
        out_task.await.unwrap_or_default(),
        err_task.await.unwrap_or_default(),
    );
    let fail = |reason| MigrationFailed {
        binary: binary.into(),
        exit_code: status.code(),
        reason,
        stderr: stderr.clone(),
    };
    let parsed = decode_migration_report(out.trim());
    if !status.success() {
        return Err(fail(
            parsed
                .ok()
                .and_then(|r| r.error)
                .unwrap_or_else(|| format!("non-zero exit ({status})")),
        ));
    }
    let report = parsed.map_err(|e| fail(format!("invalid migration JSON: {e}")))?;
    if !report.is_allowed() {
        return Err(fail(report.error.unwrap_or_else(|| {
            format!(
                "disallowed migration ({:?}/{:?})",
                report.status, report.migration_state
            )
        })));
    }
    Ok(report)
}

pub async fn probe_plugin_binary(
    binary: &Path,
    manifest: &PluginManifest,
    plugin_config: &BTreeMap<String, Value>,
    host_version: &str,
    timeout: Duration,
) -> ProcResult<PluginReadyInfo> {
    let dir = std::env::temp_dir().join(format!(
        "eucli-plugin-probe-{}-{}",
        manifest.id,
        Uuid::new_v4()
    ));
    std::fs::create_dir_all(&dir).map_err(|source| PluginProcessError::Io {
        plugin_id: manifest.id.clone(),
        source,
    })?;
    let _guard = TempProbeDir(dir.clone());
    let handle = PluginProcessHandle::spawn(PluginProcessConfig {
        plugin_id: manifest.id.clone(),
        binary: binary.into(),
        data_directory: dir,
        host_version: host_version.into(),
        plugin_config: plugin_config.clone(),
        extra_env: BTreeMap::new(),
        handshake_timeout: timeout,
        control_rpc_timeout: timeout,
        heartbeat_interval: Duration::ZERO,
        heartbeat_timeout: timeout,
    })
    .await?;
    let ready = handle.ready_info().clone();
    let stop_lim = Duration::from_millis(manifest.hosting.stop_timeout_ms).min(timeout);
    handle.stop_gracefully(stop_lim).await?;
    match handle.exit_info() {
        Some(i) if i.clean_stop && i.exit_code == Some(0) => Ok(ready),
        other => Err(PluginProcessError::Protocol {
            plugin_id: manifest.id.clone(),
            message: format!("probe stop not clean: {other:?}"),
        }),
    }
}

/// Spawns `cmd`, retrying strictly on transient `ExecutableFileBusy` (`ETXTBSY`, errno 26)
/// caused by the multi-threaded Linux `fork()`/`execve()` FD-inheritance race on freshly
/// extracted plugin binaries. All other spawn errors fail fast on the first attempt.
pub(super) async fn spawn_command(cmd: &mut Command) -> std::io::Result<Child> {
    let mut attempt: u32 = 0;
    loop {
        match cmd.spawn() {
            Ok(child) => return Ok(child),
            Err(err)
                if err.kind() == std::io::ErrorKind::ExecutableFileBusy
                    && attempt < ETXTBSY_MAX_RETRIES =>
            {
                attempt += 1;
                tokio::time::sleep(Duration::from_millis(
                    ETXTBSY_BASE_BACKOFF_MS * u64::from(attempt),
                ))
                .await;
            }
            Err(err) => return Err(err),
        }
    }
}

async fn drain_pipe<R: AsyncRead + Unpin>(mut reader: R, max_bytes: usize) -> String {
    let mut buf = Vec::new();
    let _ = reader.read_to_end(&mut buf).await;
    trim_tail_utf8(&String::from_utf8_lossy(&buf), max_bytes)
}

pub(super) fn trim_tail_utf8(input: &str, max_bytes: usize) -> String {
    if input.len() <= max_bytes {
        return input.to_string();
    }
    let mut start = input.len() - max_bytes;
    while start < input.len() && !input.is_char_boundary(start) {
        start += 1;
    }
    input[start..].to_string()
}
