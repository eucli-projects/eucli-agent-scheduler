use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

use semver::{Version, VersionReq};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

pub const PLUGIN_PROTOCOL_VERSION: u32 = 1;
pub const MAX_STOP_TIMEOUT_MS: u64 = 60_000;
pub const MAX_PLUGIN_ID_LEN: usize = 64;
pub const SUPPORTED_OSES: &[&str] = &["windows", "linux", "macos"];
pub const SUPPORTED_ARCHES: &[&str] = &["x86_64", "aarch64"];

#[derive(Debug, Error)]
pub enum ManifestError {
    #[error("unsupported plugin protocol version {actual} (expected {expected})")]
    InvalidProtocolVersion { expected: u32, actual: u32 },
    #[error("invalid plugin id '{id}': {reason}")]
    InvalidPluginId { id: String, reason: String },
    #[error("invalid manifest field '{field}': {reason}")]
    InvalidManifestField { field: &'static str, reason: String },
    #[error("invalid plugin version '{0}': {1}")]
    InvalidVersion(String, #[source] semver::Error),
    #[error("invalid schedulerCompatibility '{0}': {1}")]
    InvalidCompatibilityReq(String, #[source] semver::Error),
    #[error("invalid host version '{0}': {1}")]
    InvalidHostVersion(String, #[source] semver::Error),
    #[error("plugin '{plugin_id}' requires '{requirement}', incompatible with '{host_version}'")]
    IncompatibleHostVersion {
        plugin_id: String,
        host_version: String,
        requirement: String,
    },
    #[error("invalid hosting spec: {0}")]
    InvalidHosting(String),
    #[error("invalid relative path '{path}': {reason}")]
    InvalidRelativePath { path: String, reason: String },
    #[error("duplicate binary entry for target {os}/{arch}")]
    DuplicateBinaryTarget { os: String, arch: String },
    #[error("unsupported binary target {os}/{arch}")]
    UnsupportedBinaryTarget { os: String, arch: String },
    #[error("plugin '{plugin_id}' has no binary for target {os}/{arch}")]
    MissingBinaryTarget {
        plugin_id: String,
        os: String,
        arch: String,
    },
    #[error("plugin binary not found at {}", .0.display())]
    BinaryNotFound(PathBuf),
    #[error("resolved path {} escapes plugin root {}", path.display(), root.display())]
    PathEscapesRoot { path: PathBuf, root: PathBuf },
    #[error("I/O error for {path}: {source}", path = .0.display(), source = .1)]
    Io(PathBuf, #[source] std::io::Error),
    #[error("invalid JSON in {path}: {source}", path = .0.display(), source = .1)]
    InvalidJson(PathBuf, #[source] serde_json::Error),
    #[error("config file {} must contain a JSON object", .0.display())]
    ConfigNotObject(PathBuf),
    #[error("invalid configSchema: {0}")]
    InvalidConfigSchema(String),
    #[error("invalid config value for '{field}': {reason}")]
    ConfigValidation { field: String, reason: String },
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PluginCapabilities {
    pub resume: bool,
    pub multimodal_image: bool,
    pub steering: bool,
    pub elicitation: bool,
    pub config_options: bool,
    pub commands: bool,
    pub plan: bool,
    pub usage: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum StartPolicy {
    Boot,
    Lazy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RestartPolicy {
    OnFailure,
    Never,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostingSpec {
    pub resident: bool,
    pub start: StartPolicy,
    pub restart: RestartPolicy,
    pub stop_timeout_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BinarySpec {
    pub os: String,
    pub arch: String,
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpstreamCompatibilitySpec {
    pub target: String,
    pub protocol: String,
    pub verified_version: String,
    pub tested_range: String,
    pub policy: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginManifest {
    pub protocol_version: u32,
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub version: String,
    pub scheduler_compatibility: String,
    pub hosting: HostingSpec,
    pub binaries: Vec<BinarySpec>,
    #[serde(default)]
    pub capabilities: PluginCapabilities,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upstream_compatibility: Option<UpstreamCompatibilitySpec>,
    #[serde(default)]
    pub config_schema: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginStateRecord {
    pub enabled: bool,
    #[serde(default)]
    pub user_config: BTreeMap<String, Value>,
    pub updated_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginCurrentRecord {
    pub plugin_id: String,
    pub version: String,
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    pub installed_at: String,
    pub updated_at: String,
}

pub fn validate_plugin_id(id: &str) -> Result<(), ManifestError> {
    let err = |reason: &str| ManifestError::InvalidPluginId {
        id: id.to_string(),
        reason: reason.to_string(),
    };
    let bytes = id.as_bytes();
    if id.is_empty() || id.len() > MAX_PLUGIN_ID_LEN {
        return Err(err("length must be 1..=64"));
    }
    if id.contains("..") {
        return Err(err("must not contain '..'"));
    }
    if !(bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit()) {
        return Err(err("must start with [a-z0-9]"));
    }
    if !bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(err("only [a-z0-9._-] characters are allowed"));
    }
    Ok(())
}

pub fn validate_relative_path(rel: &str) -> Result<PathBuf, ManifestError> {
    let err = |reason: &str| ManifestError::InvalidRelativePath {
        path: rel.to_string(),
        reason: reason.to_string(),
    };
    let bytes = rel.as_bytes();
    if rel.trim().is_empty() || rel.contains('\0') {
        return Err(err("path must be non-empty without NUL bytes"));
    }
    if rel.starts_with(['/', '\\']) || rel.ends_with(['/', '\\']) {
        return Err(err("leading or trailing separator is not allowed"));
    }
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Err(err("drive prefixes are not allowed"));
    }
    if Path::new(rel).components().any(|c| {
        matches!(
            c,
            Component::Prefix(_) | Component::RootDir | Component::ParentDir
        )
    }) {
        return Err(err("path must stay strictly relative inside plugin root"));
    }

    let mut normalized = PathBuf::new();
    for seg in rel.split(['/', '\\']) {
        match seg {
            "" => return Err(err("empty path segment is not allowed")),
            ".." => return Err(err("parent directory traversal ('..') is not allowed")),
            "." => {}
            other => normalized.push(other),
        }
    }
    if normalized.as_os_str().is_empty() {
        return Err(err("path must contain at least one normal segment"));
    }
    Ok(normalized)
}

pub fn validate_manifest(
    manifest: &PluginManifest,
    host_version: &str,
) -> Result<(), ManifestError> {
    if manifest.protocol_version != PLUGIN_PROTOCOL_VERSION {
        return Err(ManifestError::InvalidProtocolVersion {
            expected: PLUGIN_PROTOCOL_VERSION,
            actual: manifest.protocol_version,
        });
    }
    validate_plugin_id(&manifest.id)?;
    if manifest.name.trim().is_empty() {
        return Err(ManifestError::InvalidManifestField {
            field: "name",
            reason: "must not be empty".into(),
        });
    }
    Version::parse(&manifest.version)
        .map_err(|e| ManifestError::InvalidVersion(manifest.version.clone(), e))?;
    let req = VersionReq::parse(&manifest.scheduler_compatibility).map_err(|e| {
        ManifestError::InvalidCompatibilityReq(manifest.scheduler_compatibility.clone(), e)
    })?;
    let host = Version::parse(host_version)
        .map_err(|e| ManifestError::InvalidHostVersion(host_version.into(), e))?;
    if !req.matches(&host) {
        return Err(ManifestError::IncompatibleHostVersion {
            plugin_id: manifest.id.clone(),
            host_version: host_version.into(),
            requirement: manifest.scheduler_compatibility.clone(),
        });
    }
    if !manifest.hosting.resident && manifest.hosting.start != StartPolicy::Lazy {
        return Err(ManifestError::InvalidHosting(
            "non-resident plugins must use start policy 'lazy'".into(),
        ));
    }
    if manifest.hosting.stop_timeout_ms == 0
        || manifest.hosting.stop_timeout_ms > MAX_STOP_TIMEOUT_MS
    {
        return Err(ManifestError::InvalidHosting(format!(
            "stopTimeoutMs must be in 1..={MAX_STOP_TIMEOUT_MS}"
        )));
    }
    validate_manifest_binaries(&manifest.binaries)?;
    if let Some(upstream) = &manifest.upstream_compatibility {
        validate_upstream_compatibility(upstream)?;
    }
    if let Some(schema) = &manifest.config_schema {
        validate_schema_and_values(schema, None)?;
    }
    Ok(())
}

fn validate_upstream_compatibility(spec: &UpstreamCompatibilitySpec) -> Result<(), ManifestError> {
    for (field, value) in [
        ("upstreamCompatibility.target", spec.target.as_str()),
        ("upstreamCompatibility.protocol", spec.protocol.as_str()),
        (
            "upstreamCompatibility.verifiedVersion",
            spec.verified_version.as_str(),
        ),
        (
            "upstreamCompatibility.testedRange",
            spec.tested_range.as_str(),
        ),
        ("upstreamCompatibility.policy", spec.policy.as_str()),
    ] {
        if value.trim().is_empty() {
            return Err(ManifestError::InvalidManifestField {
                field,
                reason: "must not be empty".into(),
            });
        }
    }
    Ok(())
}

pub fn load_manifest_from_path(
    path: &Path,
    host_version: &str,
) -> Result<PluginManifest, ManifestError> {
    let raw = fs::read_to_string(path).map_err(|e| ManifestError::Io(path.to_path_buf(), e))?;
    let manifest: PluginManifest = serde_json::from_str(&raw)
        .map_err(|e| ManifestError::InvalidJson(path.to_path_buf(), e))?;
    validate_manifest(&manifest, host_version)?;
    Ok(manifest)
}

pub fn resolve_current_binary(
    manifest: &PluginManifest,
    plugin_root: &Path,
) -> Result<PathBuf, ManifestError> {
    let (os, arch) = (std::env::consts::OS, std::env::consts::ARCH);
    if !SUPPORTED_OSES.contains(&os) || !SUPPORTED_ARCHES.contains(&arch) {
        return Err(ManifestError::UnsupportedBinaryTarget {
            os: os.into(),
            arch: arch.into(),
        });
    }
    let spec = manifest
        .binaries
        .iter()
        .find(|b| b.os == os && b.arch == arch)
        .ok_or_else(|| ManifestError::MissingBinaryTarget {
            plugin_id: manifest.id.clone(),
            os: os.into(),
            arch: arch.into(),
        })?;
    let rel = validate_relative_path(&spec.path)?;
    let canon_root = fs::canonicalize(plugin_root)
        .map_err(|e| ManifestError::Io(plugin_root.to_path_buf(), e))?;
    let candidate = plugin_root.join(&rel);
    let canon_bin = fs::canonicalize(&candidate).map_err(|e| {
        if e.kind() == ErrorKind::NotFound {
            ManifestError::BinaryNotFound(candidate.clone())
        } else {
            ManifestError::Io(candidate.clone(), e)
        }
    })?;
    if !canon_bin.starts_with(&canon_root) {
        return Err(ManifestError::PathEscapesRoot {
            path: canon_bin,
            root: canon_root,
        });
    }
    if !canon_bin.is_file() {
        return Err(ManifestError::BinaryNotFound(candidate));
    }
    Ok(candidate)
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct LoadedPluginConfig {
    pub default_config: BTreeMap<String, Value>,
    pub merged_config: BTreeMap<String, Value>,
}

pub fn load_default_and_merge_config(
    default_config_path: &Path,
    user_overrides: &BTreeMap<String, Value>,
    config_schema: Option<&Value>,
) -> Result<LoadedPluginConfig, ManifestError> {
    let raw = fs::read_to_string(default_config_path)
        .map_err(|e| ManifestError::Io(default_config_path.to_path_buf(), e))?;
    let parsed: Value = serde_json::from_str(&raw)
        .map_err(|e| ManifestError::InvalidJson(default_config_path.to_path_buf(), e))?;
    let Value::Object(default_obj) = parsed else {
        return Err(ManifestError::ConfigNotObject(
            default_config_path.to_path_buf(),
        ));
    };
    let default_config: BTreeMap<String, Value> = default_obj.into_iter().collect();
    let mut merged_config = default_config.clone();
    merged_config.extend(user_overrides.iter().map(|(k, v)| (k.clone(), v.clone())));
    if let Some(schema) = config_schema {
        validate_config_against_schema(&merged_config, schema)?;
    }
    Ok(LoadedPluginConfig {
        default_config,
        merged_config,
    })
}

pub fn load_and_merge_config(
    default_config_path: &Path,
    user_overrides: &BTreeMap<String, Value>,
    config_schema: Option<&Value>,
) -> Result<BTreeMap<String, Value>, ManifestError> {
    load_default_and_merge_config(default_config_path, user_overrides, config_schema)
        .map(|loaded| loaded.merged_config)
}

pub fn validate_config_against_schema(
    config: &BTreeMap<String, Value>,
    schema: &Value,
) -> Result<(), ManifestError> {
    validate_schema_and_values(schema, Some(config))
}

fn validate_manifest_binaries(binaries: &[BinarySpec]) -> Result<(), ManifestError> {
    if binaries.is_empty() {
        return Err(ManifestError::InvalidManifestField {
            field: "binaries",
            reason: "must declare at least one platform binary".into(),
        });
    }
    let mut seen = HashSet::with_capacity(binaries.len());
    for b in binaries {
        if !SUPPORTED_OSES.contains(&b.os.as_str()) || !SUPPORTED_ARCHES.contains(&b.arch.as_str())
        {
            return Err(ManifestError::UnsupportedBinaryTarget {
                os: b.os.clone(),
                arch: b.arch.clone(),
            });
        }
        validate_relative_path(&b.path)?;
        if !seen.insert((b.os.as_str(), b.arch.as_str())) {
            return Err(ManifestError::DuplicateBinaryTarget {
                os: b.os.clone(),
                arch: b.arch.clone(),
            });
        }
    }
    Ok(())
}

fn validate_schema_and_values(
    schema: &Value,
    config: Option<&BTreeMap<String, Value>>,
) -> Result<(), ManifestError> {
    let s_err = |msg: &str| ManifestError::InvalidConfigSchema(msg.into());
    let obj = schema
        .as_object()
        .ok_or_else(|| s_err("configSchema must be a JSON object"))?;
    if obj
        .get("type")
        .is_some_and(|t| t.as_str() != Some("object"))
    {
        return Err(s_err("top-level configSchema type must be 'object'"));
    }
    if let Some(req) = obj.get("required") {
        let arr = req
            .as_array()
            .filter(|a| a.iter().all(Value::is_string))
            .ok_or_else(|| s_err("'required' must be an array of strings"))?;
        if let Some(cfg) = config
            && let Some(missing) = arr
                .iter()
                .filter_map(Value::as_str)
                .find(|f| !cfg.contains_key(*f))
        {
            return Err(ManifestError::ConfigValidation {
                field: missing.into(),
                reason: "missing required field".into(),
            });
        }
    }
    let props = obj
        .get("properties")
        .map(|v| {
            v.as_object()
                .ok_or_else(|| s_err("'properties' must be a JSON object"))
        })
        .transpose()?;
    if let Some(cfg) = config
        && obj.get("additionalProperties") == Some(&Value::Bool(false))
        && let Some(extra) = cfg
            .keys()
            .find(|k| !props.is_some_and(|p| p.contains_key(*k)))
    {
        return Err(ManifestError::ConfigValidation {
            field: extra.clone(),
            reason: "additional property is not allowed".into(),
        });
    }
    for (field, prop_val) in props.into_iter().flat_map(|p| p.iter()) {
        let prop = prop_val
            .as_object()
            .ok_or_else(|| s_err("property schema must be an object"))?;
        let type_spec = prop.get("type");
        if let Some(ts) = type_spec
            && !is_valid_type_spec(ts)
        {
            return Err(ManifestError::InvalidConfigSchema(format!(
                "invalid schema type {ts} for '{field}'"
            )));
        }
        let enum_list = prop
            .get("enum")
            .map(|v| v.as_array().ok_or_else(|| s_err("'enum' must be an array")))
            .transpose()?;
        let Some(val) = config.and_then(|c| c.get(field)) else {
            continue;
        };
        let cfg_err = |f: &str, r: String| ManifestError::ConfigValidation {
            field: f.into(),
            reason: r,
        };
        if let Some(ts) = type_spec
            && !matches_type_spec(val, ts)
        {
            return Err(cfg_err(field, format!("expected type {ts}, got {val}")));
        }
        if let Some(allowed) = enum_list
            && !allowed.contains(val)
        {
            return Err(cfg_err(field, format!("value {val} not in allowed enum")));
        }
    }
    Ok(())
}

fn is_valid_type_spec(type_spec: &Value) -> bool {
    let ok = |n: &str| {
        matches!(
            n,
            "string" | "number" | "integer" | "boolean" | "array" | "object" | "null"
        )
    };
    match type_spec {
        Value::String(name) => ok(name),
        Value::Array(items) => {
            !items.is_empty() && items.iter().all(|v| v.as_str().is_some_and(ok))
        }
        _ => false,
    }
}

fn matches_type_spec(value: &Value, type_spec: &Value) -> bool {
    let one = |name: &str| match name {
        "string" => value.is_string(),
        "number" => value.is_number(),
        "integer" => value.is_i64() || value.is_u64(),
        "boolean" => value.is_boolean(),
        "array" => value.is_array(),
        "object" => value.is_object(),
        "null" => value.is_null(),
        _ => false,
    };
    match type_spec {
        Value::String(name) => one(name),
        Value::Array(items) => items.iter().filter_map(Value::as_str).any(one),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::ManifestError as E;
    use super::*;
    use serde_json::json;
    use tempfile::tempdir;

    fn sample() -> PluginManifest {
        let mut m: PluginManifest = serde_json::from_value(json!({
            "protocolVersion": 1, "id": "generic-acp", "name": "Generic ACP Bridge",
            "description": "Bridge standard ACP v1 agents", "version": "0.1.0",
            "schedulerCompatibility": ">=0.2.0, <1.0.0",
            "hosting": { "resident": true, "start": "lazy", "restart": "on-failure", "stopTimeoutMs": 5000 },
            "binaries": [
                { "os": "windows", "arch": "x86_64", "path": "bin/plugin.exe" },
                { "os": "linux", "arch": "x86_64", "path": "bin/plugin" },
                { "os": "macos", "arch": "aarch64", "path": "bin/plugin-macos" }
            ],
            "capabilities": { "resume": true, "multimodalImage": true },
            "configSchema": { "type": "object", "properties": {} }
        }))
        .unwrap();
        let (os, arch) = (std::env::consts::OS, std::env::consts::ARCH);
        if !m.binaries.iter().any(|b| b.os == os && b.arch == arch) {
            let path = "bin/host".into();
            m.binaries.push(BinarySpec {
                os: os.into(),
                arch: arch.into(),
                path,
            });
        }
        m
    }

    #[test]
    fn valid_manifest_and_records_round_trip_camel_case() {
        let m = sample();
        validate_manifest(&m, "0.2.0").unwrap();
        let raw = serde_json::to_string(&m).unwrap();
        assert!(
            raw.contains(r#""protocolVersion":1"#) && raw.contains(r#""restart":"on-failure""#)
        );
        assert!(raw.contains(r#""multimodalImage":true"#));
        assert_eq!(serde_json::from_str::<PluginManifest>(&raw).unwrap(), m);

        let st = PluginStateRecord {
            enabled: true,
            user_config: BTreeMap::from([("model".into(), json!("gpt-5"))]),
            updated_at: "2026-12-27T08:00:00Z".into(),
        };
        let sj = serde_json::to_string(&st).unwrap();
        assert!(sj.contains(r#""userConfig":{"model":"gpt-5"}"#));
        assert_eq!(serde_json::from_str::<PluginStateRecord>(&sj).unwrap(), st);

        let cur: PluginCurrentRecord = serde_json::from_value(json!({
            "pluginId": "generic-acp", "version": "0.1.0", "source": "store",
            "sha256": "abc", "installedAt": "2026-12-27T08:00:00Z", "updatedAt": "2026-12-27T08:01:00Z"
        }))
        .unwrap();
        let cj = serde_json::to_string(&cur).unwrap();
        assert!(cj.contains(r#""pluginId":"generic-acp""#));
        assert_eq!(
            serde_json::from_str::<PluginCurrentRecord>(&cj).unwrap(),
            cur
        );

        let mut with_upstream = sample();
        with_upstream.upstream_compatibility = Some(UpstreamCompatibilitySpec {
            target: "antigravity-cli".into(),
            protocol: "agy-acp-v1".into(),
            verified_version: "1.6.4".into(),
            tested_range: ">=1.6.0, <1.7.0".into(),
            policy: "warn-on-untested".into(),
        });
        validate_manifest(&with_upstream, "0.2.1").unwrap();
        let uj = serde_json::to_string(&with_upstream).unwrap();
        assert!(uj.contains(r#""upstreamCompatibility""#));
        assert_eq!(
            serde_json::from_str::<PluginManifest>(&uj).unwrap(),
            with_upstream
        );

        with_upstream
            .upstream_compatibility
            .as_mut()
            .unwrap()
            .policy = "   ".into();
        assert!(matches!(
            validate_manifest(&with_upstream, "0.2.1"),
            Err(E::InvalidManifestField {
                field: "upstreamCompatibility.policy",
                ..
            })
        ));
    }

    #[test]
    fn validates_id_semver_protocol_and_hosting() {
        let max_id = "a".repeat(64);
        for ok in "a|0|generic-acp|eucli.box_v1-beta"
            .split('|')
            .chain([max_id.as_str()])
        {
            validate_plugin_id(ok).unwrap();
        }
        let over = "a".repeat(65);
        for bad in "|-d|.d|_u|Up|a b|a/b|a..b|.."
            .split('|')
            .chain([over.as_str()])
        {
            assert!(matches!(
                validate_plugin_id(bad),
                Err(E::InvalidPluginId { .. })
            ));
        }

        let err_of = |m: PluginManifest, h: &str| validate_manifest(&m, h).unwrap_err();
        let mut p = sample();
        p.protocol_version = 2;
        assert!(matches!(
            err_of(p, "0.2.0"),
            E::InvalidProtocolVersion {
                expected: 1,
                actual: 2
            }
        ));

        let mut v = sample();
        v.version = "bad".into();
        assert!(matches!(err_of(v, "0.2.0"), E::InvalidVersion(..)));

        let mut r = sample();
        r.scheduler_compatibility = "bad req".into();
        assert!(matches!(err_of(r, "0.2.0"), E::InvalidCompatibilityReq(..)));
        assert!(matches!(
            err_of(sample(), "1.0.0"),
            E::IncompatibleHostVersion { .. }
        ));
        assert!(matches!(
            err_of(sample(), "0.1.9"),
            E::IncompatibleHostVersion { .. }
        ));
        assert!(matches!(err_of(sample(), "bad"), E::InvalidHostVersion(..)));

        let mut eph = sample();
        eph.hosting.resident = false;
        eph.hosting.start = StartPolicy::Boot;
        assert!(matches!(err_of(eph.clone(), "0.2.0"), E::InvalidHosting(_)));
        eph.hosting.start = StartPolicy::Lazy;
        validate_manifest(&eph, "0.2.0").unwrap();

        for timeout in [0, MAX_STOP_TIMEOUT_MS + 1] {
            let mut t = sample();
            t.hosting.stop_timeout_ms = timeout;
            assert!(matches!(err_of(t, "0.2.0"), E::InvalidHosting(_)));
        }
    }

    #[test]
    fn rejects_path_traversal_and_resolves_binary() {
        let bads = " |.|../evil|bin/../../evil|..\\evil|bin\\..\\evil|/etc/passwd|\\etc\\passwd|\\\\srv\\share\\a|C:\\evil|C:/evil|C:evil|bin/|bin//a";
        for bad in [""].into_iter().chain(bads.split('|')).chain(["a/\0b"]) {
            assert!(matches!(
                validate_relative_path(bad),
                Err(E::InvalidRelativePath { .. })
            ));
        }
        let ok = validate_relative_path("./bin/plugin.exe").unwrap();
        assert_eq!(ok, PathBuf::from("bin").join("plugin.exe"));

        let mut dup = sample();
        dup.binaries.push(BinarySpec {
            os: "linux".into(),
            arch: "x86_64".into(),
            path: "bin/b".into(),
        });
        assert!(matches!(
            validate_manifest(&dup, "0.2.0"),
            Err(E::DuplicateBinaryTarget { .. })
        ));

        let dir = tempdir().unwrap();
        let m = sample();
        let (os, arch) = (std::env::consts::OS, std::env::consts::ARCH);
        let spec = m
            .binaries
            .iter()
            .find(|b| b.os == os && b.arch == arch)
            .unwrap();
        assert!(matches!(
            resolve_current_binary(&m, dir.path()),
            Err(E::BinaryNotFound(_))
        ));

        let bin = dir.path().join(validate_relative_path(&spec.path).unwrap());
        fs::create_dir_all(bin.parent().unwrap()).unwrap();
        fs::write(&bin, b"bin").unwrap();
        assert_eq!(resolve_current_binary(&m, dir.path()).unwrap(), bin);

        let mut missing = sample();
        missing.binaries.retain(|b| !(b.os == os && b.arch == arch));
        let err = resolve_current_binary(&missing, dir.path());
        assert!(matches!(err, Err(E::MissingBinaryTarget { .. })));
    }

    #[test]
    fn loads_merges_and_validates_config_schema() {
        let dir = tempdir().unwrap();
        let cfg = dir.path().join("config.json");
        fs::write(&cfg, r#"{"endpoint":"http://127.0.0.1:8080","mode":"fast","retries":3,"ratio":0.5,"verbose":false,"tags":["a"],"extra":{"k":"v"}}"#).unwrap();
        let schema = json!({
            "type": "object", "required": ["endpoint", "mode"], "additionalProperties": false,
            "properties": {
                "endpoint": { "type": "string" }, "mode": { "type": "string", "enum": ["fast", "accurate"] },
                "retries": { "type": "integer" }, "ratio": { "type": "number" },
                "verbose": { "type": "boolean" }, "tags": { "type": "array" }, "extra": { "type": "object" }
            }
        });
        let ov = BTreeMap::from([
            ("mode".into(), json!("accurate")),
            ("retries".into(), json!(5)),
        ]);
        let loaded = load_default_and_merge_config(&cfg, &ov, Some(&schema)).unwrap();
        assert_eq!(
            (
                &loaded.default_config["mode"],
                &loaded.default_config["retries"]
            ),
            (&json!("fast"), &json!(3))
        );
        assert_eq!(
            (
                &loaded.merged_config["mode"],
                &loaded.merged_config["retries"]
            ),
            (&json!("accurate"), &json!(5))
        );
        assert_eq!(
            load_and_merge_config(&cfg, &ov, Some(&schema)).unwrap(),
            loaded.merged_config
        );

        for (k, v) in [
            ("mode", json!("bad")),
            ("retries", json!(2.5)),
            ("verbose", json!("yes")),
            ("unknown", json!(1)),
        ] {
            let err = load_and_merge_config(&cfg, &BTreeMap::from([(k.into(), v)]), Some(&schema));
            assert!(matches!(err, Err(E::ConfigValidation { field, .. }) if field == k));
        }
        let miss = dir.path().join("missing.json");
        fs::write(&miss, r#"{"mode":"fast"}"#).unwrap();
        let err = load_and_merge_config(&miss, &BTreeMap::new(), Some(&schema));
        assert!(matches!(err, Err(E::ConfigValidation { field, .. }) if field == "endpoint"));

        let arr = dir.path().join("array.json");
        fs::write(&arr, r#"[1,2]"#).unwrap();
        let err = load_and_merge_config(&arr, &BTreeMap::new(), Some(&schema));
        assert!(matches!(err, Err(E::ConfigNotObject(_))));
    }
}
