use std::fs;
use std::io::{self, Cursor, Read, Seek, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use uuid::Uuid;
use zip::ZipArchive;

use super::{LifecycleError, ReconcileReport, ZipLimits, io_err};
use crate::plugin::manifest::{PluginCurrentRecord, validate_plugin_id, validate_relative_path};

const MAX_MANIFEST_PEEK_BYTES: u64 = 1024 * 1024;
const BACKUP_DIR_PREFIX: &str = ".backup-";

pub(super) struct CleanupGuard(pub(super) PathBuf);

impl Drop for CleanupGuard {
    fn drop(&mut self) {
        let _ = if self.0.is_dir() {
            fs::remove_dir_all(&self.0)
        } else {
            fs::remove_file(&self.0)
        };
    }
}

pub(super) struct VersionPlacement {
    version_dir: PathBuf,
    backup_dir: Option<PathBuf>,
    committed: bool,
}

impl VersionPlacement {
    pub(super) fn place(
        staging: &Path,
        vdir: &Path,
        ver: &str,
        op_id: &str,
    ) -> Result<Self, LifecycleError> {
        let root = vdir
            .parent()
            .ok_or_else(|| LifecycleError::Io(vdir.to_path_buf(), io::Error::other("no parent")))?;
        fs::create_dir_all(root).map_err(io_err(root))?;
        let backup = if vdir.exists() {
            let b = root.join(format!("{BACKUP_DIR_PREFIX}{ver}-{op_id}"));
            fs::rename(vdir, &b).map_err(io_err(vdir))?;
            Some(b)
        } else {
            None
        };
        if let Err(e) = fs::rename(staging, vdir) {
            if let Some(b) = &backup {
                let _ = fs::rename(b, vdir);
            }
            return Err(LifecycleError::Io(vdir.to_path_buf(), e));
        }
        Ok(Self {
            version_dir: vdir.to_path_buf(),
            backup_dir: backup,
            committed: false,
        })
    }

    pub(super) fn rollback(&mut self) {
        if self.committed {
            return;
        }
        let _ = fs::remove_dir_all(&self.version_dir);
        if let Some(b) = self.backup_dir.take() {
            let _ = fs::rename(&b, &self.version_dir);
        }
        self.committed = true;
    }

    pub(super) fn commit(mut self) {
        self.committed = true;
        if let Some(b) = self.backup_dir.take() {
            let _ = fs::remove_dir_all(b);
        }
    }
}

impl Drop for VersionPlacement {
    fn drop(&mut self) {
        self.rollback();
    }
}

fn open_checked_zip<R: Read + Seek>(
    reader: R,
    limits: ZipLimits,
) -> Result<ZipArchive<R>, LifecycleError> {
    let arc = ZipArchive::new(reader).map_err(|e| LifecycleError::InvalidArchive(e.to_string()))?;
    if arc.len() > limits.max_entries {
        return Err(LifecycleError::ArchiveTooManyEntries(
            limits.max_entries,
            arc.len(),
        ));
    }
    Ok(arc)
}

pub fn extract_verified_zip(
    zip_path: &Path,
    dest_dir: &Path,
    limits: ZipLimits,
) -> Result<(), LifecycleError> {
    let size = fs::metadata(zip_path).map_err(io_err(zip_path))?.len();
    if size > limits.max_archive_bytes {
        return Err(LifecycleError::ArchiveTooLarge(
            limits.max_archive_bytes,
            size,
        ));
    }
    let mut archive =
        open_checked_zip(fs::File::open(zip_path).map_err(io_err(zip_path))?, limits)?;
    fs::create_dir_all(dest_dir).map_err(io_err(dest_dir))?;

    let mut total = 0u64;
    for idx in 0..archive.len() {
        let entry = archive
            .by_index(idx)
            .map_err(|e| LifecycleError::InvalidArchive(e.to_string()))?;
        let raw = entry.name().to_string();
        if entry.is_symlink()
            || entry
                .unix_mode()
                .is_some_and(|m| (m & 0o170000) == 0o120000)
        {
            return Err(LifecycleError::UnsafeArchiveEntry {
                entry: raw,
                reason: "symlink forbidden".into(),
            });
        }
        let Some(rel) = sanitize_zip_entry(&raw, entry.is_dir())? else {
            continue;
        };
        if entry.enclosed_name().is_none() {
            return Err(LifecycleError::UnsafeArchiveEntry {
                entry: raw,
                reason: "escapes root".into(),
            });
        }
        let out = dest_dir.join(&rel);
        if entry.is_dir() {
            fs::create_dir_all(&out).map_err(io_err(&out))?;
            continue;
        }
        let rem = limits.max_archive_bytes.saturating_sub(total);
        if entry.size() > rem {
            return Err(LifecycleError::ArchiveTooLarge(
                limits.max_archive_bytes,
                total.saturating_add(entry.size()),
            ));
        }
        if let Some(p) = out.parent() {
            fs::create_dir_all(p).map_err(io_err(p))?;
        }
        let mode = entry.unix_mode();
        let mut f = fs::File::create(&out).map_err(io_err(&out))?;
        total = total.saturating_add(
            io::copy(&mut entry.take(rem.saturating_add(1)), &mut f).map_err(io_err(&out))?,
        );
        drop(f);
        if total > limits.max_archive_bytes {
            let _ = fs::remove_file(&out);
            return Err(LifecycleError::ArchiveTooLarge(
                limits.max_archive_bytes,
                total,
            ));
        }
        if let Some(m) = mode
            && (m & 0o755) != 0
        {
            set_unix_mode(&out, m & 0o755)?;
        }
    }
    Ok(())
}

fn sanitize_zip_entry(raw: &str, is_dir: bool) -> Result<Option<PathBuf>, LifecycleError> {
    if raw.is_empty() || raw.contains('\0') || raw.starts_with(['/', '\\']) {
        return Err(LifecycleError::UnsafeArchiveEntry {
            entry: raw.into(),
            reason: "empty/NUL/absolute path".into(),
        });
    }
    let trimmed = if is_dir {
        raw.trim_end_matches(['/', '\\'])
    } else {
        raw
    };
    if is_dir && matches!(trimmed, "" | ".") {
        return Ok(None);
    }
    validate_relative_path(trimmed)
        .map(Some)
        .map_err(|e| LifecycleError::UnsafeArchiveEntry {
            entry: raw.into(),
            reason: e.to_string(),
        })
}

pub(super) fn peek_plugin_id_from_zip(
    zip_bytes: &[u8],
    limits: ZipLimits,
) -> Result<String, LifecycleError> {
    let mut arc = open_checked_zip(Cursor::new(zip_bytes), limits)?;
    let entry = arc
        .by_name("manifest.json")
        .map_err(|_| LifecycleError::InvalidArchive("missing manifest.json".into()))?;
    let mut raw = Vec::new();
    entry
        .take(MAX_MANIFEST_PEEK_BYTES + 1)
        .read_to_end(&mut raw)
        .map_err(|e| LifecycleError::InvalidArchive(e.to_string()))?;
    if raw.len() as u64 > MAX_MANIFEST_PEEK_BYTES {
        return Err(LifecycleError::InvalidArchive(
            "manifest.json too large".into(),
        ));
    }
    #[derive(Deserialize)]
    struct IdOnly {
        id: String,
    }
    let parsed: IdOnly =
        serde_json::from_slice(&raw).map_err(|e| LifecycleError::InvalidArchive(e.to_string()))?;
    validate_plugin_id(&parsed.id)?;
    Ok(parsed.id)
}

#[cfg(unix)]
pub(super) fn set_unix_mode(path: &Path, mode: u32) -> Result<(), LifecycleError> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).map_err(io_err(path))
}

#[cfg(not(unix))]
pub(super) fn set_unix_mode(_path: &Path, _mode: u32) -> Result<(), LifecycleError> {
    Ok(())
}

pub(super) fn read_bytes_optional(path: &Path) -> Result<Option<Vec<u8>>, LifecycleError> {
    match fs::read(path) {
        Ok(b) => Ok(Some(b)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(LifecycleError::Io(path.to_path_buf(), e)),
    }
}

pub(super) fn read_json_optional<T: serde::de::DeserializeOwned>(
    path: &Path,
) -> Result<Option<T>, LifecycleError> {
    read_bytes_optional(path)?
        .map(|b| {
            serde_json::from_slice(&b)
                .map_err(|e| LifecycleError::CorruptState(path.to_path_buf(), e.to_string()))
        })
        .transpose()
}

pub(super) fn write_json_atomic<T: Serialize>(
    path: &Path,
    value: &T,
) -> Result<(), LifecycleError> {
    write_bytes_atomic(
        path,
        &serde_json::to_vec_pretty(value)
            .map_err(|e| LifecycleError::CorruptState(path.to_path_buf(), e.to_string()))?,
    )
}

pub(super) fn write_bytes_atomic(path: &Path, bytes: &[u8]) -> Result<(), LifecycleError> {
    if let Some(p) = path.parent() {
        fs::create_dir_all(p).map_err(io_err(p))?;
    }
    let tmp = path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(format!(
            ".{}.tmp-{}",
            path.file_name().and_then(|n| n.to_str()).unwrap_or("file"),
            Uuid::new_v4()
        ));
    {
        let mut f = fs::File::create(&tmp).map_err(io_err(&tmp))?;
        f.write_all(bytes)
            .and_then(|()| f.sync_all())
            .map_err(io_err(&tmp))?;
    }
    fs::rename(&tmp, path).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        LifecycleError::Io(path.to_path_buf(), e)
    })
}

pub(super) fn reconcile_plugin_dir_artifacts(
    pdir: &Path,
    report: &mut ReconcileReport,
) -> Result<(), LifecycleError> {
    for entry in fs::read_dir(pdir).map_err(io_err(pdir))? {
        let p = entry.map_err(io_err(pdir))?.path();
        if p.is_file()
            && p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|s| s.starts_with('.') && s.contains(".tmp-"))
        {
            fs::remove_file(&p).map_err(io_err(&p))?;
            report.cleaned_paths.push(p);
        }
    }
    let vdir = pdir.join("versions");
    if !vdir.is_dir() {
        return Ok(());
    }
    let active = read_json_optional::<PluginCurrentRecord>(&pdir.join("current.json"))
        .ok()
        .flatten()
        .map(|c| c.version);
    for entry in fs::read_dir(&vdir).map_err(io_err(&vdir))? {
        let backup = entry.map_err(io_err(&vdir))?.path();
        let Some(rest) = backup
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|s| s.strip_prefix(BACKUP_DIR_PREFIX))
            .map(str::to_string)
        else {
            continue;
        };
        if let Some(ver) = &active
            && rest.starts_with(&format!("{ver}-"))
            && !vdir.join(ver).exists()
        {
            let target = vdir.join(ver);
            fs::rename(&backup, &target).map_err(io_err(&target))?;
            report.restored_backups.push(target);
        } else {
            fs::remove_dir_all(&backup).map_err(io_err(&backup))?;
            report.cleaned_paths.push(backup);
        }
    }
    Ok(())
}
