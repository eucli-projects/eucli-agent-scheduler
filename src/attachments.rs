use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

/// Default maximum decoded size for a single image attachment (10 MiB).
pub const DEFAULT_MAX_ATTACHMENT_BYTES: usize = 10 * 1024 * 1024;

const HEX_DIGITS: &[u8; 16] = b"0123456789abcdef";
static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Error)]
pub enum AttachmentError {
    #[error("unsupported attachment MIME type: {0}")]
    UnsupportedMimeType(String),
    #[error("attachment data must not be empty")]
    EmptyData,
    #[error("invalid base64 attachment data: {0}")]
    InvalidBase64(String),
    #[error("attachment size {size_bytes} bytes exceeds maximum allowed {max_bytes} bytes")]
    TooLarge { size_bytes: usize, max_bytes: usize },
    #[error("invalid attachment id '{0}': expected 64 lowercase hexadecimal characters")]
    InvalidId(String),
    #[error("attachment not found: {0}")]
    NotFound(String),
    #[error("corrupt attachment '{id}': {reason}")]
    Corrupt { id: String, reason: String },
    #[error("attachment I/O error: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredAttachment {
    pub id: String,
    pub mime_type: String,
    pub size_bytes: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filename: Option<String>,
}

/// Content-addressed disk store for multimodal image attachments.
///
/// Each attachment is keyed by the lowercase hex SHA-256 digest of its raw bytes
/// and persisted under `<root_dir>/<sha256>.<ext>` alongside `<sha256>.meta.json`.
#[derive(Debug, Clone)]
pub struct AttachmentStore {
    root_dir: PathBuf,
    max_bytes: usize,
}

impl AttachmentStore {
    /// Creates an [`AttachmentStore`] anchored at `<data_dir>/attachments/`
    /// using [`DEFAULT_MAX_ATTACHMENT_BYTES`].
    pub fn from_data_dir(data_dir: impl AsRef<Path>) -> Self {
        Self::from_data_dir_with_limit(data_dir, DEFAULT_MAX_ATTACHMENT_BYTES)
    }

    /// Creates an [`AttachmentStore`] anchored at `<data_dir>/attachments/`
    /// with an explicit decoded byte cap.
    pub fn from_data_dir_with_limit(data_dir: impl AsRef<Path>, max_bytes: usize) -> Self {
        Self {
            root_dir: data_dir.as_ref().join("attachments"),
            max_bytes,
        }
    }

    /// Creates an [`AttachmentStore`] directly at `attachments_dir` with an
    /// explicit decoded byte cap.
    pub fn new(attachments_dir: impl Into<PathBuf>, max_bytes: usize) -> Self {
        Self {
            root_dir: attachments_dir.into(),
            max_bytes,
        }
    }

    pub fn root_dir(&self) -> &Path {
        &self.root_dir
    }

    pub fn max_bytes(&self) -> usize {
        self.max_bytes
    }

    /// Decodes a base64 image payload, validates MIME type and byte cap, and
    /// persists it content-addressed by SHA-256.
    pub fn put_base64(
        &self,
        mime_type: &str,
        data_base64: &str,
        filename: Option<String>,
    ) -> Result<StoredAttachment, AttachmentError> {
        let _ = resolve_allowed_mime(mime_type)?;
        let trimmed = data_base64.trim();
        if trimmed.is_empty() {
            return Err(AttachmentError::EmptyData);
        }
        let raw = STANDARD
            .decode(trimmed)
            .map_err(|err| AttachmentError::InvalidBase64(err.to_string()))?;
        self.put_bytes(mime_type, &raw, filename)
    }

    /// Validates raw image bytes and persists them content-addressed by SHA-256.
    pub fn put_bytes(
        &self,
        mime_type: &str,
        raw: &[u8],
        filename: Option<String>,
    ) -> Result<StoredAttachment, AttachmentError> {
        let (canonical_mime, ext) = resolve_allowed_mime(mime_type)?;
        if raw.is_empty() {
            return Err(AttachmentError::EmptyData);
        }
        if raw.len() > self.max_bytes {
            return Err(AttachmentError::TooLarge {
                size_bytes: raw.len(),
                max_bytes: self.max_bytes,
            });
        }

        let id = sha256_hex_lower(raw);
        fs::create_dir_all(&self.root_dir)?;

        let blob_path = self.blob_path(&id, ext);
        let meta_path = self.meta_path(&id);

        if meta_path.exists()
            && let Ok(existing) = self.read_metadata_unchecked(&id)
            && existing.mime_type == canonical_mime
            && existing.size_bytes == raw.len()
            && blob_path.exists()
        {
            return Ok(existing);
        }

        let normalized_filename = filename.and_then(|name| {
            let trimmed = name.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        });

        let stored = StoredAttachment {
            id: id.clone(),
            mime_type: canonical_mime.to_string(),
            size_bytes: raw.len(),
            filename: normalized_filename,
        };

        write_if_absent_atomic(&self.root_dir, &blob_path, &id, raw)?;
        let meta_bytes =
            serde_json::to_vec_pretty(&stored).map_err(|err| AttachmentError::Corrupt {
                id: id.clone(),
                reason: format!("failed to serialize metadata: {err}"),
            })?;
        write_if_absent_atomic(&self.root_dir, &meta_path, &id, &meta_bytes)?;

        Ok(stored)
    }

    /// Loads validated attachment metadata without reading the raw blob.
    pub fn get_metadata(&self, id: &str) -> Result<StoredAttachment, AttachmentError> {
        validate_attachment_id(id)?;
        self.read_metadata_unchecked(id)
    }

    /// Reads attachment metadata and raw bytes, verifying both ID format and
    /// SHA-256 content integrity.
    pub fn read_bytes(&self, id: &str) -> Result<(StoredAttachment, Vec<u8>), AttachmentError> {
        validate_attachment_id(id)?;
        let meta = self.read_metadata_unchecked(id)?;
        let (_, ext) =
            resolve_allowed_mime(&meta.mime_type).map_err(|_| AttachmentError::Corrupt {
                id: id.to_string(),
                reason: format!("disallowed mime_type '{}' in metadata", meta.mime_type),
            })?;

        let blob_path = self.blob_path(id, ext);
        let bytes = match fs::read(&blob_path) {
            Ok(data) => data,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Err(AttachmentError::Corrupt {
                    id: id.to_string(),
                    reason: format!("missing blob file '{}'", blob_path.display()),
                });
            }
            Err(err) => return Err(AttachmentError::Io(err)),
        };

        if bytes.len() != meta.size_bytes {
            return Err(AttachmentError::Corrupt {
                id: id.to_string(),
                reason: format!(
                    "blob size mismatch: expected {} bytes, found {} bytes",
                    meta.size_bytes,
                    bytes.len()
                ),
            });
        }
        let actual_digest = sha256_hex_lower(&bytes);
        if actual_digest != id {
            return Err(AttachmentError::Corrupt {
                id: id.to_string(),
                reason: format!("blob digest mismatch: computed '{actual_digest}'"),
            });
        }

        Ok((meta, bytes))
    }

    /// Reads attachment metadata and base64-encoded raw bytes.
    pub fn read_base64(&self, id: &str) -> Result<(StoredAttachment, String), AttachmentError> {
        let (meta, bytes) = self.read_bytes(id)?;
        Ok((meta, STANDARD.encode(&bytes)))
    }

    fn read_metadata_unchecked(&self, id: &str) -> Result<StoredAttachment, AttachmentError> {
        let meta_path = self.meta_path(id);
        let raw = match fs::read(&meta_path) {
            Ok(data) => data,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Err(AttachmentError::NotFound(id.to_string()));
            }
            Err(err) => return Err(AttachmentError::Io(err)),
        };
        let meta: StoredAttachment =
            serde_json::from_slice(&raw).map_err(|err| AttachmentError::Corrupt {
                id: id.to_string(),
                reason: format!("invalid metadata JSON: {err}"),
            })?;
        if meta.id != id {
            return Err(AttachmentError::Corrupt {
                id: id.to_string(),
                reason: format!("metadata id '{}' does not match requested id", meta.id),
            });
        }
        Ok(meta)
    }

    fn blob_path(&self, id: &str, ext: &str) -> PathBuf {
        self.root_dir.join(format!("{id}.{ext}"))
    }

    fn meta_path(&self, id: &str) -> PathBuf {
        self.root_dir.join(format!("{id}.meta.json"))
    }
}

/// Validates that `id` is strictly a 64-character lowercase hex SHA-256 string.
pub fn validate_attachment_id(id: &str) -> Result<(), AttachmentError> {
    if id.len() == 64 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        Ok(())
    } else {
        Err(AttachmentError::InvalidId(id.to_string()))
    }
}

/// Returns `(canonical_mime_type, file_extension)` for allowed image MIME types.
pub fn resolve_allowed_mime(
    mime_type: &str,
) -> Result<(&'static str, &'static str), AttachmentError> {
    match mime_type.trim().to_ascii_lowercase().as_str() {
        "image/png" => Ok(("image/png", "png")),
        "image/jpeg" => Ok(("image/jpeg", "jpg")),
        "image/webp" => Ok(("image/webp", "webp")),
        "image/gif" => Ok(("image/gif", "gif")),
        _ => Err(AttachmentError::UnsupportedMimeType(mime_type.to_string())),
    }
}

fn sha256_hex_lower(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        out.push(HEX_DIGITS[(byte >> 4) as usize] as char);
        out.push(HEX_DIGITS[(byte & 0x0f) as usize] as char);
    }
    out
}

fn write_if_absent_atomic(
    root_dir: &Path,
    target: &Path,
    id: &str,
    contents: &[u8],
) -> Result<(), AttachmentError> {
    if target.exists() {
        return Ok(());
    }
    let seq = TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_path = root_dir.join(format!(".tmp-{id}-{}-{seq}", std::process::id()));
    let write_res = (|| -> std::io::Result<()> {
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&tmp_path)?;
        file.write_all(contents)?;
        file.sync_all()?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(AttachmentError::Io(err));
    }

    match fs::rename(&tmp_path, target) {
        Ok(()) => Ok(()),
        Err(err) => {
            let _ = fs::remove_file(&tmp_path);
            if target.exists() {
                Ok(())
            } else {
                Err(AttachmentError::Io(err))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn put_dedup_and_read_round_trip() {
        let dir = tempdir().unwrap();
        let store = AttachmentStore::from_data_dir(dir.path());
        assert_eq!(store.root_dir(), dir.path().join("attachments"));
        assert_eq!(store.max_bytes(), DEFAULT_MAX_ATTACHMENT_BYTES);

        let payload = b"\x89PNG\r\n\x1a\nfake-png-payload";
        let b64 = STANDARD.encode(payload);

        let first = store
            .put_base64("IMAGE/PNG", &b64, Some("screenshot.png".to_string()))
            .unwrap();
        assert_eq!(first.id.len(), 64);
        assert_eq!(first.mime_type, "image/png");
        assert_eq!(first.size_bytes, payload.len());
        assert_eq!(first.filename.as_deref(), Some("screenshot.png"));
        assert!(store.root_dir().join(format!("{}.png", first.id)).exists());
        assert!(
            store
                .root_dir()
                .join(format!("{}.meta.json", first.id))
                .exists()
        );

        // Deduplicates identical content without duplicating files.
        let second = store
            .put_base64("image/png", &b64, Some("other-name.png".to_string()))
            .unwrap();
        assert_eq!(second.id, first.id);
        assert_eq!(second.size_bytes, first.size_bytes);

        let (meta, read_b64) = store.read_base64(&first.id).unwrap();
        assert_eq!(meta, first);
        assert_eq!(read_b64, b64);
    }

    #[test]
    fn supports_all_allowed_image_mimes_and_rejects_others() {
        let dir = tempdir().unwrap();
        let store = AttachmentStore::from_data_dir(dir.path());

        for (mime, ext) in [
            ("image/png", "png"),
            ("image/jpeg", "jpg"),
            ("image/webp", "webp"),
            ("image/gif", "gif"),
        ] {
            let data = format!("sample-data-for-{ext}");
            let stored = store
                .put_base64(mime, &STANDARD.encode(data.as_bytes()), None)
                .unwrap();
            assert_eq!(stored.mime_type, mime);
            assert!(
                store
                    .root_dir()
                    .join(format!("{}.{ext}", stored.id))
                    .exists()
            );
        }

        for bad_mime in ["image/svg+xml", "application/pdf", "text/plain", ""] {
            let err = store
                .put_base64(bad_mime, &STANDARD.encode(b"abc"), None)
                .unwrap_err();
            assert!(matches!(err, AttachmentError::UnsupportedMimeType(_)));
        }
    }

    #[test]
    fn rejects_empty_data_invalid_base64_and_oversized_payload() {
        let dir = tempdir().unwrap();
        let store = AttachmentStore::from_data_dir_with_limit(dir.path(), 8);

        assert!(matches!(
            store.put_base64("image/png", "", None).unwrap_err(),
            AttachmentError::EmptyData
        ));
        assert!(matches!(
            store.put_base64("image/png", "   ", None).unwrap_err(),
            AttachmentError::EmptyData
        ));
        assert!(matches!(
            store
                .put_base64("image/png", "%%%not-base64%%%", None)
                .unwrap_err(),
            AttachmentError::InvalidBase64(_)
        ));

        let exact = store
            .put_base64("image/png", &STANDARD.encode([1u8; 8]), None)
            .unwrap();
        assert_eq!(exact.size_bytes, 8);

        let too_big = store
            .put_base64("image/png", &STANDARD.encode([2u8; 9]), None)
            .unwrap_err();
        assert!(matches!(
            too_big,
            AttachmentError::TooLarge {
                size_bytes: 9,
                max_bytes: 8
            }
        ));
    }

    #[test]
    fn rejects_path_traversal_and_malformed_attachment_ids() {
        let dir = tempdir().unwrap();
        let store = AttachmentStore::from_data_dir(dir.path());

        let uppercase = "A".repeat(64);
        let too_short = "a".repeat(63);
        let too_long = "a".repeat(65);
        let invalid_ids = [
            "",
            "../secret",
            "..\\secret",
            "a/b",
            uppercase.as_str(),
            too_short.as_str(),
            too_long.as_str(),
            "gggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggggg",
        ];

        for bad_id in invalid_ids {
            assert!(
                matches!(
                    store.read_base64(bad_id),
                    Err(AttachmentError::InvalidId(_))
                ),
                "expected InvalidId for {bad_id:?}"
            );
            assert!(
                matches!(
                    store.get_metadata(bad_id),
                    Err(AttachmentError::InvalidId(_))
                ),
                "expected InvalidId for {bad_id:?}"
            );
        }

        let valid_missing = "0".repeat(64);
        assert!(matches!(
            store.read_base64(&valid_missing),
            Err(AttachmentError::NotFound(_))
        ));
    }

    #[test]
    fn detects_corrupted_blob_on_read() {
        let dir = tempdir().unwrap();
        let store = AttachmentStore::from_data_dir(dir.path());
        let stored = store
            .put_base64("image/png", &STANDARD.encode(b"original-bytes"), None)
            .unwrap();

        let blob_path = store.root_dir().join(format!("{}.png", stored.id));
        fs::write(&blob_path, b"tampered-bytes").unwrap();

        assert!(matches!(
            store.read_base64(&stored.id),
            Err(AttachmentError::Corrupt { .. })
        ));
    }
}
