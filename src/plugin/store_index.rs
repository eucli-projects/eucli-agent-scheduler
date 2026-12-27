use std::collections::HashSet;
use std::error::Error as StdError;
use std::fmt;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use chrono::DateTime;
use futures_util::StreamExt;
use reqwest::redirect::Policy;
use semver::{Version, VersionReq};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;
use tokio::io::AsyncWriteExt;
use tokio::sync::watch;
use tracing::warn;
use url::Url;
use uuid::Uuid;

use crate::plugin::manifest::{
    PLUGIN_PROTOCOL_VERSION, PluginCapabilities, SUPPORTED_ARCHES, SUPPORTED_OSES,
    UpstreamCompatibilitySpec, validate_plugin_id,
};

pub const STORE_CATALOG_SCHEMA_VERSION: u32 = 1;
pub const UNIVERSAL_TARGET: &str = "any";
pub const INDEX_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
pub const INDEX_FETCH_TIMEOUT: Duration = Duration::from_secs(20);
pub const DOWNLOAD_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
pub const DOWNLOAD_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
pub const MAX_INDEX_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_ARTIFACT_BYTES: u64 = 512 * 1024 * 1024;
const MAX_REDIRECT_HOPS: usize = 5;

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("plugin store index URL is not configured")]
    NotConfigured,
    #[error("invalid URL '{url}': {reason}")]
    InvalidUrl { url: String, reason: String },
    #[error("download host '{host}' in '{url}' is not in allowed_hosts")]
    DisallowedHost { url: String, host: String },
    #[error("insecure download URL '{url}': scheme '{scheme}' is not permitted for this host")]
    InsecureUrl { url: String, scheme: String },
    #[error("invalid store catalog: {0}")]
    InvalidCatalog(String),
    #[error("HTTP request failed for '{url}': {reason}")]
    HttpTransport { url: String, reason: String },
    #[error("HTTP status {status} for '{url}'")]
    HttpStatus { url: String, status: u16 },
    #[error("download timed out after {timeout_secs}s without progress for '{url}'")]
    IdleTimeout { url: String, timeout_secs: u64 },
    #[error("plugin '{0}' not found in store catalog")]
    PluginNotFound(String),
    #[error("version '{1}' not found for plugin '{0}'")]
    VersionNotFound(String, String),
    #[error("plugin '{plugin_id}' v{version} uses protocolVersion {actual} (expected {expected})")]
    UnsupportedProtocolVersion {
        plugin_id: String,
        version: String,
        expected: u32,
        actual: u32,
    },
    #[error(
        "plugin '{plugin_id}' v{version} requires '{requirement}', incompatible with '{host_version}'"
    )]
    IncompatibleVersion {
        plugin_id: String,
        version: String,
        host_version: String,
        requirement: String,
    },
    #[error("plugin '{0}' v{1} has no artifact for {2}/{3}")]
    NoMatchingArtifact(String, String, String, String),
    #[error("no compatible version for plugin '{0}' on {2}/{3} (host {1})")]
    NoCompatibleVersion(String, String, String, String),
    #[error("artifact exceeded declared size {expected} bytes (received {received} bytes)")]
    SizeExceeded { expected: u64, received: u64 },
    #[error("artifact size mismatch: expected {expected} bytes, got {actual} bytes")]
    SizeMismatch { expected: u64, actual: u64 },
    #[error("artifact SHA-256 mismatch: expected {expected}, got {actual}")]
    Sha256Mismatch { expected: String, actual: String },
    #[error("download cancelled")]
    Cancelled,
    #[error("I/O error for {0}: {1}")]
    Io(PathBuf, #[source] std::io::Error),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StoreCatalog {
    pub schema_version: u32,
    pub updated_at: String,
    pub plugins: Vec<StorePluginEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StorePluginEntry {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub homepage: Option<String>,
    pub versions: Vec<StorePluginVersion>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StorePluginVersion {
    pub version: String,
    pub published_at: String,
    pub scheduler_compatibility: String,
    pub protocol_version: u32,
    #[serde(default)]
    pub capabilities: PluginCapabilities,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upstream_compatibility: Option<UpstreamCompatibilitySpec>,
    pub artifacts: Vec<StoreArtifact>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StoreArtifact {
    pub os: String,
    pub arch: String,
    pub url: String,
    pub sha256: String,
    pub size_bytes: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResolvedStoreArtifact<'a> {
    pub version: &'a StorePluginVersion,
    pub artifact: &'a StoreArtifact,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedDownload {
    pub path: PathBuf,
    pub sha256: String,
    pub size_bytes: u64,
}

#[derive(Debug, Clone)]
pub struct StoreIndexClient {
    index_url: Option<String>,
    allowed_hosts: Vec<String>,
    cache_path: Option<PathBuf>,
    cached: Arc<RwLock<Option<StoreCatalog>>>,
}

#[derive(Debug)]
struct RedirectReject(u8, String, String);
impl fmt::Display for RedirectReject {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.1, self.2)
    }
}
impl StdError for RedirectReject {}

struct TempFileGuard(PathBuf, bool);
impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if self.1 {
            let _ = fs::remove_file(&self.0);
        }
    }
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    bytes_to_hex(&Sha256::digest(bytes))
}

fn bytes_to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn check_cat(cond: bool, msg: &str) -> Result<(), StoreError> {
    cond.then_some(())
        .ok_or_else(|| StoreError::InvalidCatalog(msg.into()))
}

fn validate_rfc3339_utc(val: &str, field: &str) -> Result<(), StoreError> {
    let dt = DateTime::parse_from_rfc3339(val)
        .map_err(|e| StoreError::InvalidCatalog(format!("invalid {field} '{val}': {e}")))?;
    check_cat(
        dt.offset().local_minus_utc() == 0,
        &format!("{field} must be UTC, got '{val}'"),
    )
}

fn validate_sha256_format(hex: &str) -> Result<(), StoreError> {
    let ok = hex.len() == 64
        && hex
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    check_cat(
        ok,
        &format!("sha256 must be 64 lowercase hex chars, got '{hex}'"),
    )
}

pub fn validate_catalog(catalog: &StoreCatalog) -> Result<(), StoreError> {
    check_cat(
        catalog.schema_version == STORE_CATALOG_SCHEMA_VERSION,
        "unsupported schemaVersion",
    )?;
    validate_rfc3339_utc(&catalog.updated_at, "updatedAt")?;
    let mut ids = HashSet::with_capacity(catalog.plugins.len());
    for p in &catalog.plugins {
        validate_plugin_id(&p.id).map_err(|e| StoreError::InvalidCatalog(e.to_string()))?;
        check_cat(
            !p.name.trim().is_empty() && ids.insert(p.id.as_str()),
            "empty name or duplicate plugin id",
        )?;
        let mut vers = HashSet::with_capacity(p.versions.len());
        for v in &p.versions {
            Version::parse(&v.version).map_err(|e| StoreError::InvalidCatalog(e.to_string()))?;
            check_cat(
                vers.insert(v.version.as_str()) && !v.artifacts.is_empty(),
                "duplicate version or empty artifacts",
            )?;
            validate_rfc3339_utc(&v.published_at, "publishedAt")?;
            VersionReq::parse(&v.scheduler_compatibility)
                .map_err(|e| StoreError::InvalidCatalog(e.to_string()))?;
            let mut targets = HashSet::with_capacity(v.artifacts.len());
            for a in &v.artifacts {
                let ok_t = (a.os == UNIVERSAL_TARGET && a.arch == UNIVERSAL_TARGET)
                    || (SUPPORTED_OSES.contains(&a.os.as_str())
                        && SUPPORTED_ARCHES.contains(&a.arch.as_str()));
                check_cat(
                    ok_t && targets.insert((&a.os, &a.arch)),
                    "unsupported or duplicate artifact target",
                )?;
                Url::parse(&a.url).map_err(|e| StoreError::InvalidCatalog(e.to_string()))?;
                validate_sha256_format(&a.sha256)?;
                check_cat(
                    a.size_bytes > 0 && a.size_bytes <= MAX_ARTIFACT_BYTES,
                    "artifact sizeBytes out of bounds",
                )?;
            }
        }
    }
    Ok(())
}

pub fn validate_download_url(raw_url: &str, allowed_hosts: &[String]) -> Result<Url, StoreError> {
    let bad = |reason: String| StoreError::InvalidUrl {
        url: raw_url.into(),
        reason,
    };
    let url = Url::parse(raw_url).map_err(|e| bad(e.to_string()))?;
    if !url.username().is_empty() || url.password().is_some() {
        return Err(bad("embedded URL credentials are forbidden".into()));
    }
    let host = url
        .host_str()
        .filter(|h| !h.is_empty())
        .ok_or_else(|| bad("missing host".into()))?
        .to_ascii_lowercase();
    if !allowed_hosts
        .iter()
        .any(|h| h.trim().eq_ignore_ascii_case(&host))
    {
        return Err(StoreError::DisallowedHost {
            url: raw_url.into(),
            host,
        });
    }
    match url.scheme() {
        "https" => Ok(url),
        "http" if matches!(host.as_str(), "127.0.0.1" | "localhost" | "::1" | "[::1]") => Ok(url),
        scheme => Err(StoreError::InsecureUrl {
            url: raw_url.into(),
            scheme: scheme.into(),
        }),
    }
}

pub fn select_artifact<'a>(
    artifacts: &'a [StoreArtifact],
    os: &str,
    arch: &str,
) -> Option<&'a StoreArtifact> {
    artifacts
        .iter()
        .find(|a| a.os == os && a.arch == arch)
        .or_else(|| {
            artifacts
                .iter()
                .find(|a| a.os == UNIVERSAL_TARGET && a.arch == UNIVERSAL_TARGET)
        })
}

fn check_version<'a>(
    id: &str,
    ver: &'a StorePluginVersion,
    host: &Version,
    host_str: &str,
    os: &str,
    arch: &str,
) -> Result<(Version, ResolvedStoreArtifact<'a>), StoreError> {
    if ver.protocol_version != PLUGIN_PROTOCOL_VERSION {
        return Err(StoreError::UnsupportedProtocolVersion {
            plugin_id: id.into(),
            version: ver.version.clone(),
            expected: PLUGIN_PROTOCOL_VERSION,
            actual: ver.protocol_version,
        });
    }
    let parsed =
        Version::parse(&ver.version).map_err(|e| StoreError::InvalidCatalog(e.to_string()))?;
    let req = VersionReq::parse(&ver.scheduler_compatibility)
        .map_err(|e| StoreError::InvalidCatalog(e.to_string()))?;
    if !req.matches(host) {
        return Err(StoreError::IncompatibleVersion {
            plugin_id: id.into(),
            version: ver.version.clone(),
            host_version: host_str.into(),
            requirement: ver.scheduler_compatibility.clone(),
        });
    }
    let artifact = select_artifact(&ver.artifacts, os, arch).ok_or_else(|| {
        StoreError::NoMatchingArtifact(id.into(), ver.version.clone(), os.into(), arch.into())
    })?;
    Ok((
        parsed,
        ResolvedStoreArtifact {
            version: ver,
            artifact,
        },
    ))
}

pub fn select_best_version<'a>(
    entry: &'a StorePluginEntry,
    host_version: &str,
    target_os: &str,
    target_arch: &str,
    requested_version: Option<&str>,
) -> Result<ResolvedStoreArtifact<'a>, StoreError> {
    let host =
        Version::parse(host_version).map_err(|e| StoreError::InvalidCatalog(e.to_string()))?;
    if let Some(req) = requested_version {
        let ver = entry
            .versions
            .iter()
            .find(|v| v.version == req)
            .ok_or_else(|| StoreError::VersionNotFound(entry.id.clone(), req.into()))?;
        return Ok(check_version(&entry.id, ver, &host, host_version, target_os, target_arch)?.1);
    }
    entry
        .versions
        .iter()
        .filter_map(|v| {
            check_version(&entry.id, v, &host, host_version, target_os, target_arch).ok()
        })
        .max_by(|(a, _), (b, _)| a.cmp(b))
        .map(|(_, r)| r)
        .ok_or_else(|| {
            StoreError::NoCompatibleVersion(
                entry.id.clone(),
                host_version.into(),
                target_os.into(),
                target_arch.into(),
            )
        })
}

impl StoreIndexClient {
    pub fn new(index_url: Option<String>, allowed_hosts: Vec<String>) -> Self {
        Self::with_cache_path(index_url, allowed_hosts, None)
    }

    pub fn with_cache_path(
        index_url: Option<String>,
        allowed_hosts: Vec<String>,
        cache_path: Option<PathBuf>,
    ) -> Self {
        let initial = cache_path.as_deref().and_then(load_disk_cache);
        Self {
            index_url,
            allowed_hosts,
            cache_path,
            cached: Arc::new(RwLock::new(initial)),
        }
    }

    pub fn index_url(&self) -> Option<&str> {
        self.index_url.as_deref()
    }
    pub fn allowed_hosts(&self) -> &[String] {
        &self.allowed_hosts
    }
    pub fn cached_catalog(&self) -> Option<StoreCatalog> {
        self.cached.read().ok().and_then(|g| g.clone())
    }

    pub async fn fetch_catalog(&self) -> Result<StoreCatalog, StoreError> {
        let raw_url = self
            .index_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or(StoreError::NotConfigured)?;
        let url = Url::parse(raw_url).map_err(|e| StoreError::InvalidUrl {
            url: raw_url.into(),
            reason: e.to_string(),
        })?;
        if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
            return Err(StoreError::InvalidUrl {
                url: raw_url.into(),
                reason: "must use http(s) with host".into(),
            });
        }
        let tx = |e: reqwest::Error| StoreError::HttpTransport {
            url: raw_url.into(),
            reason: e.to_string(),
        };
        let client = reqwest::Client::builder()
            .connect_timeout(INDEX_CONNECT_TIMEOUT)
            .timeout(INDEX_FETCH_TIMEOUT)
            .redirect(Policy::limited(MAX_REDIRECT_HOPS))
            .build()
            .map_err(tx)?;
        let resp = client.get(url).send().await.map_err(tx)?;
        if !resp.status().is_success() {
            return Err(StoreError::HttpStatus {
                url: raw_url.into(),
                status: resp.status().as_u16(),
            });
        }
        check_cat(
            resp.content_length()
                .is_none_or(|n| n <= MAX_INDEX_BYTES as u64),
            "catalog exceeds max bytes",
        )?;
        let (mut buf, mut stream) = (Vec::new(), resp.bytes_stream());
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(tx)?;
            check_cat(
                buf.len().saturating_add(chunk.len()) <= MAX_INDEX_BYTES,
                "catalog exceeded max bytes",
            )?;
            buf.extend_from_slice(&chunk);
        }
        let catalog: StoreCatalog =
            serde_json::from_slice(&buf).map_err(|e| StoreError::InvalidCatalog(e.to_string()))?;
        validate_catalog(&catalog)?;
        if let Some(p) = &self.cache_path
            && let Err(err) = write_disk_cache(p, &catalog)
        {
            warn!(path = %p.display(), error = %err, "failed to persist store index cache");
        }
        if let Ok(mut guard) = self.cached.write() {
            *guard = Some(catalog.clone());
        }
        Ok(catalog)
    }

    pub async fn download_verified_artifact(
        &self,
        artifact: &StoreArtifact,
        dest_dir: &Path,
        mut cancel_rx: Option<watch::Receiver<bool>>,
    ) -> Result<VerifiedDownload, StoreError> {
        validate_sha256_format(&artifact.sha256)?;
        check_cat(
            artifact.size_bytes > 0 && artifact.size_bytes <= MAX_ARTIFACT_BYTES,
            "invalid sizeBytes",
        )?;
        let validated_url = validate_download_url(&artifact.url, &self.allowed_hosts)?;
        if cancel_rx.as_ref().is_some_and(|r| *r.borrow()) {
            return Err(StoreError::Cancelled);
        }

        let client = build_download_client(&self.allowed_hosts, &artifact.url)?;
        let resp = tokio::select! {
            biased;
            _ = wait_cancel_opt(&mut cancel_rx) => return Err(StoreError::Cancelled),
            res = client.get(validated_url).send() => res.map_err(|e| map_dl_err(&artifact.url, e))?,
        };
        if !resp.status().is_success() {
            return Err(StoreError::HttpStatus {
                url: artifact.url.clone(),
                status: resp.status().as_u16(),
            });
        }
        if let Some(len) = resp.content_length()
            && len != artifact.size_bytes
        {
            return Err(StoreError::SizeMismatch {
                expected: artifact.size_bytes,
                actual: len,
            });
        }

        fs::create_dir_all(dest_dir).map_err(io_err(dest_dir))?;
        let part_path = dest_dir.join(format!(".download-{}.part", Uuid::new_v4()));
        let mut guard = TempFileGuard(part_path.clone(), true);
        let mut file = tokio::fs::File::create(&part_path)
            .await
            .map_err(io_err(&part_path))?;
        let (mut hasher, mut written, mut stream) = (Sha256::new(), 0u64, resp.bytes_stream());
        loop {
            let item = tokio::select! {
                biased;
                _ = wait_cancel_opt(&mut cancel_rx) => return Err(StoreError::Cancelled),
                res = tokio::time::timeout(DOWNLOAD_IDLE_TIMEOUT, stream.next()) => res.map_err(|_| StoreError::IdleTimeout {
                    url: artifact.url.clone(), timeout_secs: DOWNLOAD_IDLE_TIMEOUT.as_secs(),
                })?,
            };
            let Some(chunk_res) = item else { break };
            let chunk = chunk_res.map_err(|e| StoreError::HttpTransport {
                url: artifact.url.clone(),
                reason: e.to_string(),
            })?;
            written = written.saturating_add(chunk.len() as u64);
            if written > artifact.size_bytes {
                return Err(StoreError::SizeExceeded {
                    expected: artifact.size_bytes,
                    received: written,
                });
            }
            file.write_all(&chunk).await.map_err(io_err(&part_path))?;
            hasher.update(&chunk);
        }
        file.flush().await.map_err(io_err(&part_path))?;
        file.sync_all().await.map_err(io_err(&part_path))?;
        drop(file);

        if written != artifact.size_bytes {
            return Err(StoreError::SizeMismatch {
                expected: artifact.size_bytes,
                actual: written,
            });
        }
        let actual = bytes_to_hex(&hasher.finalize());
        if actual != artifact.sha256 {
            return Err(StoreError::Sha256Mismatch {
                expected: artifact.sha256.clone(),
                actual,
            });
        }
        guard.1 = false;
        Ok(VerifiedDownload {
            path: part_path,
            sha256: actual,
            size_bytes: written,
        })
    }
}

fn io_err(path: &Path) -> impl FnOnce(std::io::Error) -> StoreError {
    let owned = path.to_path_buf();
    move |e| StoreError::Io(owned, e)
}

fn build_download_client(
    allowed_hosts: &[String],
    url: &str,
) -> Result<reqwest::Client, StoreError> {
    let hosts = allowed_hosts.to_vec();
    let policy = Policy::custom(move |attempt| {
        if attempt.previous().len() >= MAX_REDIRECT_HOPS {
            return attempt.error("too many redirects");
        }
        let target = attempt.url().to_string();
        match validate_download_url(&target, &hosts) {
            Ok(_) => attempt.follow(),
            Err(StoreError::DisallowedHost { url, host }) => {
                attempt.error(RedirectReject(1, url, host))
            }
            Err(StoreError::InsecureUrl { url, scheme }) => {
                attempt.error(RedirectReject(2, url, scheme))
            }
            Err(err) => attempt.error(RedirectReject(3, target, err.to_string())),
        }
    });
    reqwest::Client::builder()
        .connect_timeout(DOWNLOAD_CONNECT_TIMEOUT)
        .redirect(policy)
        .build()
        .map_err(|e| StoreError::HttpTransport {
            url: url.into(),
            reason: e.to_string(),
        })
}

async fn wait_cancel_opt(rx: &mut Option<watch::Receiver<bool>>) {
    if let Some(r) = rx.as_mut()
        && r.wait_for(|&v| v).await.is_ok()
    {
        return;
    }
    std::future::pending::<()>().await;
}

fn map_dl_err(url: &str, err: reqwest::Error) -> StoreError {
    let mut cur: Option<&(dyn StdError + 'static)> = Some(&err);
    while let Some(src) = cur {
        if let Some(RedirectReject(kind, u, detail)) = src.downcast_ref::<RedirectReject>() {
            return match kind {
                1 => StoreError::DisallowedHost {
                    url: u.clone(),
                    host: detail.clone(),
                },
                2 => StoreError::InsecureUrl {
                    url: u.clone(),
                    scheme: detail.clone(),
                },
                _ => StoreError::InvalidUrl {
                    url: u.clone(),
                    reason: detail.clone(),
                },
            };
        }
        cur = src.source();
    }
    StoreError::HttpTransport {
        url: url.into(),
        reason: err.to_string(),
    }
}

fn load_disk_cache(path: &Path) -> Option<StoreCatalog> {
    let raw = fs::read_to_string(path).ok()?;
    let cat = serde_json::from_str::<StoreCatalog>(&raw)
        .inspect_err(|e| warn!(path = %path.display(), error = %e, "ignoring corrupt store cache"))
        .ok()?;
    validate_catalog(&cat)
        .inspect_err(|e| warn!(path = %path.display(), error = %e, "ignoring invalid store cache"))
        .ok()
        .map(|()| cat)
}

fn write_disk_cache(path: &Path, catalog: &StoreCatalog) -> Result<(), std::io::Error> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let payload = serde_json::to_vec_pretty(catalog)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    let tmp = path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(format!(".store-cache-{}.tmp", Uuid::new_v4()));
    {
        let mut f = fs::File::create(&tmp)?;
        f.write_all(&payload)?;
        f.sync_all()?;
    }
    fs::rename(&tmp, path).inspect_err(|_| {
        let _ = fs::remove_file(&tmp);
    })
}

#[cfg(test)]
#[path = "store_index_tests.rs"]
mod tests;
