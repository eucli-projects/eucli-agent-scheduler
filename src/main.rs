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

#[tokio::main]
async fn main() -> ExitCode {
    init_tracing();

    let config = match load_config_from_env(|k| std::env::var(k).ok()) {
        Ok(cfg) => cfg,
        Err(err) => {
            tracing::error!(error = %err, "invalid configuration");
            return ExitCode::FAILURE;
        }
    };

    if let Err(err) = fs::create_dir_all(&config.data_dir) {
        tracing::error!(
            data_dir = %config.data_dir.display(),
            error = %err,
            "failed to prepare data directory"
        );
        return ExitCode::FAILURE;
    }

    let auth = match AuthConfig::load_or_init(
        &config.data_dir,
        config.port,
        config.instance_suffix.clone(),
        config.api_key.as_deref(),
    ) {
        Ok(auth) => auth,
        Err(err) => {
            tracing::error!(error = %err, "failed to initialize auth configuration");
            return ExitCode::FAILURE;
        }
    };

    let db_path = config.data_dir.join("scheduler.db");
    let store = match Store::open(&db_path) {
        Ok(store) => store,
        Err(err) => {
            tracing::error!(db_path = %db_path.display(), error = %err, "failed to open SQLite store");
            return ExitCode::FAILURE;
        }
    };

    let attachments =
        AttachmentStore::from_data_dir_with_limit(&config.data_dir, config.max_attachment_bytes);
    let host_version = env!("CARGO_PKG_VERSION").to_string();

    let plugin_host = match PluginHost::new(
        config.data_dir.clone(),
        host_version.clone(),
        Duration::from_secs(config.plugin_heartbeat_interval_secs),
        Duration::from_secs(config.plugin_heartbeat_timeout_secs),
    ) {
        Ok(host) => host,
        Err(err) => {
            tracing::error!(error = %err, "failed to initialize plugin host");
            return ExitCode::FAILURE;
        }
    };

    let driver = Arc::new(PluginAgentDriver::new(plugin_host.clone()));
    let manager = match SessionManager::new(
        config.clone(),
        plugin_host.clone(),
        attachments,
        store,
        driver,
    ) {
        Ok(manager) => manager,
        Err(err) => {
            tracing::error!(error = %err, "failed to initialize session manager");
            return ExitCode::FAILURE;
        }
    };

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
    let lifecycle = Arc::new(PluginLifecycleManager::new(
        config.data_dir.clone(),
        host_version,
        store_client,
        hooks,
    ));

    match lifecycle.reconcile_interrupted_staging() {
        Ok(report) => {
            if !report.cleaned_paths.is_empty() || !report.restored_backups.is_empty() {
                tracing::info!(
                    cleaned = report.cleaned_paths.len(),
                    restored = report.restored_backups.len(),
                    "reconciled interrupted plugin staging artifacts"
                );
            }
            for plugin_id in restored_plugin_ids(&config.data_dir, &report.restored_backups) {
                if let Err(err) = plugin_host.reload_plugin(&plugin_id).await {
                    tracing::warn!(
                        plugin_id = %plugin_id,
                        error = %err,
                        "failed to reload plugin after backup restoration"
                    );
                }
            }
        }
        Err(err) => {
            tracing::error!(error = %err, "failed to reconcile interrupted plugin staging");
            return ExitCode::FAILURE;
        }
    }

    plugin_host.start_boot_plugins().await;

    let addr_str = format!("{}:{}", config.host, config.port);
    let addr: SocketAddr = match addr_str.parse() {
        Ok(a) => a,
        Err(err) => {
            tracing::error!(addr = %addr_str, error = %err, "invalid bind address");
            plugin_host.shutdown_all().await;
            return ExitCode::FAILURE;
        }
    };

    let listener = match TcpListener::bind(addr).await {
        Ok(l) => l,
        Err(err) => {
            tracing::error!(addr = %addr, error = %err, "failed to bind TCP listener");
            plugin_host.shutdown_all().await;
            return ExitCode::FAILURE;
        }
    };

    tracing::info!(
        addr = %addr,
        suffix = ?config.instance_suffix,
        data_dir = %config.data_dir.display(),
        profile_path = %auth.profile_path.display(),
        plugins = plugin_host.list_plugins().len(),
        "eucli-agent-scheduler listening"
    );

    let state = Arc::new(AppState::new(
        config,
        auth,
        manager.clone(),
        plugin_host.clone(),
        lifecycle,
    ));
    let app = build_router(state);

    let serve_result = axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await;

    manager.shutdown().await;
    plugin_host.shutdown_all().await;

    if let Err(err) = serve_result {
        tracing::error!(error = %err, "server error");
        return ExitCode::FAILURE;
    }

    ExitCode::SUCCESS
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
