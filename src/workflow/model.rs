use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::path::PathBuf;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::event::{PermissionPolicy, PromptInputBlock};

use super::placeholder::normalize_allowlist_entry;

pub const WORKFLOW_EVENT_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkflowDefinition {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_key_id: Option<String>,
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub literal_placeholder_allowlist: Vec<String>,
    pub nodes: Vec<WorkflowNode>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkflowInput {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub literal_placeholder_allowlist: Vec<String>,
    #[serde(default)]
    pub nodes: Vec<WorkflowNode>,
}

/// Incremental edit payload for `PATCH /v1/workflows/{id}`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PatchWorkflowRequest {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub literal_placeholder_allowlist: Option<Vec<String>>,
    #[serde(default)]
    pub add_literal_placeholders: Vec<String>,
    #[serde(default)]
    pub remove_literal_placeholders: Vec<String>,
    #[serde(default)]
    pub add_nodes: Vec<WorkflowNode>,
    #[serde(default)]
    pub update_nodes: Vec<WorkflowNode>,
    #[serde(default)]
    pub upsert_nodes: Vec<WorkflowNode>,
    #[serde(default)]
    pub remove_node_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PatchError {
    InvalidInput(String),
    NodeAlreadyExists(String),
    NodeNotFound(String),
}

impl fmt::Display for PatchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidInput(msg) => f.write_str(msg),
            Self::NodeAlreadyExists(id) => write!(f, "workflow node '{id}' already exists"),
            Self::NodeNotFound(id) => write!(f, "workflow node '{id}' not found"),
        }
    }
}

impl WorkflowDefinition {
    pub fn apply_patch(&self, patch: PatchWorkflowRequest) -> Result<Self, PatchError> {
        let mut next = self.clone();

        if let Some(raw_name) = patch.name {
            let trimmed = raw_name.trim();
            if trimmed.is_empty() {
                return Err(PatchError::InvalidInput(
                    "workflow name must not be empty".to_string(),
                ));
            }
            next.name = trimmed.to_string();
        }
        if let Some(desc) = patch.description {
            next.description = desc;
        }

        apply_allowlist_patch(
            &mut next.literal_placeholder_allowlist,
            patch.literal_placeholder_allowlist,
            &patch.add_literal_placeholders,
            &patch.remove_literal_placeholders,
        )?;

        apply_node_patches(
            &mut next.nodes,
            patch.add_nodes,
            patch.update_nodes,
            patch.upsert_nodes,
            &patch.remove_node_ids,
        )?;

        Ok(next)
    }
}

fn apply_allowlist_patch(
    current: &mut Vec<String>,
    replace: Option<Vec<String>>,
    add: &[String],
    remove: &[String],
) -> Result<(), PatchError> {
    if let Some(replacement) = replace {
        *current = replacement;
    }
    for raw in add {
        let token = normalize_allowlist_entry(raw).map_err(PatchError::InvalidInput)?;
        let already = current
            .iter()
            .filter_map(|item| normalize_allowlist_entry(item).ok())
            .any(|item| item == token);
        if !already {
            current.push(token);
        }
    }
    if !remove.is_empty() {
        let mut to_remove = HashSet::with_capacity(remove.len());
        for raw in remove {
            let token = normalize_allowlist_entry(raw).map_err(PatchError::InvalidInput)?;
            to_remove.insert(token);
        }
        current.retain(|item| {
            normalize_allowlist_entry(item)
                .map(|norm| !to_remove.contains(&norm))
                .unwrap_or(true)
        });
    }
    Ok(())
}

fn apply_node_patches(
    nodes: &mut Vec<WorkflowNode>,
    add_nodes: Vec<WorkflowNode>,
    update_nodes: Vec<WorkflowNode>,
    upsert_nodes: Vec<WorkflowNode>,
    remove_node_ids: &[String],
) -> Result<(), PatchError> {
    for node in add_nodes {
        let id = require_non_empty_node_id(&node.id)?;
        if nodes.iter().any(|existing| existing.id.trim() == id) {
            return Err(PatchError::NodeAlreadyExists(id.to_string()));
        }
        nodes.push(node);
    }

    for node in update_nodes {
        let id = require_non_empty_node_id(&node.id)?;
        let Some(slot) = nodes.iter_mut().find(|existing| existing.id.trim() == id) else {
            return Err(PatchError::NodeNotFound(id.to_string()));
        };
        *slot = node;
    }

    for node in upsert_nodes {
        let id = require_non_empty_node_id(&node.id)?;
        if let Some(slot) = nodes.iter_mut().find(|existing| existing.id.trim() == id) {
            *slot = node;
        } else {
            nodes.push(node);
        }
    }

    for raw_id in remove_node_ids {
        let id = require_non_empty_node_id(raw_id)?;
        let before = nodes.len();
        nodes.retain(|existing| existing.id.trim() != id);
        if nodes.len() == before {
            return Err(PatchError::NodeNotFound(id.to_string()));
        }
    }

    Ok(())
}

fn require_non_empty_node_id(raw: &str) -> Result<&str, PatchError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(PatchError::InvalidInput(
            "node id must not be empty".to_string(),
        ));
    }
    Ok(trimmed)
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkflowNode {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub depends_on: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub register_output_as: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub literal_placeholder_allowlist: Vec<String>,
    #[serde(flatten)]
    pub kind: WorkflowNodeKind,
}

impl WorkflowNode {
    pub fn display_name(&self) -> &str {
        if self.name.trim().is_empty() {
            &self.id
        } else {
            &self.name
        }
    }

    pub fn kind_str(&self) -> &'static str {
        match self.kind {
            WorkflowNodeKind::Agent(_) => "agent",
            WorkflowNodeKind::Program(_) => "program",
        }
    }

    pub fn cwd(&self) -> &PathBuf {
        match &self.kind {
            WorkflowNodeKind::Agent(spec) => &spec.cwd,
            WorkflowNodeKind::Program(spec) => &spec.cwd,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WorkflowNodeKind {
    Agent(AgentNodeSpec),
    Program(ProgramNodeSpec),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentNodeSpec {
    #[serde(alias = "agent")]
    pub plugin_id: String,
    pub cwd: PathBuf,
    #[serde(default)]
    pub prompt: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocks: Option<Vec<PromptInputBlock>>,
    #[serde(default)]
    pub options: BTreeMap<String, Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_policy: Option<PermissionPolicy>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

impl AgentNodeSpec {
    pub fn has_image_blocks(&self) -> bool {
        self.blocks.as_ref().is_some_and(|items| {
            items.iter().any(|block| {
                matches!(
                    block,
                    PromptInputBlock::Image { .. } | PromptInputBlock::ImageAttachment { .. }
                )
            })
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProgramNodeSpec {
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    pub cwd: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stdin: Option<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkflowRunStatus {
    Pending,
    Running,
    Completed,
    Failed,
    Cancelled,
}

impl WorkflowRunStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Cancelled)
    }
}

impl fmt::Display for WorkflowRunStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for WorkflowRunStatus {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "pending" => Ok(Self::Pending),
            "running" => Ok(Self::Running),
            "completed" => Ok(Self::Completed),
            "failed" => Ok(Self::Failed),
            "cancelled" => Ok(Self::Cancelled),
            other => Err(format!("unknown workflow run status '{other}'")),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkflowNodeStatus {
    Pending,
    Running,
    WaitingPermission,
    WaitingInput,
    Completed,
    Failed,
    Cancelled,
    Skipped,
}

impl WorkflowNodeStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Running => "running",
            Self::WaitingPermission => "waiting_permission",
            Self::WaitingInput => "waiting_input",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::Skipped => "skipped",
        }
    }

    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Completed | Self::Failed | Self::Cancelled | Self::Skipped
        )
    }
}

impl fmt::Display for WorkflowNodeStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for WorkflowNodeStatus {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "pending" => Ok(Self::Pending),
            "running" => Ok(Self::Running),
            "waiting_permission" => Ok(Self::WaitingPermission),
            "waiting_input" => Ok(Self::WaitingInput),
            "completed" => Ok(Self::Completed),
            "failed" => Ok(Self::Failed),
            "cancelled" => Ok(Self::Cancelled),
            "skipped" => Ok(Self::Skipped),
            other => Err(format!("unknown workflow node status '{other}'")),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkflowRunRecord {
    pub id: String,
    pub workflow_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_key_id: Option<String>,
    pub status: WorkflowRunStatus,
    #[serde(default)]
    pub placeholders: BTreeMap<String, String>,
    pub last_seq: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub created_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<String>,
    pub updated_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowNodeRunRecord {
    pub run_id: String,
    pub node_id: String,
    pub node_name: String,
    pub node_kind: String,
    pub status: WorkflowNodeStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stderr_text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub registered_placeholder: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<String>,
    pub updated_at: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkflowRunDetail {
    pub run: WorkflowRunRecord,
    pub nodes: Vec<WorkflowNodeRunRecord>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkflowRunEvent {
    pub v: u32,
    pub seq: u64,
    pub ts: String,
    pub run_id: String,
    pub workflow_id: String,
    #[serde(flatten)]
    pub body: WorkflowRunEventBody,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum WorkflowRunEventBody {
    #[serde(rename = "workflow.run.started")]
    RunStarted { total_nodes: usize },
    #[serde(rename = "workflow.run.completed")]
    RunCompleted,
    #[serde(rename = "workflow.run.failed")]
    RunFailed { error: String },
    #[serde(rename = "workflow.run.cancelled")]
    RunCancelled { reason: String },
    #[serde(rename = "workflow.node.started")]
    NodeStarted {
        node_id: String,
        node_kind: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
    },
    #[serde(rename = "workflow.node.status_changed")]
    NodeStatusChanged {
        node_id: String,
        status: WorkflowNodeStatus,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
    },
    #[serde(rename = "workflow.node.waiting_permission")]
    NodeWaitingPermission {
        node_id: String,
        session_id: String,
        request_id: String,
        title: String,
    },
    #[serde(rename = "workflow.node.waiting_input")]
    NodeWaitingInput {
        node_id: String,
        session_id: String,
        request_id: String,
        title: String,
    },
    #[serde(rename = "workflow.node.output")]
    NodeOutput {
        node_id: String,
        stream: String,
        chunk: String,
    },
    #[serde(rename = "workflow.node.completed")]
    NodeCompleted {
        node_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        exit_code: Option<i32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        registered_placeholder: Option<String>,
    },
    #[serde(rename = "workflow.node.failed")]
    NodeFailed {
        node_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        exit_code: Option<i32>,
        error: String,
    },
    #[serde(rename = "workflow.node.cancelled")]
    NodeCancelled {
        node_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
    },
    #[serde(rename = "workflow.node.skipped")]
    NodeSkipped { node_id: String, reason: String },
}

impl WorkflowRunEventBody {
    pub fn event_type(&self) -> &'static str {
        match self {
            Self::RunStarted { .. } => "workflow.run.started",
            Self::RunCompleted => "workflow.run.completed",
            Self::RunFailed { .. } => "workflow.run.failed",
            Self::RunCancelled { .. } => "workflow.run.cancelled",
            Self::NodeStarted { .. } => "workflow.node.started",
            Self::NodeStatusChanged { .. } => "workflow.node.status_changed",
            Self::NodeWaitingPermission { .. } => "workflow.node.waiting_permission",
            Self::NodeWaitingInput { .. } => "workflow.node.waiting_input",
            Self::NodeOutput { .. } => "workflow.node.output",
            Self::NodeCompleted { .. } => "workflow.node.completed",
            Self::NodeFailed { .. } => "workflow.node.failed",
            Self::NodeCancelled { .. } => "workflow.node.cancelled",
            Self::NodeSkipped { .. } => "workflow.node.skipped",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_program_node(id: &str, cmd: &str) -> WorkflowNode {
        WorkflowNode {
            id: id.into(),
            name: id.into(),
            depends_on: Vec::new(),
            register_output_as: None,
            literal_placeholder_allowlist: Vec::new(),
            kind: WorkflowNodeKind::Program(ProgramNodeSpec {
                command: cmd.into(),
                args: Vec::new(),
                cwd: PathBuf::from("."),
                stdin: None,
                env: BTreeMap::new(),
            }),
        }
    }

    #[test]
    fn patch_workflow_edits_metadata_allowlist_and_nodes_atomically() {
        let wf = WorkflowDefinition {
            id: "wf-1".into(),
            owner_key_id: None,
            name: "Initial".into(),
            description: "Desc".into(),
            literal_placeholder_allowlist: vec!["keep_old".into()],
            nodes: vec![sample_program_node("n1", "echo")],
            created_at: "2026-12-29T00:00:00.000Z".into(),
            updated_at: "2026-12-29T00:00:00.000Z".into(),
        };

        let patched = wf
            .apply_patch(PatchWorkflowRequest {
                name: Some("Updated".into()),
                description: Some("New desc".into()),
                add_literal_placeholders: vec!["{{extra}}".into(), "keep_old".into()],
                remove_literal_placeholders: vec!["keep_old".into()],
                add_nodes: vec![sample_program_node("n2", "true")],
                update_nodes: vec![sample_program_node("n1", "printf")],
                upsert_nodes: vec![sample_program_node("n3", "date")],
                remove_node_ids: vec!["n2".into()],
                ..PatchWorkflowRequest::default()
            })
            .unwrap();

        assert_eq!(patched.name, "Updated");
        assert_eq!(patched.description, "New desc");
        assert_eq!(patched.literal_placeholder_allowlist, vec!["extra"]);
        let ids: Vec<&str> = patched.nodes.iter().map(|n| n.id.as_str()).collect();
        assert_eq!(ids, vec!["n1", "n3"]);

        assert!(matches!(
            wf.apply_patch(PatchWorkflowRequest {
                add_nodes: vec![sample_program_node("n1", "dup")],
                ..PatchWorkflowRequest::default()
            }),
            Err(PatchError::NodeAlreadyExists(_))
        ));
        assert!(matches!(
            wf.apply_patch(PatchWorkflowRequest {
                remove_node_ids: vec!["missing".into()],
                ..PatchWorkflowRequest::default()
            }),
            Err(PatchError::NodeNotFound(_))
        ));
    }
}
