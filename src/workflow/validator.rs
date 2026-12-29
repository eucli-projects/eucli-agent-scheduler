use std::collections::{HashMap, HashSet, VecDeque};

use serde::{Deserialize, Serialize};

use crate::auth::CallerIdentity;
use crate::event::PromptInputBlock;
use crate::plugin::host::{PluginHealth, PluginHost};

use super::model::{
    AgentNodeSpec, ProgramNodeSpec, WorkflowDefinition, WorkflowNode, WorkflowNodeKind,
};
use super::placeholder::{
    PlaceholderOccurrence, normalize_allowlist_entry, scan_placeholders, validate_placeholder_name,
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowValidationError {
    pub code: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub field: Option<String>,
    pub message: String,
}

impl WorkflowValidationError {
    pub fn new(
        code: impl Into<String>,
        node_id: Option<String>,
        field: Option<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            code: code.into(),
            node_id,
            field,
            message: message.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowValidationReport {
    pub valid: bool,
    #[serde(default)]
    pub errors: Vec<WorkflowValidationError>,
}

impl WorkflowValidationReport {
    pub fn from_errors(errors: Vec<WorkflowValidationError>) -> Self {
        Self {
            valid: errors.is_empty(),
            errors,
        }
    }

    pub fn has_plugin_forbidden(&self) -> bool {
        self.errors.iter().any(|err| err.code == "plugin_forbidden")
    }
}

/// Validates all static graph, placeholder, and node input invariants.
/// Collects every violation in a single pass instead of stopping at the first error.
pub fn validate_workflow_static(workflow: &WorkflowDefinition) -> Vec<WorkflowValidationError> {
    let mut errors = Vec::new();
    let wf_allowlist = collect_allowlist(
        &workflow.literal_placeholder_allowlist,
        None,
        "literal_placeholder_allowlist",
        &mut errors,
    );

    if workflow.nodes.is_empty() {
        errors.push(WorkflowValidationError::new(
            "empty_workflow",
            None,
            Some("nodes".into()),
            "workflow must contain at least one node",
        ));
        return errors;
    }

    let node_index = collect_unique_nodes(&workflow.nodes, &mut errors);
    validate_dependencies_and_cycles(&workflow.nodes, &node_index, &mut errors);
    let placeholder_owners = collect_placeholder_owners(&workflow.nodes, &mut errors);
    let ancestors = compute_strict_ancestors(&workflow.nodes, &node_index);

    for node in &workflow.nodes {
        let mut effective_allowlist = wf_allowlist.clone();
        let node_allowlist = collect_allowlist(
            &node.literal_placeholder_allowlist,
            Some(node.id.clone()),
            "literal_placeholder_allowlist",
            &mut errors,
        );
        effective_allowlist.extend(node_allowlist);

        let node_ancestors = ancestors.get(node.id.trim());
        validate_node_inputs_and_placeholders(
            node,
            &effective_allowlist,
            &placeholder_owners,
            node_ancestors,
            &mut errors,
        );
    }

    errors
}

/// Runs full pre-flight validation (static graph + placeholders + inputs + cwd + plugin
/// availability + caller `allowed_plugins` + multimodal image capability).
pub fn validate_workflow_for_run(
    workflow: &WorkflowDefinition,
    plugin_host: &PluginHost,
    caller: &CallerIdentity,
) -> WorkflowValidationReport {
    let mut errors = validate_workflow_static(workflow);
    for node in &workflow.nodes {
        validate_node_runtime_preflight(node, plugin_host, caller, &mut errors);
    }
    WorkflowValidationReport::from_errors(errors)
}

fn collect_allowlist(
    raw_entries: &[String],
    node_id: Option<String>,
    field: &str,
    errors: &mut Vec<WorkflowValidationError>,
) -> HashSet<String> {
    let mut out = HashSet::with_capacity(raw_entries.len());
    for entry in raw_entries {
        match normalize_allowlist_entry(entry) {
            Ok(norm) => {
                out.insert(norm);
            }
            Err(msg) => errors.push(WorkflowValidationError::new(
                "invalid_allowlist_entry",
                node_id.clone(),
                Some(field.into()),
                msg,
            )),
        }
    }
    out
}

fn collect_unique_nodes<'a>(
    nodes: &'a [WorkflowNode],
    errors: &mut Vec<WorkflowValidationError>,
) -> HashMap<&'a str, &'a WorkflowNode> {
    let mut map = HashMap::with_capacity(nodes.len());
    for node in nodes {
        let id = node.id.trim();
        if id.is_empty() {
            errors.push(WorkflowValidationError::new(
                "empty_node_id",
                None,
                Some("id".into()),
                "workflow node id must not be empty",
            ));
            continue;
        }
        if map.insert(id, node).is_some() {
            errors.push(WorkflowValidationError::new(
                "duplicate_node_id",
                Some(id.to_string()),
                Some("id".into()),
                format!("duplicate workflow node id '{id}'"),
            ));
        }
    }
    map
}

fn validate_dependencies_and_cycles(
    nodes: &[WorkflowNode],
    node_index: &HashMap<&str, &WorkflowNode>,
    errors: &mut Vec<WorkflowValidationError>,
) {
    let mut in_degree: HashMap<&str, usize> = node_index.keys().map(|&id| (id, 0usize)).collect();
    let mut dependents: HashMap<&str, Vec<&str>> = HashMap::with_capacity(node_index.len());

    for node in nodes {
        let id = node.id.trim();
        if id.is_empty() || !node_index.contains_key(id) {
            continue;
        }
        let mut seen_deps = HashSet::new();
        for dep_raw in &node.depends_on {
            let dep = dep_raw.trim();
            if dep == id {
                errors.push(WorkflowValidationError::new(
                    "self_dependency",
                    Some(id.to_string()),
                    Some("depends_on".into()),
                    format!("node '{id}' cannot depend on itself"),
                ));
                continue;
            }
            if !node_index.contains_key(dep) {
                errors.push(WorkflowValidationError::new(
                    "unknown_dependency",
                    Some(id.to_string()),
                    Some("depends_on".into()),
                    format!("node '{id}' depends on unknown node '{dep_raw}'"),
                ));
                continue;
            }
            if seen_deps.insert(dep) {
                dependents.entry(dep).or_default().push(id);
                if let Some(deg) = in_degree.get_mut(id) {
                    *deg += 1;
                }
            }
        }
    }

    let mut queue: VecDeque<&str> = in_degree
        .iter()
        .filter_map(|(&id, &deg)| (deg == 0).then_some(id))
        .collect();
    let mut visited = 0usize;

    while let Some(curr) = queue.pop_front() {
        visited += 1;
        if let Some(children) = dependents.get(curr) {
            for &child in children {
                if let Some(deg) = in_degree.get_mut(child) {
                    *deg -= 1;
                    if *deg == 0 {
                        queue.push_back(child);
                    }
                }
            }
        }
    }

    if visited < node_index.len() {
        let mut stuck: Vec<&str> = in_degree
            .into_iter()
            .filter_map(|(id, deg)| (deg > 0).then_some(id))
            .collect();
        stuck.sort_unstable();
        errors.push(WorkflowValidationError::new(
            "cycle_detected",
            None,
            Some("depends_on".into()),
            format!(
                "workflow graph contains a cycle involving nodes: {}",
                stuck.join(", ")
            ),
        ));
    }
}

fn collect_placeholder_owners(
    nodes: &[WorkflowNode],
    errors: &mut Vec<WorkflowValidationError>,
) -> HashMap<String, String> {
    let mut owners = HashMap::new();
    for node in nodes {
        let Some(raw_name) = node.register_output_as.as_deref() else {
            continue;
        };
        let node_id = node.id.trim().to_string();
        match validate_placeholder_name(raw_name) {
            Ok(name) => {
                if let Some(existing_owner) = owners.get(&name) {
                    errors.push(WorkflowValidationError::new(
                        "duplicate_placeholder",
                        Some(node_id.clone()),
                        Some("register_output_as".into()),
                        format!(
                            "placeholder '{name}' is already registered by node '{existing_owner}'"
                        ),
                    ));
                } else {
                    owners.insert(name, node_id);
                }
            }
            Err(msg) => errors.push(WorkflowValidationError::new(
                "invalid_placeholder_name",
                Some(node_id),
                Some("register_output_as".into()),
                msg,
            )),
        }
    }
    owners
}

fn compute_strict_ancestors<'a>(
    nodes: &'a [WorkflowNode],
    node_index: &HashMap<&'a str, &'a WorkflowNode>,
) -> HashMap<&'a str, HashSet<&'a str>> {
    let mut out = HashMap::with_capacity(nodes.len());
    for node in nodes {
        let id = node.id.trim();
        if id.is_empty() {
            continue;
        }
        let mut ancestors = HashSet::new();
        let mut stack: Vec<&str> = node.depends_on.iter().map(String::as_str).collect();
        while let Some(raw_dep) = stack.pop() {
            let dep = raw_dep.trim();
            if dep == id {
                continue;
            }
            let Some(&dep_node) = node_index.get(dep) else {
                continue;
            };
            if ancestors.insert(dep_node.id.trim()) {
                for parent in &dep_node.depends_on {
                    stack.push(parent.as_str());
                }
            }
        }
        out.insert(id, ancestors);
    }
    out
}

fn validate_node_inputs_and_placeholders(
    node: &WorkflowNode,
    allowlist: &HashSet<String>,
    placeholder_owners: &HashMap<String, String>,
    ancestors: Option<&HashSet<&str>>,
    errors: &mut Vec<WorkflowValidationError>,
) {
    match &node.kind {
        WorkflowNodeKind::Agent(spec) => {
            validate_agent_spec(node, spec, allowlist, placeholder_owners, ancestors, errors);
        }
        WorkflowNodeKind::Program(spec) => {
            validate_program_spec(node, spec, allowlist, placeholder_owners, ancestors, errors);
        }
    }
}

fn validate_agent_spec(
    node: &WorkflowNode,
    spec: &AgentNodeSpec,
    allowlist: &HashSet<String>,
    placeholder_owners: &HashMap<String, String>,
    ancestors: Option<&HashSet<&str>>,
    errors: &mut Vec<WorkflowValidationError>,
) {
    let nid = node.id.trim().to_string();
    if spec.plugin_id.trim().is_empty() {
        errors.push(WorkflowValidationError::new(
            "empty_plugin_id",
            Some(nid.clone()),
            Some("plugin_id".into()),
            "agent node plugin_id must not be empty",
        ));
    }

    let mut has_input = !spec.prompt.trim().is_empty();
    validate_text_placeholders(
        &nid,
        "prompt",
        &spec.prompt,
        allowlist,
        placeholder_owners,
        ancestors,
        errors,
    );

    if let Some(blocks) = &spec.blocks {
        for (idx, block) in blocks.iter().enumerate() {
            let field = format!("blocks[{idx}]");
            match block {
                PromptInputBlock::Text { text } => {
                    if !text.trim().is_empty() {
                        has_input = true;
                    }
                    validate_text_placeholders(
                        &nid,
                        &field,
                        text,
                        allowlist,
                        placeholder_owners,
                        ancestors,
                        errors,
                    );
                }
                PromptInputBlock::Image {
                    mime_type,
                    data_base64,
                    ..
                } => {
                    has_input = true;
                    if mime_type.trim().is_empty() || data_base64.trim().is_empty() {
                        errors.push(WorkflowValidationError::new(
                            "invalid_block",
                            Some(nid.clone()),
                            Some(field),
                            "image block requires non-empty mime_type and data_base64",
                        ));
                    }
                }
                PromptInputBlock::ImageAttachment { attachment_id } => {
                    has_input = true;
                    if attachment_id.trim().is_empty() {
                        errors.push(WorkflowValidationError::new(
                            "invalid_block",
                            Some(nid.clone()),
                            Some(field),
                            "image_attachment block requires non-empty attachment_id",
                        ));
                    }
                }
                PromptInputBlock::Resource { uri, .. } => {
                    has_input = true;
                    if uri.trim().is_empty() {
                        errors.push(WorkflowValidationError::new(
                            "invalid_block",
                            Some(nid.clone()),
                            Some(field),
                            "resource block requires non-empty uri",
                        ));
                    }
                }
            }
        }
    }

    if !has_input {
        errors.push(WorkflowValidationError::new(
            "empty_agent_input",
            Some(nid),
            Some("prompt".into()),
            "agent node must specify a non-empty prompt, non-empty input blocks, or a registered placeholder reference",
        ));
    }
}

fn validate_program_spec(
    node: &WorkflowNode,
    spec: &ProgramNodeSpec,
    allowlist: &HashSet<String>,
    placeholder_owners: &HashMap<String, String>,
    ancestors: Option<&HashSet<&str>>,
    errors: &mut Vec<WorkflowValidationError>,
) {
    let nid = node.id.trim().to_string();
    if spec.command.trim().is_empty() {
        errors.push(WorkflowValidationError::new(
            "empty_command",
            Some(nid.clone()),
            Some("command".into()),
            "program node command must not be empty",
        ));
    }
    for (idx, arg) in spec.args.iter().enumerate() {
        validate_text_placeholders(
            &nid,
            &format!("args[{idx}]"),
            arg,
            allowlist,
            placeholder_owners,
            ancestors,
            errors,
        );
    }
    if let Some(stdin) = &spec.stdin {
        validate_text_placeholders(
            &nid,
            "stdin",
            stdin,
            allowlist,
            placeholder_owners,
            ancestors,
            errors,
        );
    }
    for (key, value) in &spec.env {
        validate_text_placeholders(
            &nid,
            &format!("env.{key}"),
            value,
            allowlist,
            placeholder_owners,
            ancestors,
            errors,
        );
    }
}

fn validate_text_placeholders(
    node_id: &str,
    field: &str,
    text: &str,
    allowlist: &HashSet<String>,
    placeholder_owners: &HashMap<String, String>,
    ancestors: Option<&HashSet<&str>>,
    errors: &mut Vec<WorkflowValidationError>,
) {
    for occ in scan_placeholders(text) {
        match occ {
            PlaceholderOccurrence::Malformed { raw, inner, .. } => {
                if !inner.is_empty() && allowlist.contains(&inner) {
                    continue;
                }
                errors.push(WorkflowValidationError::new(
                    "invalid_placeholder_syntax",
                    Some(node_id.to_string()),
                    Some(field.to_string()),
                    format!(
                        "invalid placeholder syntax '{raw}'; use non-empty names without whitespace or add to literal_placeholder_allowlist"
                    ),
                ));
            }
            PlaceholderOccurrence::Valid { name, raw, .. } => {
                if allowlist.contains(&name) {
                    continue;
                }
                let Some(producer_id) = placeholder_owners.get(&name) else {
                    errors.push(WorkflowValidationError::new(
                        "unregistered_placeholder",
                        Some(node_id.to_string()),
                        Some(field.to_string()),
                        format!(
                            "placeholder '{raw}' is not registered by any node and not in literal_placeholder_allowlist"
                        ),
                    ));
                    continue;
                };
                let is_ancestor = ancestors.is_some_and(|set| set.contains(producer_id.as_str()));
                if !is_ancestor {
                    errors.push(WorkflowValidationError::new(
                        "placeholder_not_ancestor",
                        Some(node_id.to_string()),
                        Some(field.to_string()),
                        format!(
                            "placeholder '{raw}' is registered by node '{producer_id}', which is not a strict upstream dependency of '{node_id}'"
                        ),
                    ));
                }
            }
        }
    }
}

fn validate_node_runtime_preflight(
    node: &WorkflowNode,
    plugin_host: &PluginHost,
    caller: &CallerIdentity,
    errors: &mut Vec<WorkflowValidationError>,
) {
    let nid = node.id.trim().to_string();
    let cwd = node.cwd();
    match std::path::absolute(cwd) {
        Ok(abs) if abs.is_dir() => {}
        Ok(abs) => errors.push(WorkflowValidationError::new(
            "invalid_cwd",
            Some(nid.clone()),
            Some("cwd".into()),
            format!(
                "working directory does not exist or is not a directory: {}",
                abs.display()
            ),
        )),
        Err(err) => errors.push(WorkflowValidationError::new(
            "invalid_cwd",
            Some(nid.clone()),
            Some("cwd".into()),
            format!("invalid working directory '{}': {err}", cwd.display()),
        )),
    }

    let WorkflowNodeKind::Agent(spec) = &node.kind else {
        return;
    };
    let plugin_id = spec.plugin_id.trim();
    if plugin_id.is_empty() {
        return;
    }

    if !caller.can_use_plugin(plugin_id) {
        errors.push(WorkflowValidationError::new(
            "plugin_forbidden",
            Some(nid.clone()),
            Some("plugin_id".into()),
            format!("API key is not permitted to use plugin '{plugin_id}'"),
        ));
        return;
    }

    let Some(summary) = plugin_host.get_plugin(plugin_id) else {
        errors.push(WorkflowValidationError::new(
            "unknown_plugin",
            Some(nid),
            Some("plugin_id".into()),
            format!("plugin '{plugin_id}' is not installed"),
        ));
        return;
    };

    if !summary.enabled || summary.health != PluginHealth::Ready {
        errors.push(WorkflowValidationError::new(
            "plugin_unavailable",
            Some(nid.clone()),
            Some("plugin_id".into()),
            format!("plugin '{plugin_id}' is disabled or unavailable"),
        ));
    }

    if spec.has_image_blocks() && !summary.capabilities.multimodal_image {
        errors.push(WorkflowValidationError::new(
            "unsupported_capability",
            Some(nid),
            Some("blocks".into()),
            format!("plugin '{plugin_id}' does not support multimodalImage input"),
        ));
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    use super::*;

    fn agent_node(
        id: &str,
        deps: &[&str],
        reg: Option<&str>,
        prompt: &str,
        allow: &[&str],
    ) -> WorkflowNode {
        WorkflowNode {
            id: id.into(),
            name: id.into(),
            depends_on: deps.iter().map(|s| (*s).into()).collect(),
            register_output_as: reg.map(String::from),
            literal_placeholder_allowlist: allow.iter().map(|s| (*s).into()).collect(),
            kind: WorkflowNodeKind::Agent(AgentNodeSpec {
                plugin_id: "mock-p".into(),
                cwd: PathBuf::from("."),
                prompt: prompt.into(),
                blocks: None,
                options: BTreeMap::new(),
                permission_policy: None,
                env: BTreeMap::new(),
            }),
        }
    }

    fn wf(nodes: Vec<WorkflowNode>, allow: &[&str]) -> WorkflowDefinition {
        WorkflowDefinition {
            id: "wf-test".into(),
            owner_key_id: None,
            name: "test".into(),
            description: String::new(),
            literal_placeholder_allowlist: allow.iter().map(|s| (*s).into()).collect(),
            nodes,
            created_at: "2026-12-29T00:00:00.000Z".into(),
            updated_at: "2026-12-29T00:00:00.000Z".into(),
        }
    }

    #[test]
    fn accepts_valid_transitive_dag_with_chinese_placeholders_and_allowlists() {
        let def = wf(
            vec![
                agent_node("root", &[], Some("分析报告"), "Analyze {{wf_lit}}", &[]),
                agent_node("mid", &["root"], None, "Step 2 {{node_lit}}", &["node_lit"]),
                agent_node("leaf", &["mid"], Some("final"), "Use {{分析报告}}", &[]),
            ],
            &["wf_lit"],
        );
        assert!(validate_workflow_static(&def).is_empty());
    }

    #[test]
    fn rejects_cycle_unregistered_sibling_and_empty_agent_input_in_one_pass() {
        let def = wf(
            vec![
                agent_node("a", &["b"], Some("out_a"), "   ", &[]),
                agent_node("b", &["a"], Some("out_b"), "Uses {{missing}}", &[]),
                agent_node("c", &[], Some("out_c"), "Sibling {{out_a}}", &[]),
                WorkflowNode {
                    id: "prog".into(),
                    name: "prog".into(),
                    depends_on: Vec::new(),
                    register_output_as: None,
                    literal_placeholder_allowlist: Vec::new(),
                    kind: WorkflowNodeKind::Program(ProgramNodeSpec {
                        command: "  ".into(),
                        args: vec!["{{out_c}}".into()],
                        cwd: PathBuf::from("."),
                        stdin: None,
                        env: BTreeMap::new(),
                    }),
                },
            ],
            &[],
        );

        let errs = validate_workflow_static(&def);
        let codes: HashSet<&str> = errs.iter().map(|e| e.code.as_str()).collect();
        for expected in [
            "cycle_detected",
            "empty_agent_input",
            "unregistered_placeholder",
            "placeholder_not_ancestor",
            "empty_command",
        ] {
            assert!(
                codes.contains(expected),
                "expected error code '{expected}', got: {errs:?}"
            );
        }
    }

    #[test]
    fn enforces_opt_in_output_registration_and_duplicate_placeholder_detection() {
        // Node `a` does NOT declare register_output_as -> referencing `{{a}}` must fail!
        let def = wf(
            vec![
                agent_node("a", &[], None, "step 1", &[]),
                agent_node("b", &["a"], Some("dup"), "use {{a}}", &[]),
                agent_node("c", &["a"], Some("dup"), "step 3", &[]),
            ],
            &[],
        );
        let errs = validate_workflow_static(&def);
        let codes: HashSet<&str> = errs.iter().map(|e| e.code.as_str()).collect();
        assert!(codes.contains("unregistered_placeholder"));
        assert!(codes.contains("duplicate_placeholder"));
    }
}
