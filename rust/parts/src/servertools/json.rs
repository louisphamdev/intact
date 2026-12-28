use intact_core::util::random_hex;
use serde_json::{Map, Value};

pub(super) fn list(v: &Value) -> &[Value] {
    v.as_array().map_or(&[], Vec::as_slice)
}

pub(super) fn is_true(v: &Value) -> bool {
    v.as_bool().unwrap_or(false)
}

/// The object, or an empty one for any other value, as `m, _ := v.(map[string]any)`.
pub(super) fn object(v: &Value) -> Map<String, Value> {
    v.as_object().cloned().unwrap_or_default()
}

pub(super) fn new_id(prefix: &str) -> String {
    format!("{prefix}{}", random_hex::<12>())
}

/// A whole number; 0 for any other value, also for a number with a point.
pub(super) fn number(v: &Value) -> i64 {
    v.as_i64().unwrap_or(0)
}

/// Message or tool result content given as a string or as blocks, keeping the text of each text block.
pub(super) fn text_of(v: &Value) -> String {
    if let Some(text) = v.as_str() {
        return text.to_owned();
    }
    let parts: Vec<&str> = list(v).iter().filter(|p| p["type"] == "text").map(|p| p["text"].as_str().unwrap_or("")).collect();
    parts.join("\n")
}
