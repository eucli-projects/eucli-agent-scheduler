//! 启动配置：程序本体旁边可选的 `launch.local.json`。
//!
//! 有这个文件就按里面的实例名、数据目录与端口启动；没有就按默认方式启动。
//! 读取只看程序本体所在目录，与当前工作目录无关。

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::config::validate_instance_suffix;

pub const LAUNCH_CONFIG_FILE: &str = "launch.local.json";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct LaunchConfigFile {
    instance: Option<String>,
    data_dir: Option<String>,
    port: Option<u16>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LaunchConfig {
    pub instance: Option<String>,
    pub data_dir: Option<PathBuf>,
    pub port: Option<u16>,
}

impl LaunchConfig {
    /// 读取可执行文件旁边的启动配置；无法确定可执行文件目录或文件不存在时返回默认值。
    pub fn load_for_exe(exe_path: Option<&Path>) -> Result<Self, String> {
        let Some(dir) = exe_path
            .and_then(Path::parent)
            .filter(|dir| !dir.as_os_str().is_empty())
        else {
            return Ok(Self::default());
        };
        Self::load_from_dir(dir)
    }

    /// 从指定目录读取 `launch.local.json`。
    pub fn load_from_dir(dir: &Path) -> Result<Self, String> {
        let path = dir.join(LAUNCH_CONFIG_FILE);
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Self::default()),
            Err(error) => {
                return Err(format!(
                    "failed to read launch config {}: {error}",
                    path.display()
                ));
            }
        };
        Self::parse(&text)
            .map_err(|error| format!("invalid launch config {}: {error}", path.display()))
    }

    pub fn parse(text: &str) -> Result<Self, String> {
        let file: LaunchConfigFile =
            serde_json::from_str(text).map_err(|error| error.to_string())?;
        if file.port == Some(0) {
            return Err("port must be between 1 and 65535".to_string());
        }
        let instance = match file.instance {
            None => None,
            Some(raw) => Some(validate_instance_suffix(&raw)?),
        };
        let data_dir = match file.data_dir {
            None => None,
            Some(raw) => {
                let trimmed = raw.trim();
                let path = PathBuf::from(trimmed);
                if trimmed.is_empty() || !path.is_absolute() {
                    return Err(format!("dataDir {raw:?} must be an absolute path"));
                }
                Some(path)
            }
        };
        Ok(Self {
            instance,
            data_dir,
            port: file.port,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn missing_file_returns_default() {
        let dir = tempdir().unwrap();
        let cfg = LaunchConfig::load_from_dir(dir.path()).unwrap();
        assert_eq!(cfg, LaunchConfig::default());
    }

    #[test]
    fn parses_valid_launch_config() {
        let dir = if cfg!(windows) {
            r"C:\dev-data\012-fix"
        } else {
            "/dev-data/012-fix"
        };
        let text = serde_json::json!({
            "instance": "012-fix",
            "dataDir": dir,
            "port": 20001
        })
        .to_string();
        let cfg = LaunchConfig::parse(&text).unwrap();
        assert_eq!(cfg.instance.as_deref(), Some("012-fix"));
        assert_eq!(cfg.data_dir.as_deref(), Some(Path::new(dir)));
        assert_eq!(cfg.port, Some(20001));
    }

    #[test]
    fn rejects_invalid_values() {
        assert!(LaunchConfig::parse(r#"{ "instance": "" }"#).is_err());
        assert!(LaunchConfig::parse(r#"{ "instance": "../prod" }"#).is_err());
        assert!(LaunchConfig::parse(r#"{ "dataDir": "relative/path" }"#).is_err());
        assert!(LaunchConfig::parse(r#"{ "dataDir": "   " }"#).is_err());
        assert!(LaunchConfig::parse(r#"{ "port": 0 }"#).is_err());
        assert!(LaunchConfig::parse(r#"{ "unknown": 1 }"#).is_err());
        assert!(LaunchConfig::parse("not json").is_err());
    }
}
