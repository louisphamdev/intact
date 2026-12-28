use intact_core::gojson;
use serde_json::{Map, Value, json};

use super::json::{list, number, object};

fn send(out: &mut Vec<u8>, event: &str, data: Value) {
    out.extend_from_slice(format!("event: {event}\ndata: ").as_bytes());
    out.extend_from_slice(&gojson::marshal(&data));
    out.extend_from_slice(b"\n\n");
}

/// Renders a finished message as the event stream Anthropic's API sends, for a client that asked for a stream
/// while intact ran tools between the calls to the model. The whole message arrives at once: the events are those
/// of a stream, in their order, with one delta per block.
pub fn message_sse(message: &Value) -> Vec<u8> {
    let mut out = Vec::new();
    let usage = &message["usage"];
    let start = json!({"id": message["id"], "type": "message", "role": "assistant", "model": message["model"],
        "content": [], "stop_reason": null, "stop_sequence": null, "usage": start_usage(usage)});
    send(&mut out, "message_start", json!({"type": "message_start", "message": start}));

    for (i, block) in list(&message["content"]).iter().enumerate() {
        let mut deltas = Vec::new();
        let text = |key: &str| block[key].as_str().unwrap_or("");
        let open = match text("type") {
            "text" => {
                if !text("text").is_empty() {
                    deltas.push(json!({"type": "text_delta", "text": text("text")}));
                }
                json!({"type": "text", "text": ""})
            }
            "thinking" => {
                if !text("thinking").is_empty() {
                    deltas.push(json!({"type": "thinking_delta", "thinking": text("thinking")}));
                }
                if !text("signature").is_empty() {
                    deltas.push(json!({"type": "signature_delta", "signature": text("signature")}));
                }
                json!({"type": "thinking", "thinking": "", "signature": ""})
            }
            "tool_use" | "server_tool_use" | "mcp_tool_use" => {
                let mut open = object(block);
                let input = gojson::marshal_string(&block["input"]);
                open.insert("input".to_owned(), json!({}));
                if input != "{}" && input != "null" {
                    deltas.push(json!({"type": "input_json_delta", "partial_json": input}));
                }
                Value::Object(open)
            }
            // A result block arrives whole.
            _ if block.is_object() => block.clone(),
            _ => Value::Null,
        };
        send(&mut out, "content_block_start", json!({"type": "content_block_start", "index": i, "content_block": open}));
        for delta in deltas {
            send(&mut out, "content_block_delta", json!({"type": "content_block_delta", "index": i, "delta": delta}));
        }
        send(&mut out, "content_block_stop", json!({"type": "content_block_stop", "index": i}));
    }

    let mut last = Map::from_iter([("output_tokens".to_owned(), number(&usage["output_tokens"]).into())]);
    if !usage["server_tool_use"].is_null() {
        last.insert("server_tool_use".to_owned(), usage["server_tool_use"].clone());
    }
    let delta = json!({"stop_reason": message["stop_reason"], "stop_sequence": message["stop_sequence"]});
    send(&mut out, "message_delta", json!({"type": "message_delta", "delta": delta, "usage": last}));
    send(&mut out, "message_stop", json!({"type": "message_stop"}));
    out
}

/// The usage message_start carries: what the request cost, with the output still to come.
fn start_usage(usage: &Value) -> Value {
    let mut out = object(usage);
    out.remove("server_tool_use");
    out.insert("output_tokens".to_owned(), 1.into());
    Value::Object(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_thinking_block_opens_with_an_empty_signature() {
        let message = json!({"id": "m", "model": "x", "stop_reason": "end_turn", "usage": {},
            "content": [{"type": "thinking", "thinking": "hm", "signature": ""}]});
        let out = String::from_utf8(message_sse(&message)).unwrap();
        assert!(out.contains(r#""content_block":{"signature":"","thinking":"","type":"thinking"}"#), "{out}");
        assert!(!out.contains("signature_delta"), "{out}");
    }
}
