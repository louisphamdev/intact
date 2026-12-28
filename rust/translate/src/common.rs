//! What both halves of the crate use: the names of the shapes, the options and the reading of JSON.

use std::num::IntErrorKind;

use intact_core::{gojson, util};
use serde_json::Value;

/// The shapes of a request or an answer.
pub const OPENAI: &str = "openai";
pub const ANTHROPIC: &str = "anthropic";
/// The OpenAI Responses API shape (Codex, some Copilot models).
pub const RESPONSES: &str = "responses";
/// Google's generateContent shape.
pub const GEMINI: &str = "gemini";
/// The Gemini shape inside the envelope of Cloud Code Assist (v1internal).
pub const ANTIGRAVITY: &str = "antigravity";

/// What the list entry of the target model says about its thinking.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AnthropicOptions {
    /// The model takes thinking only as {type: adaptive} with an effort level, and refuses budget_tokens
    /// and sampling values (Opus 4.7 and later).
    pub adaptive: bool,
}

/// Tunes the Chat Completions request built for one provider.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HubOptions {
    /// Sends the caller's thinking back as reasoning_content on an assistant turn with tool calls. A
    /// thinking-mode chat model (DeepSeek, Kimi) refuses the next tool step without it, and a strict OpenAI
    /// server can refuse the field, so a provider opts in.
    pub replay_reasoning: bool,
}

/// A converter of one event stream. It does no I/O: the server pushes what the upstream sends, and writes and
/// flushes what is in `out` after each call.
pub trait Stream {
    /// Takes the next bytes, which can end anywhere. It ignores them once the stream is over.
    fn push(&mut self, bytes: &[u8], out: &mut Vec<u8>);
    /// The upstream sends no more: `None` at a clean end, else the text of the read error.
    fn finish(&mut self, error: Option<&str>, out: &mut Vec<u8>);
    /// The converter wants no more input, for example after `[DONE]` or an error event. The upstream can still be open.
    fn over(&self) -> bool;
}

/// The first JSON value of the data, which must be an object. A number keeps its text.
pub fn decode(data: &[u8]) -> Result<Value, String> {
    match gojson::parse_first(data)? {
        value @ Value::Object(_) => Ok(value),
        Value::Null => Err("body is not a JSON object".into()),
        other => Err(wrong_type(&other, "map[string]interface {}")),
    }
}

/// Some top-level fields of a body, without the rest. Null when it is no object.
pub fn fields(body: &[u8], keys: &[&str]) -> Value {
    gojson::pick_first(body, keys).ok().filter(Value::is_object).unwrap_or_default()
}

/// Most requests have nothing to take out or to add, so the text is searched before it is parsed.
pub fn holds(body: &[u8], text: &str) -> bool {
    String::from_utf8_lossy(body).contains(text)
}

/// The error of Go for a value that does not fit in a type.
pub fn wrong_type(value: &Value, wanted: &str) -> String {
    let kind = match value {
        Value::Null => "null",
        Value::Bool(_) => "bool",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    };
    format!("json: cannot unmarshal {kind} into Go value of type {wanted}")
}

/// `Number.Int64()` without its error: the nearest limit for a number out of range, 0 for `1.0`, `1e3` and any other value.
pub fn num(v: &Value) -> i64 {
    let Value::Number(n) = v else { return 0 };
    n.as_str().parse().unwrap_or_else(|err: std::num::ParseIntError| match err.kind() {
        IntErrorKind::PosOverflow => i64::MAX,
        IntErrorKind::NegOverflow => i64::MIN,
        _ => 0,
    })
}

pub fn list(v: &Value) -> &[Value] {
    v.as_array().map_or(&[], Vec::as_slice)
}

/// Moves a field out of an object. `Null` when it is not there.
pub fn take(v: &mut Value, key: &str) -> Value {
    v.get_mut(key).map_or(Value::Null, Value::take)
}

/// Moves a list out of an object. Empty for any other value.
pub fn take_list(v: &mut Value, key: &str) -> Vec<Value> {
    match take(v, key) {
        Value::Array(all) => all,
        _ => Vec::new(),
    }
}

/// Moves a text out of an object. `None` for an empty one and for any other value.
pub fn take_text(v: &mut Value, key: &str) -> Option<String> {
    match take(v, key) {
        Value::String(text) if !text.is_empty() => Some(text),
        _ => None,
    }
}

/// An object of these fields. `json!` makes a copy of each value, which costs much for a large one.
pub fn object<const N: usize>(fields: [(&str, Value); N]) -> Value {
    Value::Object(fields.into_iter().map(|(key, value)| (key.to_owned(), value)).collect())
}

/// The list, or `null` for an empty one, as Go prints a slice that nothing was appended to.
pub fn list_or_null(all: Vec<Value>) -> Value {
    if all.is_empty() { Value::Null } else { Value::Array(all) }
}

pub fn new_id(prefix: &str) -> String {
    format!("{prefix}{}", util::random_hex::<12>())
}

/// The seconds since 1970.
pub fn now() -> i64 {
    jiff::Timestamp::now().as_second()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_number_is_read_as_go_reads_it() {
        let read = |text: &str| num(&decode(format!(r#"{{"n":{text}}}"#).as_bytes()).unwrap()["n"]);
        let all = [("12", 12), ("-3", -3), ("1.0", 0), ("1e3", 0), ("\"5\"", 0), ("null", 0)];
        for (text, want) in all.into_iter().chain([("99999999999999999999", i64::MAX), ("-99999999999999999999", i64::MIN)]) {
            assert_eq!(read(text), want, "{text}");
        }
    }

    #[test]
    fn a_body_is_the_first_object() {
        assert_eq!(decode(br#"{"a":1} x"#), Ok(json!({"a": 1})));
        assert_eq!(decode(b"null").unwrap_err(), "body is not a JSON object");
        assert_eq!(decode(b"[1]").unwrap_err(), "json: cannot unmarshal array into Go value of type map[string]interface {}");
        assert!(decode(b"").is_err() && decode(b"{").is_err());
    }
}
