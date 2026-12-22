//! ACP message mapping to scheduler events and simplified config options.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::event::{EventBody, PlanEntry, StopReason, Usage};

/// Maximum byte length of a tool call's captured output before truncation.
pub const OUTPUT_LIMIT: usize = 16 * 1024;

fn str_at<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

/// Maps one ACP `session/update` notification's `update` JSON object to scheduler `EventBody` items.
pub fn map_update(update: &Value) -> Vec<EventBody> {
    let kind = str_at(update, "sessionUpdate").unwrap_or_default();
    let text = || {
        update
            .get("content")
            .filter(|content| str_at(content, "type") == Some("text"))
            .and_then(|content| str_at(content, "text"))
            .map(str::to_string)
    };
    let id = || str_at(update, "toolCallId").unwrap_or_default().to_string();

    match kind {
        "agent_message_chunk" => text()
            .map(|text| EventBody::MessageDelta { text })
            .into_iter()
            .collect(),
        "agent_thought_chunk" => text()
            .map(|text| EventBody::ThoughtDelta { text })
            .into_iter()
            .collect(),
        "tool_call" => vec![EventBody::ToolStarted {
            id: id(),
            title: str_at(update, "title").unwrap_or("tool").to_string(),
            kind: str_at(update, "kind").map(str::to_string),
            input: tool_input(update),
            locations: tool_locations(update),
        }],
        "tool_call_update" => {
            let (input, locations) = (tool_input(update), tool_locations(update));
            let title = str_at(update, "title").map(str::to_string);
            match str_at(update, "status") {
                Some(status @ ("completed" | "failed")) => {
                    // An adapter that sends the input only with the result: keep it before the result.
                    let updated = (input.is_some() || !locations.is_empty()).then(|| {
                        EventBody::ToolUpdated {
                            id: id(),
                            title: None,
                            kind: str_at(update, "kind").map(str::to_string),
                            input,
                            locations,
                        }
                    });
                    let finished = EventBody::ToolFinished {
                        id: id(),
                        status: status.to_string(),
                        title,
                        output: tool_output(update).map(|text| cap_output(&text, 0)),
                    };
                    updated.into_iter().chain([finished]).collect()
                }
                _ => {
                    let kind = str_at(update, "kind").map(str::to_string);
                    if input.is_none() && locations.is_empty() && title.is_none() && kind.is_none()
                    {
                        Vec::new()
                    } else {
                        vec![EventBody::ToolUpdated {
                            id: id(),
                            title,
                            kind,
                            input,
                            locations,
                        }]
                    }
                }
            }
        }
        "plan" => {
            let entries = update
                .get("entries")
                .and_then(Value::as_array)
                .into_iter()
                .flatten();
            let entries = entries
                .filter_map(|entry| {
                    Some(PlanEntry {
                        content: str_at(entry, "content")?.to_string(),
                        status: str_at(entry, "status").unwrap_or_default().to_string(),
                        priority: str_at(entry, "priority").unwrap_or_default().to_string(),
                    })
                })
                .collect();
            vec![EventBody::Plan { entries }]
        }
        "usage_update" => {
            let cost = update
                .get("cost")
                .filter(|cost| str_at(cost, "currency").is_none_or(|currency| currency == "USD"));
            let usage = Usage {
                context_used: update.get("used").and_then(Value::as_u64),
                context_size: update.get("size").and_then(Value::as_u64),
                cost_usd: cost
                    .and_then(|cost| cost.get("amount"))
                    .and_then(Value::as_f64),
                ..Usage::default()
            };
            if usage.is_empty() {
                Vec::new()
            } else {
                vec![EventBody::Usage(usage)]
            }
        }
        "current_mode_update" => str_at(update, "currentModeId")
            .map(|value| EventBody::ConfigChanged {
                option: "mode".into(),
                value: value.into(),
            })
            .into_iter()
            .collect(),
        _ => Vec::new(),
    }
}

/// A tool call's `rawInput`; none when it is null or an empty object.
fn tool_input(update: &Value) -> Option<Value> {
    update
        .get("rawInput")
        .filter(|input| !input.is_null() && input.as_object().is_none_or(|map| !map.is_empty()))
        .cloned()
}

/// The paths of a tool call's `locations`.
fn tool_locations(update: &Value) -> Vec<String> {
    update
        .get("locations")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|location| str_at(location, "path"))
        .map(str::to_string)
        .collect()
}

/// A finished tool's output: its text `content` items, else `rawOutput` (string or compact JSON).
fn tool_output(update: &Value) -> Option<String> {
    let texts: Vec<&str> = update
        .get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|item| str_at(item, "type") == Some("content"))
        .filter_map(|item| {
            item.get("content")
                .filter(|block| str_at(block, "type") == Some("text"))
                .and_then(|block| str_at(block, "text"))
        })
        .collect();
    let output = if texts.is_empty() {
        match update.get("rawOutput") {
            None | Some(Value::Null) => return None,
            Some(Value::String(text)) => text.clone(),
            Some(other) => other.to_string(),
        }
    } else {
        texts.join("\n")
    };
    (!output.trim().is_empty()).then_some(output)
}

/// A chunk of a running command's output (`_meta.terminal_output_delta.data`).
pub fn terminal_output(update: &Value) -> Option<&str> {
    update
        .get("_meta")
        .and_then(|meta| meta.get("terminal_output_delta"))
        .and_then(|delta| str_at(delta, "data"))
}

/// Truncates `text` to [`OUTPUT_LIMIT`] bytes on a UTF-8 character boundary; if truncated or
/// `dropped > 0`, appends `… [N more bytes]`.
pub fn cap_output(text: &str, dropped: usize) -> String {
    let mut end = text.len().min(OUTPUT_LIMIT);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let more = text.len() - end + dropped;
    if more == 0 {
        text.to_string()
    } else {
        format!("{}… [{more} more bytes]", &text[..end])
    }
}

/// Token counts from a `session/prompt` result's `usage`.
pub fn prompt_usage(result: &Value) -> Usage {
    let Some(usage) = result.get("usage") else {
        return Usage::default();
    };
    let count = |key: &str| usage.get(key).and_then(Value::as_u64);
    Usage {
        input_tokens: count("inputTokens"),
        output_tokens: count("outputTokens"),
        cached_input_tokens: count("cachedReadTokens"),
        total_tokens: count("totalTokens"),
        ..Usage::default()
    }
}

/// Maps `session/prompt` result JSON `stopReason` into `StopReason`.
pub fn map_stop_reason(result: &Value) -> StopReason {
    result
        .get("stopReason")
        .cloned()
        .and_then(|value| serde_json::from_value(value).ok())
        .unwrap_or(StopReason::EndTurn)
}

const FAILURE_TEXTS: &[&str] = &[
    "model_not_found",
    "invalid_api_key",
    "authentication required",
    "not logged in",
    "please run /login",
    "unauthorized",
    "unexpected status 4",
    "unexpected status 5",
    "usage limit",
    "rate limit reached",
    "hit your limit",
    "-hour limit",
    "weekly limit",
    "insufficient_quota",
];

const LAST_PARAGRAPH_FAILURES: &[&str] = &[
    "selected model is at capacity",
    "we're currently experiencing high demand",
    "policy-restricted capacity is unavailable",
    "flex capacity unavailable",
    "exceeded retry limit, last status:",
    "stream disconnected before completion",
];

/// Detects adapter error messages emitted as assistant text before `end_turn`.
pub fn failure_in_reply(reply: &str, last_chunk: &str, ran_tools: bool) -> Option<String> {
    let trimmed = reply.trim();
    for text in [trimmed, last_chunk] {
        let last = text.trim().rsplit("\n\n").next().unwrap_or_default().trim();
        let last_lower = last.to_lowercase().replace('\u{2019}', "'");
        if LAST_PARAGRAPH_FAILURES
            .iter()
            .any(|failure| last_lower.starts_with(failure))
        {
            return Some(last.to_string());
        }
    }
    if ran_tools || trimmed.is_empty() || trimmed.len() > 1_500 {
        return None;
    }
    let lower = trimmed.to_lowercase();
    let error_line = lower.starts_with("error:") || lower.starts_with("execution failed");
    (error_line || FAILURE_TEXTS.iter().any(|text| lower.contains(text)))
        .then(|| trimmed.to_string())
}

/// Extracts `(message, retryable)` from a serialized ACP JSON-RPC error payload.
pub fn failure_from_acp_error(raw: &Value) -> (String, bool) {
    let message = raw
        .get("data")
        .and_then(|data| match data {
            Value::String(s) => Some(s.clone()),
            Value::Object(map) => map
                .get("details")
                .or_else(|| map.get("message"))
                .or_else(|| map.get("error"))
                .and_then(Value::as_str)
                .map(str::to_string),
            _ => None,
        })
        .or_else(|| str_at(raw, "message").map(str::to_string))
        .unwrap_or_else(|| raw.to_string());

    let lower = message.to_lowercase();
    let retryable = lower.contains("429")
        || lower.contains("rate limit")
        || lower.contains("overloaded")
        || lower.contains("high demand")
        || lower.contains("timed out")
        || lower.contains("timeout")
        || lower.contains("temporarily unavailable")
        || lower.contains("502")
        || lower.contains("503")
        || lower.contains("504");

    (message, retryable)
}

/// Simplified view of an agent's ACP `configOptions` or legacy `modes`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigOption {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    pub current: String,
    /// Allowed values; empty for boolean options.
    pub values: Vec<String>,
    /// True for legacy `modes` API (`session/set_mode`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub legacy_mode: bool,
}

impl ConfigOption {
    pub fn is_boolean(&self) -> bool {
        self.values.is_empty() && !self.legacy_mode
    }

    pub fn allows(&self, value: &str) -> bool {
        if self.is_boolean() {
            matches!(value, "true" | "false")
        } else {
            self.values.iter().any(|allowed| allowed == value)
        }
    }
}

/// Parses `configOptions` (and legacy `modes`) from `session/new`, `session/load`,
/// `session/resume`, or `config_option_update` JSON.
pub fn config_options(result: &Value) -> Vec<ConfigOption> {
    let mut options: Vec<ConfigOption> = result
        .get("configOptions")
        .and_then(Value::as_array)
        .map(|list| list.iter().filter_map(config_option).collect())
        .unwrap_or_default();

    if !options.iter().any(|option| option.id == "mode")
        && let Some(modes) = result.get("modes")
    {
        let values: Vec<String> = modes
            .get("availableModes")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|mode| str_at(mode, "id"))
            .map(str::to_string)
            .collect();
        if !values.is_empty() {
            options.push(ConfigOption {
                id: "mode".into(),
                name: "Mode".into(),
                category: Some("mode".into()),
                current: str_at(modes, "currentModeId")
                    .unwrap_or_default()
                    .to_string(),
                values,
                legacy_mode: true,
            });
        }
    }

    options
}

fn config_option(value: &Value) -> Option<ConfigOption> {
    let id = str_at(value, "id")?.to_string();
    let name = str_at(value, "name").unwrap_or(&id).to_string();
    let category = str_at(value, "category").map(str::to_string);
    match str_at(value, "type") {
        Some("boolean") => {
            let current = value
                .get("currentValue")
                .and_then(Value::as_bool)
                .unwrap_or_default()
                .to_string();
            Some(ConfigOption {
                id,
                name,
                category,
                current,
                values: Vec::new(),
                legacy_mode: false,
            })
        }
        _ => {
            let mut values = Vec::new();
            for entry in value
                .get("options")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                match entry.get("options").and_then(Value::as_array) {
                    Some(group) => values.extend(
                        group
                            .iter()
                            .filter_map(|option| str_at(option, "value"))
                            .map(str::to_string),
                    ),
                    None => values.extend(str_at(entry, "value").map(str::to_string)),
                }
            }
            let current = str_at(value, "currentValue")
                .unwrap_or_default()
                .to_string();
            Some(ConfigOption {
                id,
                name,
                category,
                current,
                values,
                legacy_mode: false,
            })
        }
    }
}

/// Finds an option by explicit `id`, or falls back to the first option matching `category`.
pub fn find_option<'a>(
    options: &'a [ConfigOption],
    id: Option<&str>,
    category: &str,
) -> Option<&'a ConfigOption> {
    id.and_then(|id| options.iter().find(|option| option.id == id))
        .or_else(|| {
            options
                .iter()
                .find(|option| option.category.as_deref() == Some(category))
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn updates_become_events() {
        let chunk = json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "Hi"}});
        assert_eq!(
            map_update(&chunk),
            [EventBody::MessageDelta { text: "Hi".into() }]
        );

        let thought = json!({"sessionUpdate": "agent_thought_chunk", "content": {"type": "text", "text": "Hmm"}});
        assert_eq!(
            map_update(&thought),
            [EventBody::ThoughtDelta { text: "Hmm".into() }]
        );

        let tool = json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "t1",
            "title": "Read a.rs",
            "kind": "read",
            "status": "pending",
            "rawInput": {}
        });
        assert_eq!(
            map_update(&tool),
            [EventBody::ToolStarted {
                id: "t1".into(),
                title: "Read a.rs".into(),
                kind: Some("read".into()),
                input: None,
                locations: Vec::new(),
            }]
        );

        let running = json!({"sessionUpdate": "tool_call_update", "toolCallId": "t1", "status": "in_progress"});
        assert!(map_update(&running).is_empty());

        let paths = json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "t1",
            "locations": [{"path": "a.rs"}, {"line": 3}],
            "rawInput": null
        });
        assert_eq!(
            map_update(&paths),
            [EventBody::ToolUpdated {
                id: "t1".into(),
                title: None,
                kind: None,
                input: None,
                locations: vec!["a.rs".into()],
            }]
        );

        let done =
            json!({"sessionUpdate": "tool_call_update", "toolCallId": "t1", "status": "failed"});
        assert_eq!(
            map_update(&done),
            [EventBody::ToolFinished {
                id: "t1".into(),
                status: "failed".into(),
                title: None,
                output: None,
            }]
        );

        let late = json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "t2",
            "status": "completed",
            "rawInput": {"q": 1},
            "rawOutput": {"n": 2}
        });
        let events: [EventBody; 2] = map_update(&late).try_into().unwrap();
        let [
            EventBody::ToolUpdated { input, .. },
            EventBody::ToolFinished { output, .. },
        ] = events
        else {
            panic!("{events:?}");
        };
        assert_eq!(
            (input, output.as_deref()),
            (Some(json!({"q": 1})), Some(r#"{"n":2}"#))
        );

        let plan = json!({
            "sessionUpdate": "plan",
            "entries": [{"content": "Step 1", "status": "in_progress", "priority": "high"}]
        });
        assert_eq!(
            map_update(&plan),
            [EventBody::Plan {
                entries: vec![PlanEntry {
                    content: "Step 1".into(),
                    status: "in_progress".into(),
                    priority: "high".into(),
                }]
            }]
        );

        let usage = json!({
            "sessionUpdate": "usage_update",
            "used": 10,
            "size": 200,
            "cost": {"amount": 0.5, "currency": "USD"}
        });
        assert_eq!(
            map_update(&usage),
            [EventBody::Usage(Usage {
                context_used: Some(10),
                context_size: Some(200),
                cost_usd: Some(0.5),
                ..Usage::default()
            })]
        );

        let mode = json!({"sessionUpdate": "current_mode_update", "currentModeId": "plan"});
        assert_eq!(
            map_update(&mode),
            [EventBody::ConfigChanged {
                option: "mode".into(),
                value: "plan".into(),
            }]
        );

        assert!(map_update(&json!({"sessionUpdate": "available_commands_update"})).is_empty());
    }

    #[test]
    fn long_output_is_cut_on_a_character_boundary_and_says_how_much() {
        let long = "é".repeat(OUTPUT_LIMIT);
        let cut = cap_output(&long, 0);
        assert!(cut.ends_with(&format!("… [{} more bytes]", OUTPUT_LIMIT)));
        assert_eq!(cut.len(), OUTPUT_LIMIT + "… [16384 more bytes]".len());
        assert_eq!(cap_output("ok", 0), "ok");
        assert_eq!(cap_output("ok", 5), "ok… [5 more bytes]");
    }

    #[test]
    fn prompt_usage_and_stop_reason_extract_fields() {
        let result = json!({
            "stopReason": "cancelled",
            "usage": {
                "inputTokens": 12,
                "outputTokens": 34,
                "cachedReadTokens": 5,
                "totalTokens": 46
            }
        });
        assert_eq!(map_stop_reason(&result), StopReason::Cancelled);
        assert_eq!(
            prompt_usage(&result),
            Usage {
                input_tokens: Some(12),
                output_tokens: Some(34),
                cached_input_tokens: Some(5),
                total_tokens: Some(46),
                ..Usage::default()
            }
        );
    }

    #[test]
    fn error_replies_fail_the_turn_but_normal_replies_do_not() {
        assert!(
            failure_in_reply(
                "Error: model_not_found: The model `gpt-6.1-sol` does not exist",
                "",
                false
            )
            .is_some()
        );
        assert!(failure_in_reply("Not logged in · Please run /login", "", false).is_some());
        assert!(failure_in_reply("model_not_found", "", true).is_none());
        assert!(failure_in_reply("Fixed the bug in add().", "", false).is_none());
        let overloaded = "Selected model is at capacity. Please try a different model.";
        assert_eq!(
            failure_in_reply(
                &format!("Looking at the tests.\n\n{overloaded}\n\n"),
                "",
                true
            )
            .as_deref(),
            Some(overloaded)
        );
        let glued = "Looking at the failing test.Flex capacity unavailable.\n\n";
        assert_eq!(
            failure_in_reply(glued, "Flex capacity unavailable.\n\n", true).as_deref(),
            Some("Flex capacity unavailable.")
        );
    }

    #[test]
    fn config_options_take_groups_booleans_and_legacy_modes() {
        let result = json!({
            "configOptions": [
                {"id": "model", "name": "Model", "category": "model", "type": "select", "currentValue": "a",
                 "options": [{"group": "g", "name": "G", "options": [{"value": "a", "name": "A"}, {"value": "b", "name": "B"}]}]},
                {"id": "fast", "name": "Fast", "type": "boolean", "currentValue": false}
            ],
            "modes": {"currentModeId": "default", "availableModes": [{"id": "default", "name": "D"}, {"id": "plan", "name": "P"}]}
        });
        let options = config_options(&result);
        assert_eq!(options[0].values, ["a", "b"]);
        assert!(options[1].is_boolean() && options[1].allows("true"));
        assert!(options[2].legacy_mode && options[2].allows("plan"));
        assert_eq!(
            find_option(&options, Some("nope"), "model").map(|o| o.id.as_str()),
            Some("model")
        );
    }
}
