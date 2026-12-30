//! Topic-oriented `eucli-as guide [TOPIC]` documentation system.
//!
//! Keeps `--help` concise for quick flag lookup while offering structured
//! architectural guides on demand (human-readable text by default, `--json`
//! for programmatic consumption).

use std::io::Write;

use clap::Args;
use serde::Serialize;

use super::{CliError, EXIT_OK, write_json};

#[derive(Debug, Args)]
pub struct GuideArgs {
    /// Optional topic name (omit to list all available topics).
    #[arg(value_name = "TOPIC")]
    pub topic: Option<String>,
    /// Emit structured JSON instead of human-readable Markdown text.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Clone, Copy)]
struct GuideTopic {
    id: &'static str,
    aliases: &'static [&'static str],
    summary: &'static str,
    body: &'static str,
}

#[derive(Serialize)]
struct GuideIndexJson<'a> {
    topics: Vec<GuideTopicSummaryJson<'a>>,
}

#[derive(Serialize)]
struct GuideTopicSummaryJson<'a> {
    topic: &'a str,
    summary: &'a str,
}

#[derive(Serialize)]
struct GuideDetailJson<'a> {
    topic: &'a str,
    summary: &'a str,
    content: &'a str,
}

const TOPICS: &[GuideTopic] = &[
    GuideTopic {
        id: "overview",
        aliases: &["intro", "start"],
        summary: "Architecture, explicit connection precedence, JSON/NDJSON contract, and exit codes",
        body: "\
# eucli-as Overview

`eucli-as` is a standalone thin CLI client for `eucli-agent-scheduler`.
It never scans local server files and never spawns the server in the background.

## Connection & Auth Precedence
1. Global flags: `--server <URL>` / `--key <KEY>`
2. Environment variables: `EUCLI_AS_SERVER` / `EUCLI_AS_KEY`
3. Local config (`--config` / `EUCLI_AS_CONFIG`):
   `eucli-as client set server http://127.0.0.1:9380`
   `eucli-as client set key <API_KEY>`

## Output & Exit Codes
- REST commands emit exactly one JSON document on stdout.
- Streaming commands (`session watch`, `workflow run --watch`, `workflow create --watch`,
  `workflow run-watch`) emit compact NDJSON lines on stdout.
- All errors emit structured JSON on stderr (`status`, `code`, `reason`, plus `http_status`
  and `errors` when returned by the server).
- Exit codes: `0` success, `1` argument/config/transport/server error,
  `2` awaited turn or workflow run failed/cancelled/timed out.
",
    },
    GuideTopic {
        id: "key",
        aliases: &["keys", "auth", "rbac"],
        summary: "Multi-key RBAC scopes, plugin allowlists, resource ownership, and revocation",
        body: "\
# Multi-Key RBAC (`eucli-as key`)

The master key in `<data_dir>/service-profile.json` holds unrestricted permissions.
Additional client keys are stored as SHA-256 hashes in SQLite and scoped via:

- `own_sessions`: create and access only sessions/workflows owned by this key (default)
- `all_sessions`: inspect and operate across all owners' sessions and workflows
- `manage_plugins`: install, update, configure, enable, disable, or remove plugins
- `manage_keys`: issue, list, inspect, and revoke client API keys

Optional `--allow-plugin <ID>` restricts which plugins a key may use in sessions
and workflow Agent nodes (omit to allow all installed plugins).

## Common Commands
  eucli-as key create --name ci-bot --scope own_sessions --allow-plugin mock-agent
  eucli-as key list
  eucli-as key get <KEY_ID>
  eucli-as key revoke <KEY_ID>

Plaintext keys (`eas_...`) are shown exactly once at creation time.
Revoked keys fail immediately with HTTP 401 (`unauthorized`).
",
    },
    GuideTopic {
        id: "workflow",
        aliases: &["workflows", "wf", "dag"],
        summary: "Declarative JSON DAG workflows, Agent/Program nodes, {{placeholders}}, direct CLI editing, and SSE watch",
        body: "\
# Declarative JSON Workflows (`eucli-as workflow` / `eucli-as wf`)

Workflows are directed acyclic graphs (DAGs) of `agent` and `program` nodes with
uncapped parallel fan-out for ready nodes and strict pre-flight validation.

## Placeholders (`{{name}}`) & Allowlist
- Opt-in registration: a node's output is exported only when it sets `register_output_as`.
- Both Chinese and English names are supported (e.g. `{{审查报告}}`, `{{build_log}}`).
- Single-pass, non-recursive, verbatim substitution; referencing nodes must strictly
  depend on the registering node (direct or transitive ancestor).
- Unregistered or malformed `{{...}}` tokens fail validation and execution by default.
  To keep literal braces, register tokens in workflow-level or node-level
  `literal_placeholder_allowlist` (`--add-allowlist` / `--allow-placeholder`).

## Importing, Editing & Running
  eucli-as wf create --file pipeline.json                  # import JSON (`-` reads stdin)
  eucli-as wf create --file pipeline.json --watch          # import, run, stream NDJSON
  eucli-as wf validate <WF_ID>                             # full pre-flight check
  eucli-as wf edit <WF_ID> --name 'New Name' --add-allowlist literal_tok
  eucli-as wf node set-agent <WF_ID> --id n1 --plugin p1 --cwd . --prompt 'Go' --register-output 报告
  eucli-as wf node set-program <WF_ID> --id n2 --command sh --cwd . --dep n1 --arg -c --arg 'echo {{报告}}'
  eucli-as wf node remove <WF_ID> n2
  eucli-as wf run <WF_ID> --watch                          # start and stream NDJSON until terminal
  eucli-as wf runs <WF_ID> / run-get <RUN_ID> / run-cancel <RUN_ID> / run-watch <RUN_ID>

Validation failures on `workflow run` exit with code `1` and emit the server's
structured `errors` array on stderr.
",
    },
    GuideTopic {
        id: "plugin",
        aliases: &["plugins", "store"],
        summary: "Plugin installation, offline ZIP import, store catalog, config overrides, and lifecycle",
        body: "\
# Plugins & Static Store (`eucli-as plugin`, `eucli-as store`)

The scheduler stays agent-agnostic by running external standalone plugin binaries.

## Common Commands
  eucli-as store list
  eucli-as plugin list
  eucli-as plugin show <PLUGIN_ID> --probe-options --cwd .
  eucli-as plugin import ./my-plugin.zip
  eucli-as plugin install <PLUGIN_ID> [--version 0.2.0]
  eucli-as plugin update <PLUGIN_ID>
  eucli-as plugin config <PLUGIN_ID> --json '{\"key\":\"value\"}'
  eucli-as plugin enable <PLUGIN_ID> / disable <PLUGIN_ID>
  eucli-as plugin remove <PLUGIN_ID> [--purge-data]
",
    },
    GuideTopic {
        id: "session",
        aliases: &["sessions", "permission", "elicitation"],
        summary: "Interactive agent sessions, multimodal prompts, steering, permissions, elicitations, and SSE watch",
        body: "\
# Sessions & Human-in-the-Loop Controls (`eucli-as session`)

## Common Commands
  eucli-as session new --plugin <PLUGIN_ID> --cwd . --permission-policy auto_approve_reads
  eucli-as session update <SID> --option model=gpt-5 --permission-policy auto_approve
  eucli-as session prompt <SID> 'Inspect this repo' --wait --timeout 300
  eucli-as session steer <SID> 'Focus on src/api'
  eucli-as session watch <SID> --until-idle --stop-on-wait
  eucli-as permission approve <SID> <REQ_ID> / deny <SID> <REQ_ID>
  eucli-as elicitation submit <SID> <REQ_ID> --field env=prod
  eucli-as session resume <SID> / stop <SID> [--purge]
",
    },
];

pub(crate) fn run_guide(
    args: GuideArgs,
    pretty: bool,
    out: &mut impl Write,
) -> Result<u8, CliError> {
    let Some(raw_topic) = args.topic else {
        return emit_index(args.json, pretty, out);
    };
    let Some(topic) = find_topic(&raw_topic) else {
        let valid: Vec<&str> = TOPICS.iter().map(|t| t.id).collect();
        return Err(CliError::InvalidArgument(format!(
            "unknown guide topic '{}'; available topics: {}",
            raw_topic.trim(),
            valid.join(", ")
        )));
    };
    emit_topic(topic, args.json, pretty, out)
}

fn find_topic(raw: &str) -> Option<&'static GuideTopic> {
    let needle = raw.trim().to_ascii_lowercase();
    TOPICS
        .iter()
        .find(|t| t.id == needle || t.aliases.iter().any(|alias| *alias == needle))
}

fn emit_index(as_json: bool, pretty: bool, out: &mut impl Write) -> Result<u8, CliError> {
    if as_json {
        let payload = GuideIndexJson {
            topics: TOPICS
                .iter()
                .map(|t| GuideTopicSummaryJson {
                    topic: t.id,
                    summary: t.summary,
                })
                .collect(),
        };
        write_json(out, &payload, pretty)?;
        return Ok(EXIT_OK);
    }

    writeln!(out, "eucli-as Guide Topics\n")?;
    for topic in TOPICS {
        writeln!(out, "  {:<10} {}", topic.id, topic.summary)?;
    }
    writeln!(out, "\nRun `eucli-as guide <topic>` to read a topic.")?;
    out.flush()?;
    Ok(EXIT_OK)
}

fn emit_topic(
    topic: &GuideTopic,
    as_json: bool,
    pretty: bool,
    out: &mut impl Write,
) -> Result<u8, CliError> {
    if as_json {
        let payload = GuideDetailJson {
            topic: topic.id,
            summary: topic.summary,
            content: topic.body,
        };
        write_json(out, &payload, pretty)?;
        return Ok(EXIT_OK);
    }

    out.write_all(topic.body.as_bytes())?;
    out.flush()?;
    Ok(EXIT_OK)
}

#[cfg(test)]
mod tests {
    use std::process::ExitCode;

    use serde_json::Value;

    use crate::cli::EXIT_ERROR;
    use crate::cli::commands::execute;

    #[tokio::test]
    async fn guide_lists_topics_renders_key_and_workflow_and_rejects_unknown() {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = execute(["eucli-as", "guide"], &mut out, &mut err).await;
        assert_eq!(code, ExitCode::SUCCESS);
        assert!(err.is_empty());
        let index = String::from_utf8(out).unwrap();
        assert!(index.contains("key"));
        assert!(index.contains("workflow"));

        for (topic, needle) in [
            ("key", "own_sessions"),
            ("wf", "register_output_as"),
            ("workflow", "literal_placeholder_allowlist"),
        ] {
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let code = execute(["eucli-as", "guide", topic], &mut out, &mut err).await;
            assert_eq!(code, ExitCode::SUCCESS);
            assert!(err.is_empty());
            assert!(String::from_utf8(out).unwrap().contains(needle));
        }

        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = execute(
            ["eucli-as", "guide", "--json", "workflow"],
            &mut out,
            &mut err,
        )
        .await;
        assert_eq!(code, ExitCode::SUCCESS);
        let parsed: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(parsed["topic"], "workflow");

        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = execute(["eucli-as", "guide", "nonexistent"], &mut out, &mut err).await;
        assert_eq!(code, ExitCode::from(EXIT_ERROR));
        assert!(out.is_empty());
        let err_json: Value = serde_json::from_slice(&err).unwrap();
        assert_eq!(err_json["code"], "invalid_argument");
    }
}
