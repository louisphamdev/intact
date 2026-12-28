//! Outputs for the calls of a Responses input that have none.

use std::collections::{BTreeMap, HashSet};

use intact_core::gojson::{self, Raw, text};
use serde_json::{json, value::to_raw_value};

use crate::responses_client::MISSING_TOOL_RESULT;

/// The kind of the item that answers a call. A call of another kind is left alone: a stand-in of the wrong kind is
/// refused as well.
fn output_kind(call: &str) -> Option<&'static str> {
    match call {
        "function_call" => Some("function_call_output"),
        "custom_tool_call" => Some("custom_tool_call_output"),
        "local_shell_call" => Some("local_shell_call_output"),
        _ => None,
    }
}

/// Gives every call in a Responses input that has no output a stand-in output, right after its batch of calls: Codex can
/// sample before the last output of a batch is appended (openai/codex#44604). It adds no item ids, so a store:false lookup
/// never meets an invented one. `None` when nothing is missing.
pub fn heal_responses_call_outputs(body: &[u8]) -> Option<Vec<u8>> {
    let mut request: BTreeMap<String, Raw> = gojson::parse_as(body).ok()?;
    let items: Vec<Raw> = gojson::parse_as(request.get("input")?.get().as_bytes()).ok()?;
    let heads: Vec<_> = (items.iter())
        .map(|item| gojson::parse_exact(item.get().as_bytes()).unwrap_or_default())
        .map(|item| (text(&item["type"]).to_owned(), text(&item["call_id"]).to_owned()))
        .collect();
    let answers = ["function_call_output", "custom_tool_call_output", "local_shell_call_output"];
    let answered: HashSet<_> = heads.iter().filter(|(kind, _)| answers.contains(&kind.as_str())).map(|(_, id)| id).collect();
    let in_batch = |(kind, _): &(String, String)| kind == "reasoning" || output_kind(kind).is_some();
    let count = items.len();
    let mut healed = Vec::with_capacity(count);
    let mut missing = Vec::new();
    for (i, item) in items.into_iter().enumerate() {
        healed.push(item);
        let (kind, id) = &heads[i];
        if let Some(kind) = output_kind(kind).filter(|_| !id.is_empty() && !answered.contains(id)) {
            missing.push(to_raw_value(&json!({"type": kind, "call_id": id, "output": MISSING_TOOL_RESULT})).ok()?);
        }
        if !heads.get(i + 1).is_some_and(in_batch) {
            healed.append(&mut missing);
        }
    }
    if healed.len() == count {
        return None;
    }
    request.insert("input".into(), to_raw_value(&healed).ok()?);
    Some(gojson::marshal(&request))
}
