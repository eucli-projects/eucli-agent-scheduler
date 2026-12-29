mod engine;
mod model;
mod node_exec;
mod placeholder;
mod process_tree;
mod program_runner;
mod validator;

pub use engine::{WorkflowEngine, WorkflowError, WorkflowRunSubscription};
pub use model::{
    AgentNodeSpec, PatchError, PatchWorkflowRequest, ProgramNodeSpec, WORKFLOW_EVENT_VERSION,
    WorkflowDefinition, WorkflowInput, WorkflowNode, WorkflowNodeKind, WorkflowNodeRunRecord,
    WorkflowNodeStatus, WorkflowRunDetail, WorkflowRunEvent, WorkflowRunEventBody,
    WorkflowRunRecord, WorkflowRunStatus,
};
pub use placeholder::{
    PlaceholderOccurrence, normalize_allowlist_entry, render_single_pass, scan_placeholders,
    validate_placeholder_name,
};
pub use program_runner::{
    OutputChunkCallback, ProgramOutcome, ProgramRunRequest, run_program_node,
};
pub use validator::{
    WorkflowValidationError, WorkflowValidationReport, validate_workflow_for_run,
    validate_workflow_static,
};
