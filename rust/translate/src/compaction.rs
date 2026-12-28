//! The summary of a compacted conversation, in a capsule that intact owns. It is not native OpenAI ciphertext.

use std::collections::BTreeMap;

use base64::prelude::{BASE64_URL_SAFE_NO_PAD, Engine};
use intact_core::gojson::{self, Raw, text};
use serde_json::{Value, json, value::to_raw_value};

use crate::common::wrong_type;

pub const COMPACTION_PREFIX: &str = "llm-gateway-compact-v1:";

pub fn encode_compaction(summary: &str) -> String {
    format!("{COMPACTION_PREFIX}{}", BASE64_URL_SAFE_NO_PAD.encode(gojson::marshal(&json!({"summary": summary}))))
}

pub fn decode_compaction(value: &str) -> Result<String, String> {
    let encoded = (value.strip_prefix(COMPACTION_PREFIX))
        .ok_or("cannot convert native or legacy compaction state; resume through its original Responses provider")?;
    let raw = BASE64_URL_SAFE_NO_PAD.decode(encoded).map_err(|_| "invalid gateway compaction capsule")?;
    let capsule = gojson::parse(&raw).unwrap_or_default();
    match text(&capsule["summary"]) {
        blank if blank.trim().is_empty() => Err("invalid gateway compaction summary".into()),
        summary => Ok(summary.into()),
    }
}

/// Writes the capsules of a Responses request as messages. `None` when it has none. With `native`, which is for forwarding
/// to a Responses provider, the provider's own items stay. A converted route refuses a state it does not know, rather
/// than to drop the summary of the conversation in silence.
pub fn expand_gateway_compactions(body: &[u8], native: bool) -> Result<Option<Vec<u8>>, String> {
    let mut request: BTreeMap<String, Raw> = match gojson::parse_as(body) {
        Ok(request) => request,
        Err(err) => {
            return match gojson::parse_exact(body) {
                Ok(Value::Null) => Ok(None),
                Ok(other) => Err(wrong_type(&other, "map[string]jsontext.Value")),
                Err(_) => Err(err),
            };
        }
    };
    let Some(mut items) = request.get("input").and_then(|input| gojson::parse_as::<Vec<Raw>>(input.get().as_bytes()).ok()) else {
        return Ok(None);
    };
    let mut changed = false;
    for item in &mut items {
        let state = gojson::parse_exact(item.get().as_bytes()).unwrap_or_default();
        let content = &state["encrypted_content"];
        if !matches!(text(&state["type"]), "compaction" | "compaction_summary") || !(content.is_string() || content.is_null()) {
            continue;
        }
        if native && !text(content).starts_with(COMPACTION_PREFIX) {
            continue;
        }
        let summary = format!("Conversation summary from an earlier turn:\n{}", decode_compaction(text(content))?);
        let message = json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": summary}]});
        *item = to_raw_value(&message).map_err(|err| err.to_string())?;
        changed = true;
    }
    if !changed {
        return Ok(None);
    }
    request.insert("input".into(), to_raw_value(&items).map_err(|err| err.to_string())?);
    Ok(Some(gojson::marshal(&request)))
}
