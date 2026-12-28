//! Takes out of a request what the upstream would refuse it for. Each function returns `None` when there is nothing to
//! take out: the body then goes on unchanged, byte for byte.

use std::collections::HashSet;

use intact_core::gojson::{self, text};
use serde_json::{Map, Value, json};

use crate::common::{decode, holds, list, list_or_null, take_list};

/// Replaces a message whose text was all blank: Anthropic refuses an empty message as it refuses an empty block.
const BLANK_STAND_IN: &str = "(empty)";

fn stand_in() -> Vec<Value> {
    vec![json!({"type": "text", "text": BLANK_STAND_IN})]
}

fn is_blank(v: &Value) -> bool {
    v["type"] == "text" && text(&v["text"]).trim().is_empty()
}

fn messages(body: &mut Value) -> impl Iterator<Item = &mut Value> {
    body.get_mut("messages").and_then(Value::as_array_mut).into_iter().flatten()
}

/// Drops the empty and whitespace-only text blocks of a Messages body, which Anthropic answers with a 400 ("text content
/// blocks must be non-empty").
pub fn without_blank_text(body: &[u8]) -> Option<Vec<u8>> {
    let mut body = decode(body).ok()?;
    let mut changed = false;
    let no_system = match body.get_mut("system") {
        Some(Value::String(text)) => text.trim().is_empty(),
        Some(Value::Array(blocks)) => {
            let before = blocks.len();
            blocks.retain(|b| !is_blank(b));
            changed = blocks.len() < before;
            changed && blocks.is_empty()
        }
        _ => false,
    };
    if no_system {
        changed = true;
        body.as_object_mut()?.remove("system");
    }
    if let Some(Value::Array(all)) = body.get_mut("messages") {
        let blank_prefill = all.last().is_some_and(|last| {
            last["role"] == "assistant"
                && match &last["content"] {
                    Value::String(text) => text.trim().is_empty(),
                    Value::Array(blocks) => blocks.iter().all(is_blank),
                    _ => false,
                }
        });
        if blank_prefill {
            all.pop();
            changed = true;
        }
    }
    for message in messages(&mut body) {
        match message.get_mut("content") {
            Some(Value::String(text)) if text.trim().is_empty() => {
                *text = BLANK_STAND_IN.into();
                changed = true;
            }
            Some(Value::Array(blocks)) => changed |= drop_blocks(blocks, is_blank),
            _ => {}
        }
    }
    changed.then(|| gojson::marshal(&body))
}

/// Whether a block went. Anthropic refuses a message of either role with no blocks, so a stand-in takes the place of the last one.
fn drop_blocks(blocks: &mut Vec<Value>, unwanted: impl Fn(&Value) -> bool) -> bool {
    let before = blocks.len();
    blocks.retain(|b| !unwanted(b));
    let dropped = blocks.len() < before;
    if dropped && blocks.is_empty() {
        *blocks = stand_in();
    }
    dropped
}

/// Drops the tool_use blocks with no name and the tool_result blocks that answer them. Anthropic answers a nameless
/// tool_use with a 400 ("tool_use.name: Field required") and a tool_result without its call with another one. Claude
/// Code can send both when a turn is cut short.
pub fn without_nameless_tool_use(body: &[u8]) -> Option<Vec<u8>> {
    if !holds(body, r#""tool_use""#) {
        return None;
    }
    let mut body = decode(body).ok()?;
    let nameless = |b: &Value| b["type"] == "tool_use" && text(&b["name"]).trim().is_empty();
    let blocks = list(&body["messages"]).iter().flat_map(|m| list(&m["content"]));
    let orphans: HashSet<_> = blocks.filter(|b| nameless(b)).map(|b| text(&b["id"]).to_owned()).filter(|id| !id.is_empty()).collect();
    let mut changed = false;
    for blocks in messages(&mut body).filter_map(|m| m.get_mut("content")?.as_array_mut()) {
        changed |= drop_blocks(blocks, |b| nameless(b) || b["type"] == "tool_result" && orphans.contains(text(&b["tool_use_id"])));
    }
    changed.then(|| gojson::marshal(&body))
}

/// Drops `reasoning` from a chat message that also carries `reasoning_content`: serde-based upstreams read both as one
/// field and refuse the pair.
pub fn without_duplicate_reasoning(body: &[u8]) -> Option<Vec<u8>> {
    without_field(body, |message| message.contains_key("reasoning_content") && message.remove("reasoning").is_some())
}

/// Drops the `reasoning_content` of chat messages. A strict upstream (Mistral) refuses the whole request with 422
/// extra_forbidden when an assistant message carries it.
pub fn without_reasoning_content(body: &[u8]) -> Option<Vec<u8>> {
    without_field(body, |message| message.remove("reasoning_content").is_some())
}

fn without_field(body: &[u8], drop: impl Fn(&mut Map<String, Value>) -> bool) -> Option<Vec<u8>> {
    if !holds(body, r#""reasoning_content""#) {
        return None;
    }
    let mut body = decode(body).ok()?;
    let mut changed = false;
    for message in messages(&mut body).filter_map(Value::as_object_mut) {
        changed |= drop(message);
    }
    changed.then(|| gojson::marshal(&body))
}

/// Drops the thinking blocks of a Messages body that carry no signature. Anthropic refuses them ("Invalid `signature` in
/// `thinking` block"), and intact writes exactly such blocks when it answers from a converted route, so a client that
/// replays that turn to the real API would fail. A turn left empty gets the stand-in, or goes when it is a trailing prefill.
pub fn without_unsigned_thinking(body: &[u8]) -> Option<Vec<u8>> {
    if !holds(body, r#""thinking""#) {
        return None;
    }
    let mut body = decode(body).ok()?;
    let mut all = take_list(&mut body, "messages");
    let mut changed = false;
    let mut empty_prefill = false;
    let count = all.len();
    for (i, message) in all.iter_mut().enumerate() {
        let assistant = message["role"] == "assistant";
        let Some(Value::Array(blocks)) = message.get_mut("content") else { continue };
        let before = blocks.len();
        blocks.retain(|b| b["type"] != "thinking" || !text(&b["signature"]).trim().is_empty());
        if blocks.len() < before {
            changed = true;
            if blocks.is_empty() {
                empty_prefill = i + 1 == count && assistant;
                *blocks = stand_in();
            }
        }
    }
    if !changed {
        return None;
    }
    if empty_prefill {
        all.pop();
    }
    body["messages"] = list_or_null(all);
    Some(gojson::marshal(&body))
}
