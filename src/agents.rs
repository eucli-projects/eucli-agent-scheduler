use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;

pub const BUILTIN_AGENTS_TOML: &str = include_str!("../agents.toml");

#[derive(Debug, Error)]
pub enum AgentError {
    #[error("failed to read agents file {path}: {source}")]
    ReadFile {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("invalid agents TOML in {origin}: {message}")]
    InvalidToml { origin: String, message: String },
    #[error("invalid agent definition '{id}': {message}")]
    InvalidSpec { id: String, message: String },
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OptionIds {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
}

fn default_kind() -> String {
    "acp".to_string()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentSpec {
    #[serde(default, skip_deserializing)]
    pub id: String,
    #[serde(default = "default_kind")]
    pub kind: String,
    pub command: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requires: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub paths: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub docs: Option<String>,
    #[serde(default)]
    pub options: OptionIds,
    #[serde(default)]
    pub effort: BTreeMap<String, String>,
    #[serde(default)]
    pub modes: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reject: Vec<String>,
}

impl AgentSpec {
    pub fn program(&self) -> Option<&str> {
        self.command.first().map(String::as_str)
    }

    pub fn args(&self) -> &[String] {
        if self.command.len() > 1 {
            &self.command[1..]
        } else {
            &[]
        }
    }

    pub fn effort_value(&self, effort: &str) -> Option<&str> {
        self.effort.get(effort).map(String::as_str)
    }

    pub fn mode_value(&self, mode: &str) -> Option<&str> {
        self.modes.get(mode).map(String::as_str)
    }

    pub fn probe(&self) -> ExecutableProbe {
        match self.program() {
            Some(cmd) => probe_executable(cmd, &self.paths),
            None => ExecutableProbe {
                command: String::new(),
                available: false,
                resolved_path: None,
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutableProbe {
    pub command: String,
    pub available: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_path: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentProbe {
    pub id: String,
    pub kind: String,
    pub command: Vec<String>,
    pub available: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requires: Option<String>,
    pub requires_available: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct AgentsTomlFile {
    #[serde(default)]
    agents: BTreeMap<String, toml::Table>,
}

#[derive(Debug, Clone)]
pub struct AgentRegistry {
    agents: BTreeMap<String, AgentSpec>,
}

impl AgentRegistry {
    pub fn builtin() -> Result<Self, AgentError> {
        Self::from_toml_str(BUILTIN_AGENTS_TOML, &[])
    }

    pub fn load(data_dir: Option<&Path>, agents_file: Option<&Path>) -> Result<Self, AgentError> {
        let mut loaded_files: Vec<(String, String)> = Vec::new();

        if let Some(dir) = data_dir {
            let local_file = dir.join("agents.toml");
            if local_file.exists() {
                let text =
                    fs::read_to_string(&local_file).map_err(|source| AgentError::ReadFile {
                        path: local_file.clone(),
                        source,
                    })?;
                loaded_files.push((local_file.display().to_string(), text));
            }
        }

        if let Some(explicit_file) = agents_file
            && explicit_file.exists()
        {
            let text =
                fs::read_to_string(explicit_file).map_err(|source| AgentError::ReadFile {
                    path: explicit_file.to_path_buf(),
                    source,
                })?;
            loaded_files.push((explicit_file.display().to_string(), text));
        }

        let refs: Vec<(&str, &str)> = loaded_files
            .iter()
            .map(|(origin, text)| (origin.as_str(), text.as_str()))
            .collect();
        Self::from_toml_str(BUILTIN_AGENTS_TOML, &refs)
    }

    pub fn from_toml_str(builtin: &str, overrides: &[(&str, &str)]) -> Result<Self, AgentError> {
        let parse_file = |origin: &str, text: &str| -> Result<AgentsTomlFile, AgentError> {
            toml::from_str::<AgentsTomlFile>(text).map_err(|err| AgentError::InvalidToml {
                origin: origin.to_string(),
                message: err.to_string(),
            })
        };

        let mut merged = parse_file("built-in agents.toml", builtin)?.agents;

        for (origin, text) in overrides {
            let parsed = parse_file(origin, text)?;
            for (id, table) in parsed.agents {
                let entry = merged.entry(id).or_default();
                entry.extend(table);
            }
        }

        let mut agents = BTreeMap::new();
        for (id, table) in merged {
            let mut spec: AgentSpec =
                toml::Value::Table(table)
                    .try_into()
                    .map_err(|err| AgentError::InvalidSpec {
                        id: id.clone(),
                        message: err.to_string(),
                    })?;
            if spec.command.is_empty() || spec.command[0].trim().is_empty() {
                return Err(AgentError::InvalidSpec {
                    id,
                    message: "command must contain at least one non-empty entry".to_string(),
                });
            }
            spec.id = id.clone();
            agents.insert(id, spec);
        }

        Ok(Self { agents })
    }

    pub fn get(&self, id: &str) -> Option<&AgentSpec> {
        self.agents.get(id)
    }

    pub fn ids(&self) -> Vec<&str> {
        self.agents.keys().map(String::as_str).collect()
    }

    pub fn list(&self) -> Vec<&AgentSpec> {
        self.agents.values().collect()
    }

    pub fn insert(&mut self, spec: AgentSpec) -> Result<(), AgentError> {
        if spec.id.trim().is_empty() {
            return Err(AgentError::InvalidSpec {
                id: spec.id,
                message: "agent id must not be empty".to_string(),
            });
        }
        if spec.command.is_empty() || spec.command[0].trim().is_empty() {
            return Err(AgentError::InvalidSpec {
                id: spec.id,
                message: "command must contain at least one non-empty entry".to_string(),
            });
        }
        self.agents.insert(spec.id.clone(), spec);
        Ok(())
    }

    pub fn probe(&self, id: &str) -> Option<AgentProbe> {
        let spec = self.get(id)?;
        let cmd_probe = spec.probe();
        let requires_available = match spec.requires.as_deref() {
            Some(req) if Some(req) == spec.program() => cmd_probe.available,
            Some(req) => probe_executable(req, &spec.paths).available,
            None => cmd_probe.available,
        };
        Some(AgentProbe {
            id: spec.id.clone(),
            kind: spec.kind.clone(),
            command: spec.command.clone(),
            available: cmd_probe.available,
            resolved_path: cmd_probe.resolved_path,
            requires: spec.requires.clone(),
            requires_available,
        })
    }

    pub fn probe_all(&self) -> Vec<AgentProbe> {
        self.agents.keys().filter_map(|id| self.probe(id)).collect()
    }
}

pub fn probe_executable(command: &str, extra_paths: &[String]) -> ExecutableProbe {
    let path_env = std::env::var_os("PATH");
    let pathext_env = std::env::var_os("PATHEXT");
    let home_dir = home_directory();
    probe_executable_with_env(
        command,
        extra_paths,
        path_env.as_deref(),
        pathext_env.as_deref(),
        home_dir.as_deref(),
    )
}

pub fn probe_executable_with_env(
    command: &str,
    extra_paths: &[String],
    path_env: Option<&OsStr>,
    pathext_env: Option<&OsStr>,
    home_dir: Option<&Path>,
) -> ExecutableProbe {
    let trimmed = command.trim();
    if trimmed.is_empty() {
        return ExecutableProbe {
            command: command.to_string(),
            available: false,
            resolved_path: None,
        };
    }

    let pathext = parse_pathext(pathext_env);
    let candidate = Path::new(trimmed);
    let has_separator = trimmed.contains('/') || trimmed.contains('\\') || candidate.is_absolute();

    if has_separator {
        let resolved = find_in_dir_with_exts(
            candidate.parent().unwrap_or_else(|| Path::new("")),
            candidate
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(trimmed),
            &pathext,
        )
        .or_else(|| is_executable_file(candidate).then(|| candidate.to_path_buf()));

        return ExecutableProbe {
            command: command.to_string(),
            available: resolved.is_some(),
            resolved_path: resolved,
        };
    }

    let mut search_dirs: Vec<PathBuf> = extra_paths
        .iter()
        .map(|p| expand_tilde(p, home_dir))
        .collect();

    if let Some(raw_path) = path_env {
        search_dirs.extend(std::env::split_paths(raw_path));
    }

    for dir in search_dirs {
        if dir.as_os_str().is_empty() {
            continue;
        }
        if let Some(resolved) = find_in_dir_with_exts(&dir, trimmed, &pathext) {
            return ExecutableProbe {
                command: command.to_string(),
                available: true,
                resolved_path: Some(resolved),
            };
        }
    }

    ExecutableProbe {
        command: command.to_string(),
        available: false,
        resolved_path: None,
    }
}

fn find_in_dir_with_exts(dir: &Path, name: &str, pathext: &[String]) -> Option<PathBuf> {
    let direct = if dir.as_os_str().is_empty() {
        PathBuf::from(name)
    } else {
        dir.join(name)
    };
    if is_executable_file(&direct) {
        return Some(direct);
    }

    if !pathext.is_empty() {
        let has_ext = Path::new(name).extension().is_some();
        if !has_ext {
            for ext in pathext {
                let candidate_name = format!("{name}{ext}");
                let candidate = if dir.as_os_str().is_empty() {
                    PathBuf::from(&candidate_name)
                } else {
                    dir.join(&candidate_name)
                };
                if is_executable_file(&candidate) {
                    return Some(candidate);
                }
            }
        }
    }

    None
}

fn parse_pathext(pathext_env: Option<&OsStr>) -> Vec<String> {
    if let Some(raw) = pathext_env {
        let parsed: Vec<String> = raw
            .to_string_lossy()
            .split(';')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| {
                if s.starts_with('.') {
                    s.to_string()
                } else {
                    format!(".{s}")
                }
            })
            .collect();
        if !parsed.is_empty() {
            return parsed;
        }
    }

    if cfg!(windows) {
        vec![
            ".COM".to_string(),
            ".EXE".to_string(),
            ".BAT".to_string(),
            ".CMD".to_string(),
        ]
    } else {
        Vec::new()
    }
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        (meta.permissions().mode() & 0o111) != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn home_directory() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
}

fn expand_tilde(raw: &str, home_dir: Option<&Path>) -> PathBuf {
    if let Some(home) = home_dir {
        if raw == "~" {
            return home.to_path_buf();
        }
        if let Some(rest) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\")) {
            return home.join(rest);
        }
    }
    PathBuf::from(raw)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;
    use tempfile::TempDir;

    #[test]
    fn builtin_registry_contains_all_expected_acp_agents() {
        let registry = AgentRegistry::builtin().unwrap();
        let expected = [
            "claude",
            "codex",
            "gemini",
            "copilot",
            "opencode",
            "cursor",
            "kilo",
            "droid",
            "antigravity",
            "kimi",
            "qwen",
            "goose",
            "kiro",
            "trae",
        ];
        for id in expected {
            let spec = registry
                .get(id)
                .unwrap_or_else(|| panic!("missing built-in agent {id}"));
            assert_eq!(spec.id, id);
            assert_eq!(spec.kind, "acp");
            assert!(!spec.command.is_empty());
        }

        let codex = registry.get("codex").unwrap();
        assert_eq!(codex.effort_value("high"), Some("high"));
        assert_eq!(codex.mode_value("workspace"), Some("workspace-write"));
        assert_eq!(codex.options.effort.as_deref(), Some("reasoning_effort"));
    }

    #[test]
    fn loads_and_merges_data_dir_and_explicit_agents_file() {
        let tmp = TempDir::new().unwrap();
        let data_agents = tmp.path().join("agents.toml");
        fs::write(
            &data_agents,
            r#"
[agents.codex]
command = ["/custom/codex-acp", "--fast"]

[agents.custom1]
kind = "acp"
command = ["custom-agent", "--acp"]
"#,
        )
        .unwrap();

        let explicit_agents = tmp.path().join("override.toml");
        fs::write(
            &explicit_agents,
            r#"
[agents.custom1]
command = ["custom-agent-v2", "--acp"]

[agents.custom2]
command = ["other-agent"]
"#,
        )
        .unwrap();

        let registry = AgentRegistry::load(Some(tmp.path()), Some(&explicit_agents)).unwrap();
        let codex = registry.get("codex").unwrap();
        assert_eq!(codex.command, vec!["/custom/codex-acp", "--fast"]);
        assert_eq!(codex.options.model.as_deref(), Some("model"));

        assert_eq!(
            registry.get("custom1").unwrap().command,
            vec!["custom-agent-v2", "--acp"]
        );
        assert_eq!(
            registry.get("custom2").unwrap().command,
            vec!["other-agent"]
        );
    }

    #[test]
    fn probes_executable_with_path_and_pathext() {
        let tmp = TempDir::new().unwrap();
        let bin_dir = tmp.path().join("bin");
        fs::create_dir_all(&bin_dir).unwrap();
        let cmd_file = bin_dir.join("my-acp.CMD");
        fs::write(&cmd_file, "@echo off\r\n").unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&cmd_file, fs::Permissions::from_mode(0o755)).unwrap();
        }

        let path_env = std::env::join_paths([&bin_dir]).unwrap();
        let pathext_env = OsString::from(".EXE;.CMD");

        let found = probe_executable_with_env(
            "my-acp",
            &[],
            Some(path_env.as_os_str()),
            Some(pathext_env.as_os_str()),
            None,
        );
        assert!(found.available);
        assert_eq!(found.resolved_path, Some(cmd_file.clone()));

        let missing = probe_executable_with_env(
            "does-not-exist",
            &[],
            Some(path_env.as_os_str()),
            Some(pathext_env.as_os_str()),
            None,
        );
        assert!(!missing.available);
        assert_eq!(missing.resolved_path, None);
    }
}
