//! Whether an answer holds a whole summary. It replaces the history, so it must have ended well: the end of the
//! stream and a partial text delta are no completion.

use intact_core::gojson::{self, text};
use serde_json::Value;

/// An answer that is one JSON object, or the event stream of any API.
pub fn complete_summary_response(raw: &[u8]) -> bool {
    match gojson::parse(raw) {
        Ok(whole @ (Value::Object(_) | Value::Null)) => whole_complete(&whole),
        _ => stream_complete(raw).unwrap_or(false),
    }
}

/// `None` once an event refuses the summary.
fn stream_complete(raw: &[u8]) -> Option<bool> {
    let (mut terminal, mut anthropic, mut finished, mut stopped) = (false, false, false, false);
    let refuse = |refused: bool| (!refused).then_some(());
    for data in sse_data(raw).iter().filter(|data| *data != "[DONE]") {
        let event = gojson::parse(data.as_bytes()).ok()?;
        refuse(!(event.is_object() || event.is_null()) || !event["error"].is_null())?;
        match text(&event["type"]) {
            "error" | "response.failed" | "response.incomplete" => return None,
            "response.completed" => {
                refuse(!whole_complete(&event["response"]))?;
                terminal = true;
            }
            "response.output_item.added" | "response.output_item.done" => refuse(event["item"].is_object() && has_call(&event["item"]))?,
            "content_block_start" => {
                anthropic = true;
                refuse(event["content_block"].is_object() && has_call(&event["content_block"]))?;
            }
            "message_delta" => {
                anthropic = true;
                match text(&event["delta"]["stop_reason"]) {
                    "" => {}
                    "end_turn" | "stop_sequence" => finished = true,
                    _ => return None,
                }
            }
            "message_stop" => stopped = true,
            _ => {}
        }
        for choice in event["choices"].as_array().into_iter().flatten() {
            refuse(choice["delta"].is_object() && has_call(&choice["delta"]))?;
            match text(&choice["finish_reason"]) {
                "" => {}
                "stop" => terminal = true,
                _ => return None,
            }
        }
        for candidate in event["candidates"].as_array().into_iter().flatten().filter(|c| c.is_object()) {
            refuse(has_call(candidate))?;
            match text(&candidate["finishReason"]) {
                "" => {}
                "STOP" => terminal = true,
                _ => return None,
            }
        }
    }
    Some(if anthropic { finished && stopped } else { terminal })
}

/// Whether a tool call is anywhere in an answer.
pub fn has_call(v: &Value) -> bool {
    match v {
        Value::Object(all) => {
            let kind = all.get("type").map_or("", text);
            let is_call = |(key, item): (&String, &Value)| {
                let named = matches!(key.as_str(), "tool_calls" | "function_call" | "functionCall");
                named && !item.is_null() && item.as_array().is_none_or(|list| !list.is_empty()) || has_call(item)
            };
            kind.contains("call") || kind.contains("tool_use") || all.iter().any(is_call)
        }
        Value::Array(all) => all.iter().any(has_call),
        _ => false,
    }
}

fn whole_complete(whole: &Value) -> bool {
    if !whole.is_object() || !whole["error"].is_null() || has_call(whole) {
        return false;
    }
    let first = |key: &str| whole[key].as_array().and_then(|all| all.first());
    if whole.get("output").is_some() {
        text(&whole["status"]) == "completed"
    } else if let Some(choice) = first("choices") {
        text(&choice["finish_reason"]) == "stop"
    } else if let Some(candidate) = first("candidates") {
        text(&candidate["finishReason"]) == "STOP"
    } else {
        matches!(text(&whole["stop_reason"]), "end_turn" | "stop_sequence")
    }
}

/// The data of each event of a stream, its lines joined.
pub fn sse_data(raw: &[u8]) -> Vec<String> {
    let raw = String::from_utf8_lossy(raw).replace("\r\n", "\n");
    let data = |frame: &str| {
        let lines: Vec<_> =
            frame.split('\n').filter_map(|line| line.strip_prefix("data:")).map(|line| line.strip_prefix(' ').unwrap_or(line)).collect();
        (!lines.is_empty()).then(|| lines.join("\n"))
    };
    raw.split("\n\n").filter_map(data).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_answer_that_ended_well_is_a_summary() {
        for (body, want) in [
            (r#"{"status":"incomplete","output":[{"type":"message","text":"partial"}]}"#, false),
            (r#"{"status":"completed","output":[{"type":"message","text":"summary"}]}"#, true),
            (r#"{"status":"completed","output":[{"type":"message","text":"summary"},{"type":"function_call","call_id":"c"}]}"#, false),
            (r#"{"status":"completed","output":[],"error":{"message":"x"}}"#, false),
            (r#"{"choices":[{"message":{"content":"partial"},"finish_reason":"length"}]}"#, false),
            (r#"{"choices":[{"message":{"content":"all","tool_calls":[]},"finish_reason":"stop"}]}"#, true),
            (r#"{"choices":[{"message":{"content":"all","tool_calls":[{}]},"finish_reason":"stop"}]}"#, false),
            (r#"{"candidates":[{"finishReason":"STOP"}]}"#, true),
            (r#"{"content":[],"stop_reason":"end_turn"}"#, true),
            (r#"{"content":[{"type":"tool_use"}],"stop_reason":"end_turn"}"#, false),
            ("null", false),
            ("[]", false),
            ("data: {\"type\":\"response.output_text.delta\",\"delta\":\"partial\"}\n\n", false),
            ("data: {\"choices\":[{\"delta\":{\"content\":\"partial\"}}]}\n\ndata: [DONE]\n\n", false),
            ("data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n", true),
            ("data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: {\"error\":{}}\n\n", false),
            ("data: {\"type\":\"response.completed\",\r\ndata: \"response\":{\"status\":\"completed\",\"output\":[]}}\r\n\r\n", true),
            ("data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"}}\n\n", false),
            ("data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"}}\n\ndata: {\"type\":\"message_stop\"}\n\n", true),
            (
                "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"max_tokens\"}}\n\ndata: {\"type\":\"message_stop\"}\n\n",
                false,
            ),
            ("data: {\"candidates\":[{\"finishReason\":\"STOP\"}]}\n\ndata: half", false),
        ] {
            assert_eq!(complete_summary_response(body.as_bytes()), want, "{body}");
        }
    }
}
