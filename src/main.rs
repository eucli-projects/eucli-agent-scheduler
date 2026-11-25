use std::fs;
use std::net::SocketAddr;
use std::process::ExitCode;
use std::sync::Arc;

use eucli_agent_scheduler::{AppState, build_router, load_config_from_env};
use tokio::net::TcpListener;

#[tokio::main]
async fn main() -> ExitCode {
    let config = match load_config_from_env(|k| std::env::var(k).ok()) {
        Ok(cfg) => cfg,
        Err(err) => {
            eprintln!("eucli-agent-scheduler: invalid configuration: {err}");
            return ExitCode::FAILURE;
        }
    };

    if let Err(err) = fs::create_dir_all(&config.data_dir) {
        eprintln!(
            "eucli-agent-scheduler: failed to prepare data dir {}: {err}",
            config.data_dir.display()
        );
        return ExitCode::FAILURE;
    }

    let addr_str = format!("{}:{}", config.host, config.port);
    let addr: SocketAddr = match addr_str.parse() {
        Ok(a) => a,
        Err(err) => {
            eprintln!("eucli-agent-scheduler: invalid bind address '{addr_str}': {err}");
            return ExitCode::FAILURE;
        }
    };

    let listener = match TcpListener::bind(addr).await {
        Ok(l) => l,
        Err(err) => {
            eprintln!("eucli-agent-scheduler: failed to bind {addr}: {err}");
            return ExitCode::FAILURE;
        }
    };

    eprintln!(
        "eucli-agent-scheduler listening on http://{addr} (suffix={:?}, data_dir={})",
        config.instance_suffix,
        config.data_dir.display()
    );

    let state = Arc::new(AppState { config });
    let app = build_router(state);

    if let Err(err) = axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await
    {
        eprintln!("eucli-agent-scheduler: server error: {err}");
        return ExitCode::FAILURE;
    }

    ExitCode::SUCCESS
}

async fn shutdown_signal() {
    let _ = tokio::signal::ctrl_c().await;
}
