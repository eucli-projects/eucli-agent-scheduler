use std::collections::HashSet;
use std::fs;
use std::net::SocketAddr;
use std::path::Path;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use eucli_agent_scheduler::attachments::AttachmentStore;
use eucli_agent_scheduler::auth::AuthConfig;
use eucli_agent_scheduler::manager::SessionManager;
use eucli_agent_scheduler::plugin::driver::PluginAgentDriver;
use eucli_agent_scheduler::plugin::host::PluginHost;
use eucli_agent_scheduler::plugin::lifecycle::PluginLifecycleManager;
use eucli_agent_scheduler::plugin::store_index::StoreIndexClient;
use eucli_agent_scheduler::plugin::{DrainSessionsHook, HostLifecycleHooks};
use eucli_agent_scheduler::store::Store;
use eucli_agent_scheduler::{AppState, build_router, load_config_from_env};
use tokio::net::TcpListener;
use tracing_subscriber::EnvFilter;

const PROGRAM_NAME: &str = "eucli-agent-scheduler";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ServerCliAction {
    Run,
    PrintVersion,
    PrintHelp,
}

fn parse_server_cli_action(args: &[String]) -> Result<ServerCliAction, String> {
    match args {
        [] => Ok(ServerCliAction::Run),
        [flag] if flag == "--version" || flag == "-V" => Ok(ServerCliAction::PrintVersion),
        [flag] if flag == "--help" || flag == "-h" => Ok(ServerCliAction::PrintHelp),
        other => Err(format!(
            "{PROGRAM_NAME} does not accept arguments: {} (use --version or --help)",
            other.join(" ")
        )),
    }
}

/// Formats the canonical FastWindow v5 `service-app` readiness line.
/// `fw-app.json` matches `"is ready"`, so this wording is a host-facing contract.
fn format_ready_line(version: &str, addr: SocketAddr) -> String {
    format!("{PROGRAM_NAME} v{version} is ready — listening on http://{addr}")
}

#[tokio::main]
async fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match parse_server_cli_action(&args) {
        Ok(ServerCliAction::PrintVersion) => {
            println!("{PROGRAM_NAME} {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        Ok(ServerCliAction::PrintHelp) => {
            println!(
                "Usage: {PROGRAM_NAME} [--version | --help]\n\
                 Configure via EUCLI_AGENT_SCHEDULER_* env vars, launch.local.json, or data/service-profile.json."
            );
            return ExitCode::SUCCESS;
        }
        Err(err) => {
            eprintln!("{err}");
            return ExitCode::from(2);
        }
        Ok(ServerCliAction::Run) => {}
    }

    init_tracing();
    run_server().await
}

struct RuntimeContext {
    state: Arc<AppState>,
    manager: SessionManager,
    plugin_host: PluginHost,
    host_version: String,
    bind_addr: SocketAddr,
    instance_suffix: Option<String>,
    data_dir: std::path::PathBuf,
    profile_path: std::path::PathBuf,
}

async fn run_server() -> ExitCode {
    let ctx = match bootstrap_runtime().await {
        Ok(ctx) => ctx,
        Err(err) => {
            tracing::error!(error = %err, "failed to start server");
            return ExitCode::FAILURE;
        }
    };
    serve_http(ctx).await
}

async fn bootstrap_runtime() -> Result<RuntimeContext, String> {
    let mut config = load_config_from_env(|k| std::env::var(k).ok())
        .map_err(|err| format!("invalid configuration: {err}"))?;
    fs::create_dir_all(&config.data_dir).map_err(|err| {
        format!(
            "failed to prepare data directory {}: {err}",
            config.data_dir.display()
        )
    })?;

    let auth = AuthConfig::load_or_init(
        &config.data_dir,
        config.port,
        config.port_override,
        config.api_key.as_deref(),
    )
    .map_err(|err| format!("failed to initialize auth configuration: {err}"))?;
    config.port = auth.port();

    let bind_addr: SocketAddr =
        format!("{}:{}", config.host, config.port)
            .parse()
            .map_err(|err| {
                format!(
                    "invalid bind address {}:{}: {err}",
                    config.host, config.port
                )
            })?;

    let db_path = config.data_dir.join("scheduler.db");
    let store = Store::open(&db_path)
        .map_err(|err| format!("failed to open SQLite store {}: {err}", db_path.display()))?;

    let attachments =
        AttachmentStore::from_data_dir_with_limit(&config.data_dir, config.max_attachment_bytes);
    let host_version = env!("CARGO_PKG_VERSION").to_string();
    let plugin_host = PluginHost::new(
        config.data_dir.clone(),
        host_version.clone(),
        Duration::from_secs(config.plugin_heartbeat_interval_secs),
        Duration::from_secs(config.plugin_heartbeat_timeout_secs),
    )
    .map_err(|err| format!("failed to initialize plugin host: {err}"))?;

    let driver = Arc::new(PluginAgentDriver::new(plugin_host.clone()));
    let manager = SessionManager::new(
        config.clone(),
        plugin_host.clone(),
        attachments,
        store,
        driver,
    )
    .map_err(|err| format!("failed to initialize session manager: {err}"))?;

    let lifecycle = build_plugin_lifecycle(&config, &host_version, &plugin_host, &manager);
    reconcile_plugins(&config.data_dir, &lifecycle, &plugin_host).await?;
    plugin_host.start_boot_plugins().await;

    let instance_suffix = config.instance_suffix.clone();
    let data_dir = config.data_dir.clone();
    let profile_path = auth.profile_path.clone();
    let state = Arc::new(AppState::new(
        config,
        auth,
        manager.clone(),
        plugin_host.clone(),
        lifecycle,
    ));

    Ok(RuntimeContext {
        state,
        manager,
        plugin_host,
        host_version,
        bind_addr,
        instance_suffix,
        data_dir,
        profile_path,
    })
}

fn build_plugin_lifecycle(
    config: &eucli_agent_scheduler::ServerConfig,
    host_version: &str,
    plugin_host: &PluginHost,
    manager: &SessionManager,
) -> Arc<PluginLifecycleManager> {
    let store_client = StoreIndexClient::with_cache_path(
        config.plugin_store_index_url.clone(),
        config.plugin_store_allowed_hosts.clone(),
        Some(config.data_dir.join("store-index-cache.json")),
    );
    let drain_manager = manager.clone();
    let drain_hook: DrainSessionsHook = Arc::new(move |plugin_id: String| {
        let mgr = drain_manager.clone();
        Box::pin(async move {
            mgr.drain_sessions_for_plugin(&plugin_id)
                .await
                .map(|_| ())
                .map_err(|err| err.to_string())
        })
    });
    let hooks = Arc::new(HostLifecycleHooks::new(
        plugin_host.clone(),
        Some(drain_hook),
    ));
    Arc::new(PluginLifecycleManager::new(
        config.data_dir.clone(),
        host_version.to_string(),
        store_client,
        hooks,
    ))
}

async fn serve_http(ctx: RuntimeContext) -> ExitCode {
    let listener = match TcpListener::bind(ctx.bind_addr).await {
        Ok(l) => l,
        Err(err) => {
            tracing::error!(addr = %ctx.bind_addr, error = %err, "failed to bind TCP listener");
            ctx.plugin_host.shutdown_all().await;
            return ExitCode::FAILURE;
        }
    };
    let bound_addr = listener.local_addr().unwrap_or(ctx.bind_addr);
    let ready_line = format_ready_line(&ctx.host_version, bound_addr);

    tracing::info!(
        addr = %bound_addr,
        suffix = ?ctx.instance_suffix,
        data_dir = %ctx.data_dir.display(),
        profile_path = %ctx.profile_path.display(),
        plugins = ctx.plugin_host.list_plugins().len(),
        "{ready_line}"
    );

    let workflows = ctx.state.workflows.clone();
    let app = build_router(ctx.state);
    let serve_result = axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await;

    workflows.shutdown().await;
    ctx.manager.shutdown().await;
    ctx.plugin_host.shutdown_all().await;

    if let Err(err) = serve_result {
        tracing::error!(error = %err, "server error");
        return ExitCode::FAILURE;
    }

    ExitCode::SUCCESS
}

async fn reconcile_plugins(
    data_dir: &Path,
    lifecycle: &PluginLifecycleManager,
    plugin_host: &PluginHost,
) -> Result<(), String> {
    let report = lifecycle
        .reconcile_interrupted_staging()
        .map_err(|err| format!("failed to reconcile interrupted plugin staging: {err}"))?;
    if !report.cleaned_paths.is_empty() || !report.restored_backups.is_empty() {
        tracing::info!(
            cleaned = report.cleaned_paths.len(),
            restored = report.restored_backups.len(),
            "reconciled interrupted plugin staging artifacts"
        );
    }
    for plugin_id in restored_plugin_ids(data_dir, &report.restored_backups) {
        if let Err(err) = plugin_host.reload_plugin(&plugin_id).await {
            tracing::warn!(
                plugin_id = %plugin_id,
                error = %err,
                "failed to reload plugin after backup restoration"
            );
        }
    }
    Ok(())
}

fn restored_plugin_ids(data_dir: &Path, restored_paths: &[std::path::PathBuf]) -> Vec<String> {
    let plugins_root = data_dir.join("plugins");
    let mut ids = HashSet::new();
    for path in restored_paths {
        if let Ok(rel) = path.strip_prefix(&plugins_root)
            && let Some(first) = rel.components().next()
            && let Some(id) = first.as_os_str().to_str()
        {
            ids.insert(id.to_string());
        }
    }
    ids.into_iter().collect()
}

fn init_tracing() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .try_init();
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        } else {
            std::future::pending::<()>().await;
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ready_line_contains_fastwindow_contract_marker() {
        let addr: SocketAddr = "127.0.0.1:9380".parse().unwrap();
        let line = format_ready_line("0.2.0", addr);
        assert!(line.contains("is ready"));
        assert_eq!(
            line,
            "eucli-agent-scheduler v0.2.0 is ready — listening on http://127.0.0.1:9380"
        );
    }

    #[test]
    fn cli_action_parses_version_help_and_rejects_unknown_args() {
        assert_eq!(parse_server_cli_action(&[]), Ok(ServerCliAction::Run));
        assert_eq!(
            parse_server_cli_action(&["--version".to_string()]),
            Ok(ServerCliAction::PrintVersion)
        );
        assert_eq!(
            parse_server_cli_action(&["-V".to_string()]),
            Ok(ServerCliAction::PrintVersion)
        );
        assert_eq!(
            parse_server_cli_action(&["--help".to_string()]),
            Ok(ServerCliAction::PrintHelp)
        );
        assert!(parse_server_cli_action(&["--unknown".to_string()]).is_err());
    }
}
