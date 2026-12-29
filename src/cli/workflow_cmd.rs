//! `workflow` (`wf`) subcommands for `eucli-as`.
//!
//! Supports importing/replacing declarative JSON workflow files (including
//! stdin `-`), incremental CLI-native editing (`edit`, `node set-agent`,
//! `node set-program`, `node remove`), pre-flight validation, launching runs,
//! cancellation, and real-time SSE NDJSON streaming (`--watch` / `run-watch`).

use std::io::Write;
use std::path::{Path, PathBuf};

use clap::{Args, Subcommand};
use futures_util::{Stream, StreamExt};
use serde::Serialize;

use crate::event::PermissionPolicy;
use crate::workflow::{
    AgentNodeSpec, PatchWorkflowRequest, ProgramNodeSpec, WorkflowDefinition, WorkflowInput,
    WorkflowNode, WorkflowNodeKind, WorkflowNodeRunRecord, WorkflowRunEvent, WorkflowRunEventBody,
    WorkflowRunRecord, WorkflowRunStatus,
};

use super::commands::GlobalArgs;
use super::http::SchedulerClient;
use super::plugin_cmd::read_text_or_stdin;
use super::session_cmd::{parse_env_pairs, parse_option_pairs};
use super::sse;
use super::{CliError, EXIT_OK, EXIT_WAIT_FAILED, write_json};

/// `eucli-as workflow ...` (alias `wf`) subcommands.
#[derive(Debug, Subcommand)]
pub enum WorkflowCommand {
    /// Import a declarative JSON workflow definition from a file or stdin (`-`).
    Create(WorkflowCreateArgs),
    /// Replace an existing workflow definition in full from a JSON file or stdin (`-`).
    Replace(WorkflowReplaceArgs),
    /// List workflows accessible to the authenticated API key.
    List,
    /// Show one workflow definition.
    Get {
        #[arg(value_name = "WORKFLOW_ID")]
        workflow_id: String,
    },
    /// Delete a workflow (cancelling any active runs first).
    Delete {
        #[arg(value_name = "WORKFLOW_ID")]
        workflow_id: String,
    },
    /// Run full static and runtime pre-flight validation against a workflow.
    Validate {
        #[arg(value_name = "WORKFLOW_ID")]
        workflow_id: String,
    },
    /// Incrementally patch workflow metadata, literal allowlist, or nodes.
    Edit(WorkflowEditArgs),
    /// Directly add, update, or remove individual workflow nodes without rewriting JSON.
    Node {
        #[command(subcommand)]
        command: WorkflowNodeCommand,
    },
    /// Start a new workflow run, optionally streaming NDJSON events until completion.
    Run(WorkflowRunArgs),
    /// List historical and active runs for a workflow.
    Runs {
        #[arg(value_name = "WORKFLOW_ID")]
        workflow_id: String,
    },
    /// Show one workflow run along with all node execution records.
    RunGet {
        #[arg(value_name = "RUN_ID")]
        run_id: String,
    },
    /// Cancel an active workflow run and its child sessions/processes.
    RunCancel {
        #[arg(value_name = "RUN_ID")]
        run_id: String,
    },
    /// Stream workflow run events as compact NDJSON lines until the run terminates.
    RunWatch(WorkflowRunWatchArgs),
}

/// `eucli-as workflow node ...` subcommands.
#[derive(Debug, Subcommand)]
pub enum WorkflowNodeCommand {
    /// Add or replace an Agent node via `PATCH /v1/workflows/{id}` (`upsert_nodes`).
    SetAgent(SetAgentNodeArgs),
    /// Add or replace a Program node via `PATCH /v1/workflows/{id}` (`upsert_nodes`).
    SetProgram(SetProgramNodeArgs),
    /// Remove a node by ID via `PATCH /v1/workflows/{id}` (`remove_node_ids`).
    Remove {
        #[arg(value_name = "WORKFLOW_ID")]
        workflow_id: String,
        #[arg(value_name = "NODE_ID")]
        node_id: String,
    },
}

#[derive(Debug, Args)]
pub struct WorkflowCreateArgs {
    /// Path to a workflow JSON file (`-` reads from stdin).
    #[arg(long, value_name = "PATH")]
    pub file: PathBuf,
    /// Immediately start a run after registering the workflow.
    #[arg(long)]
    pub run: bool,
    /// Immediately start a run and stream SSE events as NDJSON until completion (implies `--run`).
    #[arg(long)]
    pub watch: bool,
}

#[derive(Debug, Args)]
pub struct WorkflowReplaceArgs {
    #[arg(value_name = "WORKFLOW_ID")]
    pub workflow_id: String,
    /// Path to the replacement workflow JSON file (`-` reads from stdin).
    #[arg(long, value_name = "PATH")]
    pub file: PathBuf,
}

#[derive(Debug, Args)]
pub struct WorkflowEditArgs {
    #[arg(value_name = "WORKFLOW_ID")]
    pub workflow_id: String,
    /// New workflow display name.
    #[arg(long, value_name = "NAME")]
    pub name: Option<String>,
    /// New workflow description.
    #[arg(long, value_name = "TEXT", allow_hyphen_values = true)]
    pub description: Option<String>,
    /// Add a literal placeholder token to the workflow allowlist; repeatable.
    #[arg(long = "add-allowlist", value_name = "TOKEN")]
    pub add_allowlist: Vec<String>,
    /// Remove a literal placeholder token from the workflow allowlist; repeatable.
    #[arg(long = "remove-allowlist", value_name = "TOKEN")]
    pub remove_allowlist: Vec<String>,
    /// Remove a node by ID; repeatable.
    #[arg(long = "remove-node", value_name = "NODE_ID")]
    pub remove_node: Vec<String>,
    /// Optional base `PatchWorkflowRequest` JSON file (`-` reads from stdin).
    #[arg(long = "patch-file", value_name = "PATH")]
    pub patch_file: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub struct SharedNodeArgs {
    /// Unique node identifier within the workflow.
    #[arg(long, value_name = "NODE_ID")]
    pub id: String,
    /// Optional human-readable node display name.
    #[arg(long, value_name = "NAME")]
    pub name: Option<String>,
    /// Upstream dependency node ID; repeatable.
    #[arg(long = "dep", value_name = "NODE_ID")]
    pub dep: Vec<String>,
    /// Register this node's final output as global placeholder `{{NAME}}`.
    #[arg(long = "register-output", value_name = "PLACEHOLDER_NAME")]
    pub register_output: Option<String>,
    /// Node-local literal `{{token}}` allowlist entry; repeatable.
    #[arg(long = "allow-placeholder", value_name = "TOKEN")]
    pub allow_placeholder: Vec<String>,
}

#[derive(Debug, Args)]
pub struct SetAgentNodeArgs {
    #[arg(value_name = "WORKFLOW_ID")]
    pub workflow_id: String,
    #[command(flatten)]
    pub common: SharedNodeArgs,
    /// Installed scheduler plugin ID backing this agent node.
    #[arg(long = "plugin", alias = "agent", value_name = "PLUGIN_ID")]
    pub plugin: String,
    /// Working directory for the agent session.
    #[arg(long, value_name = "DIR")]
    pub cwd: PathBuf,
    /// Inline prompt text (supports `{{placeholder}}` references).
    #[arg(
        long,
        value_name = "TEXT",
        allow_hyphen_values = true,
        conflicts_with = "prompt_file"
    )]
    pub prompt: Option<String>,
    /// Read prompt text from a file (`-` reads from stdin).
    #[arg(long, value_name = "PATH", conflicts_with = "prompt")]
    pub prompt_file: Option<PathBuf>,
    /// Permission approval policy for the agent session.
    #[arg(
        long = "permission-policy",
        alias = "policy",
        value_name = "POLICY",
        value_parser = str::parse::<PermissionPolicy>
    )]
    pub permission_policy: Option<PermissionPolicy>,
    /// Plugin session option `KEY=VALUE`; repeatable.
    #[arg(long = "option", value_name = "KEY=VALUE")]
    pub option: Vec<String>,
    /// Extra environment variable `KEY=VALUE`; repeatable.
    #[arg(long = "env", value_name = "KEY=VALUE")]
    pub env: Vec<String>,
}

#[derive(Debug, Args)]
pub struct SetProgramNodeArgs {
    #[arg(value_name = "WORKFLOW_ID")]
    pub workflow_id: String,
    #[command(flatten)]
    pub common: SharedNodeArgs,
    /// Executable program name or path.
    #[arg(long, value_name = "CMD")]
    pub command: String,
    /// Working directory for the program process.
    #[arg(long, value_name = "DIR")]
    pub cwd: PathBuf,
    /// Command-line argument passed to the program; repeatable.
    #[arg(long = "arg", value_name = "ARG", allow_hyphen_values = true)]
    pub arg: Vec<String>,
    /// Optional UTF-8 text fed to the program's stdin.
    #[arg(
        long,
        value_name = "TEXT",
        allow_hyphen_values = true,
        conflicts_with = "stdin_file"
    )]
    pub stdin: Option<String>,
    /// Read program stdin text from a file (`-` reads from stdin).
    #[arg(long, value_name = "PATH", conflicts_with = "stdin")]
    pub stdin_file: Option<PathBuf>,
    /// Extra environment variable `KEY=VALUE`; repeatable.
    #[arg(long = "env", value_name = "KEY=VALUE")]
    pub env: Vec<String>,
}

#[derive(Debug, Args)]
pub struct WorkflowRunArgs {
    #[arg(value_name = "WORKFLOW_ID")]
    pub workflow_id: String,
    /// Stream SSE run events as NDJSON lines until the run reaches a terminal state.
    #[arg(long)]
    pub watch: bool,
}

#[derive(Debug, Args)]
pub struct WorkflowRunWatchArgs {
    #[arg(value_name = "RUN_ID")]
    pub run_id: String,
    /// Replay events strictly after this sequence number.
    #[arg(long, default_value_t = 0)]
    pub after_seq: u64,
}

#[derive(Serialize)]
struct CreatedAndRunOutput {
    workflow: WorkflowDefinition,
    run: WorkflowRunRecord,
    nodes: Vec<WorkflowNodeRunRecord>,
}

// ---------------------------------------------------------------------------
// Command execution
// ---------------------------------------------------------------------------

pub(crate) async fn run_workflow(
    global: &GlobalArgs,
    command: WorkflowCommand,
    out: &mut impl Write,
) -> Result<u8, CliError> {
    let pretty = global.pretty;
    match command {
        WorkflowCommand::Create(args) => run_create(global, args, out).await,
        WorkflowCommand::Replace(args) => {
            let input = load_workflow_input(&args.file)?;
            let resp = global
                .authenticated_client()?
                .replace_workflow(&args.workflow_id, &input)
                .await?;
            emit_ok(out, pretty, &resp)
        }
        WorkflowCommand::List => {
            let resp = global.authenticated_client()?.list_workflows().await?;
            emit_ok(out, pretty, &resp)
        }
        WorkflowCommand::Get { workflow_id } => {
            let resp = global
                .authenticated_client()?
                .get_workflow(&workflow_id)
                .await?;
            emit_ok(out, pretty, &resp)
        }
        WorkflowCommand::Delete { workflow_id } => {
            let resp = global
                .authenticated_client()?
                .delete_workflow(&workflow_id)
                .await?;
            emit_ok(out, pretty, &resp)
        }
        WorkflowCommand::Validate { workflow_id } => {
            let resp = global
                .authenticated_client()?
                .validate_workflow(&workflow_id)
                .await?;
            emit_ok(out, pretty, &resp)
        }
        WorkflowCommand::Edit(args) => {
            let workflow_id = args.workflow_id.clone();
            let patch = build_edit_patch(args)?;
            let resp = global
                .authenticated_client()?
                .patch_workflow(&workflow_id, &patch)
                .await?;
            emit_ok(out, pretty, &resp)
        }
        WorkflowCommand::Node { command } => run_workflow_node(global, command, out).await,
        WorkflowCommand::Run(args) => run_start(global, args, out).await,
        WorkflowCommand::Runs { workflow_id } => {
            let resp = global
                .authenticated_client()?
                .list_workflow_runs(&workflow_id)
                .await?;
            emit_ok(out, pretty, &resp)
        }
        WorkflowCommand::RunGet { run_id } => {
            let resp = global
                .authenticated_client()?
                .get_workflow_run(&run_id)
                .await?;
            emit_ok(out, pretty, &resp)
        }
        WorkflowCommand::RunCancel { run_id } => {
            let resp = global
                .authenticated_client()?
                .cancel_workflow_run(&run_id)
                .await?;
            emit_ok(out, pretty, &resp)
        }
        WorkflowCommand::RunWatch(args) => {
            let client = global.authenticated_client()?;
            watch_workflow_run(&client, &args.run_id, args.after_seq, out).await
        }
    }
}

async fn run_create(
    global: &GlobalArgs,
    args: WorkflowCreateArgs,
    out: &mut impl Write,
) -> Result<u8, CliError> {
    let input = load_workflow_input(&args.file)?;
    let client = global.authenticated_client()?;
    let created = client.create_workflow(&input).await?;
    if !args.run && !args.watch {
        return emit_ok(out, global.pretty, &created);
    }
    let started = client.start_workflow_run(&created.workflow.id).await?;
    if args.watch {
        return watch_workflow_run(&client, &started.run.id, 0, out).await;
    }
    emit_ok(
        out,
        global.pretty,
        &CreatedAndRunOutput {
            workflow: created.workflow,
            run: started.run,
            nodes: started.nodes,
        },
    )
}

async fn run_start(
    global: &GlobalArgs,
    args: WorkflowRunArgs,
    out: &mut impl Write,
) -> Result<u8, CliError> {
    let client = global.authenticated_client()?;
    let started = client.start_workflow_run(&args.workflow_id).await?;
    if args.watch {
        return watch_workflow_run(&client, &started.run.id, 0, out).await;
    }
    emit_ok(out, global.pretty, &started)
}

async fn run_workflow_node(
    global: &GlobalArgs,
    command: WorkflowNodeCommand,
    out: &mut impl Write,
) -> Result<u8, CliError> {
    let (workflow_id, patch) = match command {
        WorkflowNodeCommand::SetAgent(args) => {
            let wf_id = args.workflow_id.clone();
            let node = build_agent_node(args)?;
            (
                wf_id,
                PatchWorkflowRequest {
                    upsert_nodes: vec![node],
                    ..PatchWorkflowRequest::default()
                },
            )
        }
        WorkflowNodeCommand::SetProgram(args) => {
            let wf_id = args.workflow_id.clone();
            let node = build_program_node(args)?;
            (
                wf_id,
                PatchWorkflowRequest {
                    upsert_nodes: vec![node],
                    ..PatchWorkflowRequest::default()
                },
            )
        }
        WorkflowNodeCommand::Remove {
            workflow_id,
            node_id,
        } => {
            let node_id = require_non_empty(&node_id, "node id")?;
            (
                workflow_id,
                PatchWorkflowRequest {
                    remove_node_ids: vec![node_id],
                    ..PatchWorkflowRequest::default()
                },
            )
        }
    };

    let resp = global
        .authenticated_client()?
        .patch_workflow(&workflow_id, &patch)
        .await?;
    emit_ok(out, global.pretty, &resp)
}

async fn watch_workflow_run(
    client: &SchedulerClient,
    run_id: &str,
    after_seq: u64,
    out: &mut impl Write,
) -> Result<u8, CliError> {
    let resp = client.open_workflow_run_stream(run_id, after_seq).await?;
    let events = Box::pin(sse::sse_workflow_event_stream(Box::pin(
        resp.bytes_stream(),
    )));
    if let Some(exit_code) = write_workflow_watch_events(events, out).await? {
        return Ok(exit_code);
    }

    // Stream closed before a terminal event arrived (e.g. `after_seq` skipped past it).
    let detail = client.get_workflow_run(run_id).await?;
    match detail.run.status {
        WorkflowRunStatus::Completed => Ok(EXIT_OK),
        WorkflowRunStatus::Failed | WorkflowRunStatus::Cancelled => Ok(EXIT_WAIT_FAILED),
        WorkflowRunStatus::Pending | WorkflowRunStatus::Running => Err(CliError::WaitFailed {
            code: "stream_closed".to_string(),
            message: format!(
                "workflow run '{run_id}' event stream ended before reaching a terminal state"
            ),
        }),
    }
}

async fn write_workflow_watch_events<S>(
    mut events: S,
    out: &mut impl Write,
) -> Result<Option<u8>, CliError>
where
    S: Stream<Item = Result<WorkflowRunEvent, CliError>> + Unpin,
{
    while let Some(item) = events.next().await {
        let event = item?;
        write_json(out, &event, false)?;
        if sse::is_workflow_run_terminal(&event) {
            return Ok(Some(match &event.body {
                WorkflowRunEventBody::RunCompleted => EXIT_OK,
                WorkflowRunEventBody::RunFailed { .. }
                | WorkflowRunEventBody::RunCancelled { .. } => EXIT_WAIT_FAILED,
                _ => EXIT_OK,
            }));
        }
    }
    Ok(None)
}

// ---------------------------------------------------------------------------
// Boundary parsing & node construction helpers
// ---------------------------------------------------------------------------

fn emit_ok(out: &mut impl Write, pretty: bool, value: &impl Serialize) -> Result<u8, CliError> {
    write_json(out, value, pretty)?;
    Ok(EXIT_OK)
}

fn require_non_empty(raw: &str, label: &str) -> Result<String, CliError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(CliError::InvalidArgument(format!(
            "{label} must not be empty"
        )));
    }
    Ok(trimmed.to_string())
}

fn normalize_optional_non_empty(
    raw: Option<String>,
    flag: &str,
) -> Result<Option<String>, CliError> {
    match raw {
        None => Ok(None),
        Some(value) => require_non_empty(&value, flag).map(Some),
    }
}

fn load_workflow_input(path: &Path) -> Result<WorkflowInput, CliError> {
    let raw = read_text_or_stdin(path, "--file")?;
    serde_json::from_str(&raw)
        .map_err(|err| CliError::InvalidArgument(format!("invalid workflow JSON: {err}")))
}

fn build_edit_patch(args: WorkflowEditArgs) -> Result<PatchWorkflowRequest, CliError> {
    let has_flag_edit = args.name.is_some()
        || args.description.is_some()
        || !args.add_allowlist.is_empty()
        || !args.remove_allowlist.is_empty()
        || !args.remove_node.is_empty();
    if args.patch_file.is_none() && !has_flag_edit {
        return Err(CliError::InvalidArgument(
            "workflow edit requires at least one change flag or --patch-file".to_string(),
        ));
    }

    let mut patch = match args.patch_file.as_deref() {
        Some(path) => {
            let raw = read_text_or_stdin(path, "--patch-file")?;
            serde_json::from_str(&raw).map_err(|err| {
                CliError::InvalidArgument(format!("invalid workflow patch JSON: {err}"))
            })?
        }
        None => PatchWorkflowRequest::default(),
    };

    if let Some(name) = args.name {
        patch.name = Some(require_non_empty(&name, "--name")?);
    }
    if let Some(desc) = args.description {
        patch.description = Some(desc);
    }
    patch.add_literal_placeholders.extend(args.add_allowlist);
    patch
        .remove_literal_placeholders
        .extend(args.remove_allowlist);
    patch.remove_node_ids.extend(args.remove_node);
    Ok(patch)
}

fn build_agent_node(args: SetAgentNodeArgs) -> Result<WorkflowNode, CliError> {
    let id = require_non_empty(&args.common.id, "--id")?;
    let plugin_id = require_non_empty(&args.plugin, "--plugin")?;
    let prompt = match (args.prompt, args.prompt_file.as_deref()) {
        (Some(inline), None) => inline,
        (None, Some(path)) => read_text_or_stdin(path, "--prompt-file")?,
        (None, None) => {
            return Err(CliError::InvalidArgument(
                "workflow node set-agent requires --prompt or --prompt-file".to_string(),
            ));
        }
        (Some(_), Some(_)) => {
            return Err(CliError::InvalidArgument(
                "specify either --prompt or --prompt-file, not both".to_string(),
            ));
        }
    };
    let register_output_as =
        normalize_optional_non_empty(args.common.register_output, "--register-output")?;

    Ok(WorkflowNode {
        id,
        name: args.common.name.unwrap_or_default(),
        depends_on: args.common.dep,
        register_output_as,
        literal_placeholder_allowlist: args.common.allow_placeholder,
        kind: WorkflowNodeKind::Agent(AgentNodeSpec {
            plugin_id,
            cwd: args.cwd,
            prompt,
            blocks: None,
            options: parse_option_pairs(&args.option)?,
            permission_policy: args.permission_policy,
            env: parse_env_pairs(&args.env)?,
        }),
    })
}

fn build_program_node(args: SetProgramNodeArgs) -> Result<WorkflowNode, CliError> {
    let id = require_non_empty(&args.common.id, "--id")?;
    let command = require_non_empty(&args.command, "--command")?;
    let stdin = match (args.stdin, args.stdin_file.as_deref()) {
        (Some(inline), None) => Some(inline),
        (None, Some(path)) => Some(read_text_or_stdin(path, "--stdin-file")?),
        (None, None) => None,
        (Some(_), Some(_)) => {
            return Err(CliError::InvalidArgument(
                "specify either --stdin or --stdin-file, not both".to_string(),
            ));
        }
    };
    let register_output_as =
        normalize_optional_non_empty(args.common.register_output, "--register-output")?;

    Ok(WorkflowNode {
        id,
        name: args.common.name.unwrap_or_default(),
        depends_on: args.common.dep,
        register_output_as,
        literal_placeholder_allowlist: args.common.allow_placeholder,
        kind: WorkflowNodeKind::Program(ProgramNodeSpec {
            command,
            args: args.arg,
            cwd: args.cwd,
            stdin,
            env: parse_env_pairs(&args.env)?,
        }),
    })
}

#[cfg(test)]
mod tests {
    use std::process::ExitCode;

    use clap::Parser;
    use futures_util::stream;
    use serde_json::{Value, json};
    use tempfile::TempDir;

    use super::*;
    use crate::cli::EXIT_ERROR;
    use crate::cli::commands::{Cli, execute};

    #[test]
    fn parses_all_workflow_and_alias_subcommands() {
        for args in [
            vec!["eucli-as", "workflow", "create", "--file", "wf.json"],
            vec![
                "eucli-as", "wf", "create", "--file", "-", "--run", "--watch",
            ],
            vec![
                "eucli-as", "workflow", "replace", "wf-1", "--file", "wf.json",
            ],
            vec!["eucli-as", "workflow", "list"],
            vec!["eucli-as", "workflow", "get", "wf-1"],
            vec!["eucli-as", "workflow", "delete", "wf-1"],
            vec!["eucli-as", "workflow", "validate", "wf-1"],
            vec![
                "eucli-as",
                "workflow",
                "edit",
                "wf-1",
                "--name",
                "Renamed",
                "--description",
                "Updated desc",
                "--add-allowlist",
                "apple",
                "--remove-allowlist",
                "old",
                "--remove-node",
                "n3",
            ],
            vec![
                "eucli-as",
                "workflow",
                "node",
                "set-agent",
                "wf-1",
                "--id",
                "a1",
                "--plugin",
                "mock-p",
                "--cwd",
                ".",
                "--prompt",
                "Analyze {{report}}",
                "--name",
                "Analyzer",
                "--dep",
                "p1",
                "--register-output",
                "summary",
                "--allow-placeholder",
                "keep",
                "--permission-policy",
                "auto_approve",
                "--option",
                "model=gpt-5",
                "--env",
                "FOO=bar",
            ],
            vec![
                "eucli-as",
                "workflow",
                "node",
                "set-program",
                "wf-1",
                "--id",
                "p1",
                "--command",
                "powershell",
                "--cwd",
                ".",
                "--arg",
                "-NoProfile",
                "--arg",
                "-Command",
                "--arg",
                "echo hi",
                "--stdin",
                "input",
                "--env",
                "K=V",
                "--register-output",
                "report",
            ],
            vec!["eucli-as", "workflow", "node", "remove", "wf-1", "p1"],
            vec!["eucli-as", "workflow", "run", "wf-1", "--watch"],
            vec!["eucli-as", "workflow", "runs", "wf-1"],
            vec!["eucli-as", "workflow", "run-get", "run-1"],
            vec!["eucli-as", "workflow", "run-cancel", "run-1"],
            vec![
                "eucli-as",
                "workflow",
                "run-watch",
                "run-1",
                "--after-seq",
                "3",
            ],
        ] {
            Cli::try_parse_from(&args).unwrap_or_else(|e| panic!("failed for {args:?}: {e}"));
        }
    }

    #[test]
    fn validates_patch_files_and_node_builders() {
        let tmp = TempDir::new().unwrap();
        let patch_path = tmp.path().join("patch.json");
        std::fs::write(
            &patch_path,
            r#"{"name":"FromFile","add_literal_placeholders":["a"]}"#,
        )
        .unwrap();

        let patch = build_edit_patch(WorkflowEditArgs {
            workflow_id: "wf-1".into(),
            name: Some("OverrideName".into()),
            description: Some("Desc".into()),
            add_allowlist: vec!["b".into()],
            remove_allowlist: vec!["c".into()],
            remove_node: vec!["old".into()],
            patch_file: Some(patch_path),
        })
        .unwrap();
        assert_eq!(patch.name.as_deref(), Some("OverrideName"));
        assert_eq!(patch.description.as_deref(), Some("Desc"));
        assert_eq!(patch.add_literal_placeholders, vec!["a", "b"]);
        assert_eq!(patch.remove_literal_placeholders, vec!["c"]);
        assert_eq!(patch.remove_node_ids, vec!["old"]);

        let empty_err = build_edit_patch(WorkflowEditArgs {
            workflow_id: "wf-1".into(),
            name: None,
            description: None,
            add_allowlist: Vec::new(),
            remove_allowlist: Vec::new(),
            remove_node: Vec::new(),
            patch_file: None,
        });
        assert!(matches!(empty_err, Err(CliError::InvalidArgument(_))));
    }

    #[tokio::test]
    async fn watch_writer_maps_completed_and_failed_exit_codes() {
        let ev = |seq: u64, body: WorkflowRunEventBody| WorkflowRunEvent {
            v: 1,
            seq,
            ts: "2026-12-29T00:00:00Z".into(),
            run_id: "run-1".into(),
            workflow_id: "wf-1".into(),
            body,
        };

        let mut out = Vec::new();
        let code = write_workflow_watch_events(
            stream::iter(vec![
                Ok(ev(1, WorkflowRunEventBody::RunStarted { total_nodes: 1 })),
                Ok(ev(2, WorkflowRunEventBody::RunCompleted)),
            ]),
            &mut out,
        )
        .await
        .unwrap();
        assert_eq!(code, Some(EXIT_OK));
        let lines: Vec<&str> = std::str::from_utf8(&out).unwrap().lines().collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(
            serde_json::from_str::<Value>(lines[1]).unwrap()["type"],
            json!("workflow.run.completed")
        );

        let mut failed_out = Vec::new();
        let fail_code = write_workflow_watch_events(
            stream::iter(vec![Ok(ev(
                1,
                WorkflowRunEventBody::RunFailed {
                    error: "node failed".into(),
                },
            ))]),
            &mut failed_out,
        )
        .await
        .unwrap();
        assert_eq!(fail_code, Some(EXIT_WAIT_FAILED));
    }

    #[tokio::test]
    async fn invalid_workflow_inputs_fail_before_network() {
        for args in [
            vec!["eucli-as", "workflow", "edit", "wf-1"],
            vec![
                "eucli-as",
                "workflow",
                "node",
                "set-agent",
                "wf-1",
                "--id",
                "a1",
                "--plugin",
                "mock-p",
                "--cwd",
                ".",
            ],
            vec![
                "eucli-as",
                "workflow",
                "node",
                "set-program",
                "wf-1",
                "--id",
                "p1",
                "--command",
                "   ",
                "--cwd",
                ".",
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
