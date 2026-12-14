//! Rewriting string fields anywhere in an LSP message.

use serde_json::Value;

/// JSON keys whose string values are document URIs (`Location.uri`,
/// `LocationLink.targetUri`, `TextDocumentIdentifier.uri`, …).
pub const URI_KEYS: &[&str] = &["uri", "targetUri"];

/// Apply `rewrite` to string values (or arrays of strings) stored under any
/// of `keys`, anywhere in `value`. Visits everything; returns whether
/// anything changed.
pub fn rewrite_fields(
    value: &mut Value,
    keys: &[&str],
    rewrite: &mut impl FnMut(&str) -> Option<String>,
) -> bool {
    let mut changed = false;
    match value {
        Value::Array(values) => {
            for value in values {
                changed |= rewrite_fields(value, keys, rewrite);
            }
        }
        Value::Object(map) => {
            for (key, value) in map.iter_mut() {
                if keys.contains(&key.as_str()) {
                    changed |= rewrite_leaf_strings(value, rewrite);
                }
                if value.is_object() || value.is_array() {
                    changed |= rewrite_fields(value, keys, rewrite);
                }
            }
        }
        _ => {}
    }
    changed
}

fn rewrite_leaf_strings(
    value: &mut Value,
    rewrite: &mut impl FnMut(&str) -> Option<String>,
) -> bool {
    match value {
        Value::String(text) => replace_string(text, rewrite),
        Value::Array(values) => values.iter_mut().fold(false, |changed, value| match value {
            Value::String(text) => replace_string(text, rewrite) | changed,
            _ => changed,
        }),
        _ => false,
    }
}

/// Replace `text` with `rewrite(text)` if that returns something.
pub fn replace_string(text: &mut String, rewrite: &mut impl FnMut(&str) -> Option<String>) -> bool {
    match rewrite(text) {
        Some(new_text) => {
            *text = new_text;
            true
        }
        None => false,
    }
}
