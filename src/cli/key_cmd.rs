//! `key` subcommands for `eucli-as` (multi-key RBAC administration).
//!
//! Boundary validation happens before any HTTP call so empty names or empty
//! plugin allowlist entries fail fast with `invalid_argument`.

use std::io::Write;

use clap::{Args, Subcommand};

use crate::auth::ApiScope;

use super::commands::GlobalArgs;
use super::http_workflows::CreateApiKeyRequest;
use super::{CliError, EXIT_OK, write_json};

/// `eucli-as key ...` subcommands.
#[derive(Debug, Subcommand)]
pub enum KeyCommand {
    /// Issue a new scoped client API key (prints the one-time plaintext key).
    Create(KeyCreateArgs),
    /// List all issued client API keys (metadata only; plaintext is never stored).
    List,
    /// Show metadata for one client API key.
    Get {
        #[arg(value_name = "KEY_ID")]
        id: String,
    },
    /// Revoke a client API key so future requests using it are rejected.
    Revoke {
        #[arg(value_name = "KEY_ID")]
        id: String,
    },
}

/// Arguments for `eucli-as key create`.
#[derive(Debug, Args)]
pub struct KeyCreateArgs {
    /// Human-readable label for the issued API key.
    #[arg(long, value_name = "NAME")]
    pub name: String,
    /// Permission scope(s) to grant; repeatable. Defaults to `own_sessions` on the server.
    #[arg(
        long = "scope",
        value_name = "SCOPE",
        value_parser = str::parse::<ApiScope>,
    )]
    pub scope: Vec<ApiScope>,
    /// Restrict the key to specific plugin IDs; repeatable. Omit to allow all plugins.
    #[arg(long = "allow-plugin", value_name = "PLUGIN_ID")]
    pub allow_plugin: Vec<String>,
}

impl KeyCreateArgs {
    pub(crate) fn into_request(self) -> Result<CreateApiKeyRequest, CliError> {
        let name = self.name.trim().to_string();
        if name.is_empty() {
            return Err(CliError::InvalidArgument(
                "--name must not be empty".to_string(),
            ));
        }

        let scopes = (!self.scope.is_empty()).then_some(self.scope);

        let allowed_plugins = if self.allow_plugin.is_empty() {
            None
        } else {
            let mut list = Vec::with_capacity(self.allow_plugin.len());
            for raw in self.allow_plugin {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    return Err(CliError::InvalidArgument(
                        "--allow-plugin entries must not be empty".to_string(),
                    ));
                }
                list.push(trimmed.to_string());
            }
            Some(list)
        };

        Ok(CreateApiKeyRequest {
            name,
            scopes,
            allowed_plugins,
        })
    }
}

pub(crate) async fn run_key(
    global: &GlobalArgs,
    command: KeyCommand,
    out: &mut impl Write,
) -> Result<u8, CliError> {
    let pretty = global.pretty;
    match command {
        KeyCommand::Create(args) => {
            let req = args.into_request()?;
            let resp = global.authenticated_client()?.create_api_key(&req).await?;
            write_json(out, &resp, pretty)?;
        }
        KeyCommand::List => {
            let resp = global.authenticated_client()?.list_api_keys().await?;
            write_json(out, &resp, pretty)?;
        }
        KeyCommand::Get { id } => {
            let resp = global.authenticated_client()?.get_api_key(&id).await?;
            write_json(out, &resp, pretty)?;
        }
        KeyCommand::Revoke { id } => {
            let resp = global.authenticated_client()?.revoke_api_key(&id).await?;
            write_json(out, &resp, pretty)?;
        }
    }
    Ok(EXIT_OK)
}

#[cfg(test)]
mod tests {
    use std::process::ExitCode;

    use clap::Parser;
    use serde_json::Value;

    use super::*;
    use crate::cli::EXIT_ERROR;
    use crate::cli::commands::{Cli, execute};

    #[test]
    fn parses_all_key_subcommands_and_builds_requests() {
        for args in [
            vec![
                "eucli-as",
                "key",
                "create",
                "--name",
                "worker-a",
                "--scope",
                "own_sessions",
                "--scope",
                "manage_plugins",
                "--allow-plugin",
                "mock-a",
                "--allow-plugin",
                "mock-b",
            ],
            vec!["eucli-as", "key", "create", "--name", "minimal"],
            vec!["eucli-as", "key", "list"],
            vec!["eucli-as", "key", "get", "key-123"],
            vec!["eucli-as", "key", "revoke", "key-123"],
        ] {
            Cli::try_parse_from(&args).unwrap_or_else(|e| panic!("failed for {args:?}: {e}"));
        }

        // Invalid scope is rejected by clap immediately.
        assert!(
            Cli::try_parse_from([
                "eucli-as",
                "key",
                "create",
                "--name",
                "bad",
                "--scope",
                "super_admin",
            ])
            .is_err()
        );

        let req = KeyCreateArgs {
            name: "  ops-bot  ".into(),
            scope: vec![ApiScope::AllSessions, ApiScope::ManageKeys],
            allow_plugin: vec![" p1 ".into()],
        }
        .into_request()
        .unwrap();
        assert_eq!(req.name, "ops-bot");
        assert_eq!(
            req.scopes,
            Some(vec![ApiScope::AllSessions, ApiScope::ManageKeys])
        );
        assert_eq!(req.allowed_plugins, Some(vec!["p1".into()]));

        let defaults = KeyCreateArgs {
            name: "basic".into(),
            scope: Vec::new(),
            allow_plugin: Vec::new(),
        }
        .into_request()
        .unwrap();
        assert_eq!(defaults.scopes, None);
        assert_eq!(defaults.allowed_plugins, None);
    }

    #[tokio::test]
    async fn rejects_empty_key_name_and_blank_plugin_before_network() {
        for args in [
            vec!["eucli-as", "key", "create", "--name", "   "],
            vec![
                "eucli-as",
                "key",
                "create",
                "--name",
                "valid",
                "--allow-plugin",
                " ",
            ],
        ] {
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let code = execute(args, &mut out, &mut err).await;
            assert_eq!(code, ExitCode::from(EXIT_ERROR));
            assert!(out.is_empty());
            let body: Value = serde_json::from_slice(&err).unwrap();
            assert_eq!(body["code"], "invalid_argument");
        }
    }
}
