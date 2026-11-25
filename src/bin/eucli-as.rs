use std::process::ExitCode;

#[tokio::main]
async fn main() -> ExitCode {
    eucli_agent_scheduler::cli::commands::run_from_env().await
}
