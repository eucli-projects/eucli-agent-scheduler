//! `plugin` and `store` subcommands for `eucli-as`.
//!
//! Boundary validation (config JSON object parsing, non-empty ZIP archive
//! reading, non-blank optional flags) happens before any HTTP call so invalid
//! inputs fail fast without touching the network.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use clap::{Args, Subcommand};
use serde_json::Value;

use super::commands::GlobalArgs;
use super::{CliError, EXIT_OK, write_json};

/// `eucli-as plugin ...` subcommands.
#[derive(Debug, Subcommand)]
pub enum PluginCommand {
    /// List all installed plugins and their runtime status.
    List,
    /// Show details for one installed plugin, optionally probing dynamic options.
    Show(PluginShowArgs),
    /// Enable an installed plugin.
    Enable {
        #[arg(value_name = "PLUGIN_ID")]
        id: String,
    },
    /// Disable an installed plugin and stop any running process.
    Disable {
        #[arg(value_name = "PLUGIN_ID")]
        id: String,
    },
    /// Replace user configuration overrides for a plugin.
    Config(PluginConfigArgs),
    /// Import and activate a plugin from a local ZIP package.
    Import {
        #[arg(value_name = "ZIP_PATH")]
        zip_path: PathBuf,
    },
    /// Install a plugin from the configured plugin store catalog.
    Install(PluginVersionArgs),
    /// Update an installed plugin from the configured plugin store catalog.
    Update(PluginVersionArgs),
    /// Cancel an in-flight plugin install or update before the switch stage.
    Cancel {
        #[arg(value_name = "PLUGIN_ID")]
        id: String,
    },
    /// Show the current or last install/update lifecycle state for a plugin.
    InstallState {
        #[arg(value_name = "PLUGIN_ID")]
        id: String,
    },
    /// Uninstall a plugin, optionally purging its persistent plugin data.
    Remove(PluginRemoveArgs),
}

/// `eucli-as store ...` subcommands.
#[derive(Debug, Subcommand)]
pub enum StoreCommand {
    /// List plugins published in the configured store catalog.
    List,
}

/// Arguments for `plugin show`.
#[derive(Debug, Args)]
pub struct PluginShowArgs {
    #[arg(value_name = "PLUGIN_ID")]
    pub id: String,
    /// Ask the plugin process for its live session option descriptors.
    #[arg(long)]
    pub probe_options: bool,
    /// Optional working directory forwarded when probing options.
    #[arg(long, value_name = "DIR")]
    pub cwd: Option<String>,
}

/// Arguments for `plugin config`.
#[derive(Debug, Args)]
pub struct PluginConfigArgs {
    #[arg(value_name = "PLUGIN_ID")]
    pub id: String,
    /// Inline JSON object containing user config overrides.
    #[arg(long, value_name = "JSON_OBJECT", conflicts_with = "file")]
    pub json: Option<String>,
    /// Path to a JSON object file (`-` reads from stdin).
    #[arg(long, value_name = "PATH", conflicts_with = "json")]
    pub file: Option<PathBuf>,
}

/// Arguments shared by `plugin install` and `plugin update`.
#[derive(Debug, Args)]
pub struct PluginVersionArgs {
    #[arg(value_name = "PLUGIN_ID")]
    pub id: String,
    /// Optional exact SemVer version to install or update to.
    #[arg(long, value_name = "VERSION")]
    pub version: Option<String>,
}

/// Arguments for `plugin remove`.
#[derive(Debug, Args)]
pub struct PluginRemoveArgs {
    #[arg(value_name = "PLUGIN_ID")]
    pub id: String,
    /// Also delete `<data_dir>/plugins-data/<plugin_id>`.
    #[arg(long)]
    pub purge_data: bool,
}

pub(crate) async fn run_plugin(
    global: &GlobalArgs,
    command: PluginCommand,
    out: &mut impl Write,
) -> Result<u8, CliError> {
    match command {
        PluginCommand::List => {
            let plugins = global.authenticated_client()?.list_plugins().await?;
            write_json(out, &plugins, global.pretty)?;
        }
        PluginCommand::Show(args) => {
            let cwd = normalize_optional_str(args.cwd.as_deref(), "--cwd")?;
            let detail = global
                .authenticated_client()?
                .get_plugin(&args.id, args.probe_options, cwd)
                .await?;
            write_json(out, &detail, global.pretty)?;
        }
        PluginCommand::Enable { id } => {
            let resp = global.authenticated_client()?.enable_plugin(&id).await?;
            write_json(out, &resp, global.pretty)?;
        }
        PluginCommand::Disable { id } => {
            let resp = global.authenticated_client()?.disable_plugin(&id).await?;
            write_json(out, &resp, global.pretty)?;
        }
        PluginCommand::Config(args) => {
            let config = load_config_object(args.json.as_deref(), args.file.as_deref())?;
            let resp = global
                .authenticated_client()?
                .update_plugin_config(&args.id, &config)
                .await?;
            write_json(out, &resp, global.pretty)?;
        }
        PluginCommand::Import { zip_path } => {
            let zip_bytes = read_zip_bytes(&zip_path)?;
            let resp = global
                .authenticated_client()?
                .import_plugin_zip(zip_bytes)
                .await?;
            write_json(out, &resp, global.pretty)?;
        }
        PluginCommand::Install(args) => {
            let version = normalize_optional_str(args.version.as_deref(), "--version")?;
            let resp = global
                .authenticated_client()?
                .install_plugin(&args.id, version)
                .await?;
            write_json(out, &resp, global.pretty)?;
        }
        PluginCommand::Update(args) => {
            let version = normalize_optional_str(args.version.as_deref(), "--version")?;
            let resp = global
                .authenticated_client()?
                .update_plugin(&args.id, version)
                .await?;
            write_json(out, &resp, global.pretty)?;
        }
        PluginCommand::Cancel { id } => {
            let resp = global
                .authenticated_client()?
                .cancel_plugin_operation(&id)
                .await?;
            write_json(out, &resp, global.pretty)?;
        }
        PluginCommand::InstallState { id } => {
            let resp = global
                .authenticated_client()?
                .get_plugin_install_state(&id)
                .await?;
            write_json(out, &resp, global.pretty)?;
        }
        PluginCommand::Remove(args) => {
            let resp = global
                .authenticated_client()?
                .remove_plugin(&args.id, args.purge_data)
                .await?;
            write_json(out, &resp, global.pretty)?;
        }
    }
    Ok(EXIT_OK)
}

pub(crate) async fn run_store(
    global: &GlobalArgs,
    command: StoreCommand,
    out: &mut impl Write,
) -> Result<u8, CliError> {
    match command {
        StoreCommand::List => {
            let catalog = global.authenticated_client()?.list_store_plugins().await?;
            write_json(out, &catalog, global.pretty)?;
        }
    }
    Ok(EXIT_OK)
}

// ---------------------------------------------------------------------------
// Boundary parsing and validation helpers
// ---------------------------------------------------------------------------

fn normalize_optional_str<'a>(
    raw: Option<&'a str>,
    flag: &str,
) -> Result<Option<&'a str>, CliError> {
    match raw {
        None => Ok(None),
        Some(value) => {
            let trimmed = value.trim();
            if trimmed.is_empty() {
                Err(CliError::InvalidArgument(format!(
                    "{flag} must not be empty"
                )))
            } else {
                Ok(Some(trimmed))
            }
        }
    }
}

/// Load and parse a plugin config JSON object from `--json` or `--file`.
pub(crate) fn load_config_object(
    json_arg: Option<&str>,
    file_arg: Option<&Path>,
) -> Result<BTreeMap<String, Value>, CliError> {
    let raw = match (json_arg, file_arg) {
        (Some(inline), None) => inline.to_string(),
        (None, Some(path)) => read_text_or_stdin(path, "--file")?,
        (None, None) => {
            return Err(CliError::InvalidArgument(
                "plugin config requires --json <JSON_OBJECT> or --file <PATH>".to_string(),
            ));
        }
        (Some(_), Some(_)) => {
            return Err(CliError::InvalidArgument(
                "specify either --json or --file, not both".to_string(),
            ));
        }
    };
    parse_json_object(&raw, "plugin config")
}

/// Parse a JSON string and require a top-level object.
pub(crate) fn parse_json_object(
    raw: &str,
    label: &str,
) -> Result<BTreeMap<String, Value>, CliError> {
    let parsed: Value = serde_json::from_str(raw)
        .map_err(|err| CliError::InvalidArgument(format!("invalid {label} JSON: {err}")))?;
    match parsed {
        Value::Object(map) => Ok(map.into_iter().collect()),
        _ => Err(CliError::InvalidArgument(format!(
            "{label} must be a JSON object"
        ))),
    }
}

/// Read UTF-8 text from a file path, or stdin when the path is `-`.
pub(crate) fn read_text_or_stdin(path: &Path, flag: &str) -> Result<String, CliError> {
    if path.as_os_str() == "-" {
        let mut buf = String::new();
        std::io::stdin().read_to_string(&mut buf).map_err(|err| {
            CliError::InvalidArgument(format!("failed to read {flag} stdin: {err}"))
        })?;
        return Ok(buf);
    }
    std::fs::read_to_string(path).map_err(|err| {
        CliError::InvalidArgument(format!("failed to read {flag} '{}': {err}", path.display()))
    })
}

/// Read raw bytes from a local plugin ZIP archive and reject empty files.
pub(crate) fn read_zip_bytes(path: &Path) -> Result<Vec<u8>, CliError> {
    let bytes = std::fs::read(path).map_err(|err| {
        CliError::InvalidArgument(format!(
            "failed to read plugin archive '{}': {err}",
            path.display()
        ))
    })?;
    if bytes.is_empty() {
        return Err(CliError::InvalidArgument(format!(
            "plugin archive '{}' is empty",
            path.display()
        )));
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use std::process::ExitCode;

    use clap::Parser;
    use serde_json::json;
    use tempfile::TempDir;

    use super::*;
    use crate::cli::EXIT_ERROR;
    use crate::cli::commands::{Cli, execute};

    #[test]
    fn parses_all_plugin_and_store_subcommands() {
        for args in [
            vec!["eucli-as", "plugin", "list"],
            vec![
                "eucli-as",
                "plugin",
                "show",
                "mock-plugin",
                "--probe-options",
                "--cwd",
                "/tmp/work",
            ],
            vec!["eucli-as", "plugin", "enable", "mock-plugin"],
            vec!["eucli-as", "plugin", "disable", "mock-plugin"],
            vec![
                "eucli-as",
                "plugin",
                "config",
                "mock-plugin",
                "--json",
                r#"{"echoConfig":true}"#,
            ],
            vec![
                "eucli-as",
                "plugin",
                "config",
                "mock-plugin",
                "--file",
                "cfg.json",
            ],
            vec!["eucli-as", "plugin", "import", "pkg.zip"],
            vec![
                "eucli-as",
                "plugin",
                "install",
                "mock-plugin",
                "--version",
                "0.2.0",
            ],
            vec!["eucli-as", "plugin", "update", "mock-plugin"],
            vec!["eucli-as", "plugin", "cancel", "mock-plugin"],
            vec!["eucli-as", "plugin", "install-state", "mock-plugin"],
            vec![
                "eucli-as",
                "plugin",
                "remove",
                "mock-plugin",
                "--purge-data",
            ],
            vec!["eucli-as", "store", "list"],
        ] {
            Cli::try_parse_from(&args).unwrap_or_else(|e| panic!("failed for {args:?}: {e}"));
        }

        // `--json` and `--file` are mutually exclusive.
        assert!(
            Cli::try_parse_from([
                "eucli-as",
                "plugin",
                "config",
                "mock-plugin",
                "--json",
                "{}",
                "--file",
                "cfg.json",
            ])
            .is_err()
        );
    }

    #[test]
    fn validates_config_json_objects_and_zip_files() {
        let map = load_config_object(Some(r#"{"a":1,"b":"two"}"#), None).unwrap();
        assert_eq!(map["a"], json!(1));
        assert_eq!(map["b"], json!("two"));

        assert!(matches!(
            load_config_object(None, None),
            Err(CliError::InvalidArgument(_))
        ));
        assert!(matches!(
            load_config_object(Some("[1,2]"), None),
            Err(CliError::InvalidArgument(msg)) if msg.contains("JSON object")
        ));
        assert!(matches!(
            load_config_object(Some("{broken"), None),
            Err(CliError::InvalidArgument(_))
        ));

        let tmp = TempDir::new().unwrap();
        let cfg_path = tmp.path().join("cfg.json");
        std::fs::write(&cfg_path, r#"{"echoConfig":true}"#).unwrap();
        let from_file = load_config_object(None, Some(&cfg_path)).unwrap();
        assert_eq!(from_file["echoConfig"], json!(true));

        let empty_zip = tmp.path().join("empty.zip");
        std::fs::write(&empty_zip, b"").unwrap();
        assert!(matches!(
            read_zip_bytes(&empty_zip),
            Err(CliError::InvalidArgument(msg)) if msg.contains("empty")
        ));

        let missing_zip = tmp.path().join("missing.zip");
        assert!(matches!(
            read_zip_bytes(&missing_zip),
            Err(CliError::InvalidArgument(_))
        ));
    }

    #[tokio::test]
    async fn invalid_plugin_config_fails_before_network() {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = execute(
            [
                "eucli-as",
                "plugin",
                "config",
                "mock-plugin",
                "--json",
                "[]",
            ],
            &mut out,
            &mut err,
        )
        .await;
        assert_eq!(code, ExitCode::from(EXIT_ERROR));
        assert!(out.is_empty());
        let body: Value = serde_json::from_slice(&err).unwrap();
        assert_eq!(body["code"], "invalid_argument");
    }
}
