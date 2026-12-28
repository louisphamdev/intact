//! Whole answers between Messages and Chat Completions, and what both directions share with the streams.

use std::borrow::Cow;
use std::sync::Arc;

use intact_core::gojson::{self, marshal_string, text};
use intact_core::util::{hex, sha256};
use serde_json::{Value, json};

use crate::common::{decode, fields, list, new_id, now, num, take};
use crate::request::parse_args;
use crate::response_error::anthropic_error_type;
use crate::toolnames::ToolNames;
use crate::websearch::{WebSearch, with_search_usage};

/// The Chat finish reason of a Messages stop reason, or "".
pub(crate) fn finish_reason(stop: &str) -> &'static str {
    match stop {
        "end_turn" | "stop_sequence" | "pause_turn" => "stop",
        "max_tokens" => "length",
        "tool_use" => "tool_calls",
        "refusal" => "content_filter",
        _ => "",
    }
}

/// The Messages stop reason of a Chat finish reason, or "".
pub(crate) fn stop_reason(finish: &str) -> &'static str {
    match finish {
        "stop" => "end_turn",
        "length" => "max_tokens",
        "tool_calls" | "function_call" => "tool_use",
        "content_filter" => "refusal",
        _ => "",
    }
}

/// The stop reason of an answer that has tool calls, or has none. Some chat upstreams close a tool call turn with
/// "stop", and `end_turn` would leave the calls unrun.
pub(crate) fn settle_stop(stop: &'static str, has_calls: bool) -> &'static str {
    match (stop, has_calls) {
        ("" | "end_turn", true) => "tool_use",
        ("" | "tool_use", false) => "end_turn",
        _ => stop,
    }
}

/// Converts a Messages response to a Chat Completion.
pub fn anthropic_response_to_openai(body: &[u8]) -> Result<Vec<u8>, String> {
    let answer = decode(body)?;
    let (mut content, mut thinking, mut calls) = (String::new(), String::new(), Vec::new());
    for block in list(&answer["content"]) {
        match text(&block["type"]) {
            "text" => content.push_str(text(&block["text"])),
            "thinking" => thinking.push_str(text(&block["thinking"])),
            "tool_use" => calls.push(json!({"id": block["id"], "type": "function",
                "function": {"name": block["name"], "arguments": marshal_string(&block["input"])}})),
            _ => {}
        }
    }
    let mut msg = json!({"role": "assistant", "content": content});
    if !thinking.is_empty() {
        msg["reasoning_content"] = thinking.into();
    }
    if !calls.is_empty() {
        msg["tool_calls"] = calls.into();
    }
    let finish = match finish_reason(text(&answer["stop_reason"])) {
        "" => "stop",
        finish => finish,
    };
    let id = text(&answer["id"]);
    let mut out = json!({
        "id": format!("chatcmpl-{}", id.strip_prefix("msg_").unwrap_or(id)), "object": "chat.completion",
        "created": now(), "model": answer["model"],
        "choices": [{"index": 0, "message": msg, "finish_reason": finish}],
    });
    if answer["usage"].is_object() {
        out["usage"] = openai_usage(&answer["usage"]);
    }
    Ok(gojson::marshal(&out))
}

/// Adds Anthropic's cache counters to the prompt total, which is how OpenAI reports them, and keeps the cached part
/// as a detail.
pub(crate) fn openai_usage(usage: &Value) -> Value {
    let cached = num(&usage["cache_read_input_tokens"]);
    let input = num(&usage["input_tokens"]).wrapping_add(cached).wrapping_add(num(&usage["cache_creation_input_tokens"]));
    let output = num(&usage["output_tokens"]);
    let mut out = json!({"prompt_tokens": input, "completion_tokens": output, "total_tokens": input.wrapping_add(output)});
    if cached > 0 {
        out["prompt_tokens_details"] = json!({"cached_tokens": cached});
    }
    out
}

/// What the caller's request says about the Messages answer it expects.
#[derive(Clone, Default)]
pub struct Reply {
    /// The id the caller sent. Empty keeps the upstream's.
    pub model: String,
    /// Goes into message_start: an OpenAI stream reports usage only at its end, and clients size their context from
    /// message_start.
    pub input_tokens: i64,
    /// The caller enabled thinking. Only then does the upstream's reasoning leave as thinking blocks, as the Messages
    /// API does.
    pub thinking: bool,
    /// The names that translation built when the request went out. A tool call comes back under the name the provider
    /// knows, and the caller only runs the names it declared.
    pub tools: Arc<ToolNames>,
    /// The web search intact ran because the caller declared Anthropic's hosted search tool and the provider has none.
    pub search: Option<Arc<WebSearch>>,
}

/// Reads a Messages request for what its answer must carry. `model` is the id the caller sent, before intact removed
/// its provider prefix.
pub fn reply_for(body: &[u8], model: &str) -> Reply {
    let request = fields(body, &["thinking"]);
    let thinking = matches!(text(&request["thinking"]["type"]), "enabled" | "adaptive");
    Reply { model: model.to_owned(), input_tokens: estimate_tokens(body), thinking, ..Reply::default() }
}

/// Counts a request at four bytes per token, the estimate count_tokens answers with for a provider that cannot count.
pub fn estimate_tokens(body: &[u8]) -> i64 {
    (body.len() / 4 + 1) as i64
}

/// Keeps the upstream id under Anthropic's prefix, and makes one when the upstream sent none.
pub(crate) fn message_id(id: &str) -> String {
    match id.strip_prefix("chatcmpl-").unwrap_or(id) {
        "" => new_id("msg_"),
        id => format!("msg_{id}"),
    }
}

/// Replaces the characters that a tool name or a tool id may not have.
pub(crate) fn clean_tool_text(text: &str) -> String {
    text.chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '_' }).collect()
}

/// A tool id Anthropic accepts ([a-zA-Z0-9_-]). A rewritten id keeps a hash of the original, so two ids that differ
/// only in a bad character stay two, and every turn maps alike.
pub(crate) fn tool_id(id: &str) -> String {
    if id.is_empty() {
        return new_id("toolu_");
    }
    match clean_tool_text(id) {
        clean if clean == id => clean,
        clean => format!("{clean}_{}", hex(&sha256(id.as_bytes())[..4])),
    }
}

/// The thinking of a delta or a message, under any of the names OpenAI-shaped upstreams use.
pub(crate) fn reasoning_of(msg: &Value) -> Cow<'_, str> {
    match (text(&msg["reasoning_content"]), text(&msg["reasoning"])) {
        ("", "") => list(&msg["reasoning_details"]).iter().map(|detail| text(&detail["text"])).collect(),
        ("", reasoning) | (reasoning, _) => reasoning.into(),
    }
}

/// Message content that is a string or a list of text parts.
fn text_of(content: &Value) -> String {
    match content {
        Value::String(content) => content.clone(),
        parts => list(parts).iter().map(|part| text(&part["text"])).collect(),
    }
}

/// Converts a Chat Completion to a Messages response.
pub fn openai_response_to_anthropic(body: &[u8], reply: &Reply) -> Result<Vec<u8>, String> {
    let mut answer = decode(body)?;
    // An error is not a message with no content: the caller must see the failure, not an empty success.
    let err = &answer["error"];
    if err.is_object() {
        let typ = anthropic_error_type(0, text(&err["type"]));
        return Ok(gojson::marshal(&json!({"type": "error", "error": {"type": typ, "message": text(&err["message"])}})));
    }
    let mut content = Vec::new();
    if let Some(search) = &reply.search {
        content.extend(<[Value; 2]>::from(search.blocks()));
    }
    let mut stop = "end_turn";
    let choice = first_of(&answer["choices"]);
    if choice.is_object() {
        let msg = &choice["message"];
        let reasoning = reasoning_of(msg);
        if !reasoning.is_empty() && reply.thinking {
            content.push(json!({"type": "thinking", "thinking": reasoning, "signature": ""}));
        }
        let said = text_of(&msg["content"]) + text(&msg["refusal"]);
        if !said.is_empty() {
            content.push(json!({"type": "text", "text": said}));
        }
        let old = &msg["function_call"];
        let calls = list(&msg["tool_calls"]).iter().map(|call| (text(&call["id"]), &call["function"]));
        let before = content.len();
        content.extend(calls.chain(old.is_object().then_some(("", old))).map(|(id, function)| {
            json!({"type": "tool_use", "id": tool_id(id), "name": reply.tools.to_client(text(&function["name"])),
                "input": parse_args(text(&function["arguments"]))})
        }));
        stop = settle_stop(stop_reason(text(&choice["finish_reason"])), content.len() > before);
    }
    let model = if reply.model.is_empty() { take(&mut answer, "model") } else { reply.model.as_str().into() };
    Ok(gojson::marshal(&json!({
        "id": message_id(text(&answer["id"])), "type": "message", "role": "assistant",
        "model": model, "content": content, "stop_reason": stop, "stop_sequence": null,
        "usage": with_search_usage(anthropic_usage(&answer["usage"]), reply.search.as_deref()),
    })))
}

/// Splits OpenAI's prompt total into Anthropic's three input counters, which do not overlap.
pub(crate) fn anthropic_usage(usage: &Value) -> Value {
    let details = &usage["prompt_tokens_details"];
    let (cached, written) = (num(&details["cached_tokens"]), num(&details["cache_write_tokens"]));
    let input = num(&usage["prompt_tokens"]).wrapping_sub(cached).wrapping_sub(written).max(0);
    let mut out = json!({"input_tokens": input, "output_tokens": num(&usage["completion_tokens"])});
    if cached > 0 {
        out["cache_read_input_tokens"] = cached.into();
    }
    if written > 0 {
        out["cache_creation_input_tokens"] = written.into();
    }
    out
}

/// The first element of a list, or null.
pub(crate) fn first_of(v: &Value) -> &Value {
    list(v).first().unwrap_or(&Value::Null)
}
