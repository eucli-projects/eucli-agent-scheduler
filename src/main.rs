use std::fs;
use std::net::SocketAddr;
use std::process::ExitCode;
use std::sync::Arc;

use eucli_agent_scheduler::acp_driver::AcpDriver;
use eucli_agent_scheduler::agents::AgentRegistry;
use eucli_agent_scheduler::auth::AuthConfig;
use eucli_agent_scheduler::manager::SessionManager;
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

    let registry = match AgentRegistry::load(Some(&config.data_dir), config.agents_file.as_deref())
    {
        Ok(registry) => registry,
        Err(err) => {
            tracing::error!(error = %err, "failed to load agent registry");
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

    let manager = match SessionManager::new(config.clone(), registry, store, Arc::new(AcpDriver)) {
        Ok(manager) => manager,
        Err(err) => {
            tracing::error!(error = %err, "failed to initialize session manager");
            return ExitCode::FAILURE;
        }
    };

    let addr_str = format!("{}:{}", config.host, config.port);
    let addr: SocketAddr = match addr_str.parse() {
        Ok(a) => a,
        Err(err) => {
            tracing::error!(addr = %addr_str, error = %err, "invalid bind address");
            return ExitCode::FAILURE;
        }
    };

    let listener = match TcpListener::bind(addr).await {
        Ok(l) => l,
        Err(err) => {
            tracing::error!(addr = %addr, error = %err, "failed to bind TCP listener");
            return ExitCode::FAILURE;
        }
    };

    tracing::info!(
        addr = %addr,
        suffix = ?config.instance_suffix,
        data_dir = %config.data_dir.display(),
        profile_path = %auth.profile_path.display(),
        "eucli-agent-scheduler listening"
    );

    let state = Arc::new(AppState::new(config, auth, manager.clone()));
    let app = build_router(state);

    let serve_result = axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await;

    manager.shutdown().await;

    if let Err(err) = serve_result {
        tracing::error!(error = %err, "server error");
        return ExitCode::FAILURE;
    }

    ExitCode::SUCCESS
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
