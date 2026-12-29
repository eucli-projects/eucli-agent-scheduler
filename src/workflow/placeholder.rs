use std::collections::{BTreeMap, HashSet};

/// Validates a placeholder registration name (supports Chinese, English, digits, symbols).
/// After trimming leading/trailing whitespace, it must be non-empty and must not contain
/// `{`, `}`, or any whitespace characters.
pub fn validate_placeholder_name(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("placeholder name must not be empty".to_string());
    }
    if trimmed
        .chars()
        .any(|c| c == '{' || c == '}' || c.is_whitespace())
    {
        return Err(format!(
            "invalid placeholder name '{trimmed}': must not contain '{{', '}}', or whitespace"
        ));
    }
    Ok(trimmed.to_string())
}

/// Normalizes an entry in `literal_placeholder_allowlist`.
/// Accepts either bare token names (e.g. `"apple"`, `"审查报告"`) or braced form
/// (`"{{apple}}"`), returning the canonical bare token name.
pub fn normalize_allowlist_entry(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    let stripped = trimmed
        .strip_prefix("{{")
        .and_then(|rest| rest.strip_suffix("}}"))
        .map(str::trim)
        .unwrap_or(trimmed);
    if stripped.is_empty() {
        return Err("literal_placeholder_allowlist entries must not be empty".to_string());
    }
    if stripped.chars().any(|c| c == '{' || c == '}') {
        return Err(format!(
            "invalid literal_placeholder_allowlist entry '{raw}': must not contain '{{' or '}}'"
        ));
    }
    Ok(stripped.to_string())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlaceholderOccurrence {
    Valid {
        name: String,
        raw: String,
        start: usize,
        end: usize,
    },
    Malformed {
        raw: String,
        inner: String,
        start: usize,
        end: usize,
    },
}

/// Scans `text` left-to-right for single-line `{{...}}` placeholder tokens.
///
/// - Handles UTF-8 multi-byte tokens (e.g. `{{审查报告}}`) and nested single braces (`{{{apple}}}`).
/// - Unclosed `{{` or multi-line spans containing newlines are left untouched as literal text.
pub fn scan_placeholders(text: &str) -> Vec<PlaceholderOccurrence> {
    let mut out = Vec::new();
    let mut cursor = 0usize;

    while let Some(rel_open) = text[cursor..].find("{{") {
        let mut open = cursor + rel_open;
        // For sequences like `{{{apple}}}`, treat extra leading `{` as literal text.
        while text[open + 2..].starts_with('{') {
            open += 1;
        }
        let content_start = open + 2;
        let rest = &text[content_start..];
        let Some(rel_close) = rest.find("}}") else {
            break;
        };
        let close = content_start + rel_close;
        let inner = &text[content_start..close];

        // If another `{{` appears before `}}`, advance to that inner `{{` instead.
        if let Some(nested_open) = inner.find("{{") {
            cursor = content_start + nested_open;
            continue;
        }
        // Multi-line blocks are not placeholder tokens; advance past the opening `{{`.
        if inner.contains('\n') || inner.contains('\r') {
            cursor = content_start;
            continue;
        }

        let end = close + 2;
        let raw = text[open..end].to_string();
        match validate_placeholder_name(inner) {
            Ok(name) => out.push(PlaceholderOccurrence::Valid {
                name,
                raw,
                start: open,
                end,
            }),
            Err(_) => out.push(PlaceholderOccurrence::Malformed {
                raw,
                inner: inner.trim().to_string(),
                start: open,
                end,
            }),
        }
        cursor = end;
    }

    out
}

/// Performs a single-pass, non-recursive, verbatim placeholder substitution over `template`.
///
/// - Tokens matching `allowlist` are preserved literally as written (`{{token}}`).
/// - Registered tokens are replaced once with their exact stored string value without
///   re-scanning the replacement text or injecting wrapper prose.
/// - Any non-allowlisted unknown or malformed token fails fast with an error.
pub fn render_single_pass(
    template: &str,
    values: &BTreeMap<String, String>,
    allowlist: &HashSet<String>,
) -> Result<String, String> {
    let matches = scan_placeholders(template);
    if matches.is_empty() {
        return Ok(template.to_string());
    }

    let mut out = String::with_capacity(template.len());
    let mut last = 0usize;

    for occ in matches {
        match occ {
            PlaceholderOccurrence::Valid {
                name,
                raw,
                start,
                end,
            } => {
                out.push_str(&template[last..start]);
                if allowlist.contains(&name) {
                    out.push_str(&raw);
                } else if let Some(val) = values.get(&name) {
                    out.push_str(val);
                } else {
                    return Err(format!("unregistered placeholder '{raw}'"));
                }
                last = end;
            }
            PlaceholderOccurrence::Malformed {
                raw,
                inner,
                start,
                end,
            } => {
                out.push_str(&template[last..start]);
                if !inner.is_empty() && allowlist.contains(&inner) {
                    out.push_str(&raw);
                } else {
                    return Err(format!("invalid placeholder syntax '{raw}'"));
                }
                last = end;
            }
        }
    }

    out.push_str(&template[last..]);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_chinese_and_english_placeholder_names_and_rejects_bad_ones() {
        assert_eq!(validate_placeholder_name("apple").unwrap(), "apple");
        assert_eq!(
            validate_placeholder_name("  审查报告  ").unwrap(),
            "审查报告"
        );
        assert_eq!(
            validate_placeholder_name("step-1_结果.v2").unwrap(),
            "step-1_结果.v2"
        );
        for bad in ["", "   ", "has space", "bad{brace", "bad}brace", "a\tb"] {
            assert!(
                validate_placeholder_name(bad).is_err(),
                "expected err for {bad:?}"
            );
        }
    }

    #[test]
    fn scans_utf8_nested_braces_and_malformed_tokens_accurately() {
        let occs = scan_placeholders("前缀 {{{apple}}} 与 {{审查报告}} 以及 {{}} 和 {{a b}}");
        assert_eq!(occs.len(), 4);
        assert!(matches!(&occs[0], PlaceholderOccurrence::Valid { name, .. } if name == "apple"));
        assert!(
            matches!(&occs[1], PlaceholderOccurrence::Valid { name, .. } if name == "审查报告")
        );
        assert!(matches!(&occs[2], PlaceholderOccurrence::Malformed { raw, .. } if raw == "{{}}"));
        assert!(
            matches!(&occs[3], PlaceholderOccurrence::Malformed { raw, .. } if raw == "{{a b}}")
        );

        // Unclosed {{ before a valid {{token}} still recognizes the valid token.
        let recovered = scan_placeholders("open {{ not closed then {{ok}}");
        assert_eq!(recovered.len(), 1);
        assert!(matches!(&recovered[0], PlaceholderOccurrence::Valid { name, .. } if name == "ok"));
    }

    #[test]
    fn render_single_pass_is_non_recursive_verbatim_and_honors_allowlist() {
        let values = BTreeMap::from([
            (
                "报告".to_string(),
                "包含字面 {{apple}} 与 {{未注册}}".to_string(),
            ),
            ("apple".to_string(), "RED_APPLE".to_string()),
        ]);
        let allowlist = HashSet::from(["keep_me".to_string(), "保留字面".to_string()]);

        let rendered = render_single_pass(
            "A={{报告}}|B={{apple}}|C={{keep_me}}|D={{保留字面}}",
            &values,
            &allowlist,
        )
        .unwrap();
        assert_eq!(
            rendered,
            "A=包含字面 {{apple}} 与 {{未注册}}|B=RED_APPLE|C={{keep_me}}|D={{保留字面}}"
        );

        assert!(render_single_pass("missing {{unknown}}", &values, &allowlist).is_err());
        assert!(render_single_pass("bad {{}}", &values, &allowlist).is_err());
    }
}
