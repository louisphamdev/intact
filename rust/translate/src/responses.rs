//! Chat Completions to an upstream with the Responses API, and its streamed answer back.

use std::collections::HashMap;

use intact_core::gojson::{self, text};
use serde_json::{Value, json};

use crate::common::{Stream, decode, list, list_or_null, num, take};
use crate::stream::{Chunks, Converter, Handler, write_error};

/// Fills the Responses "instructions" when the caller sent no system prompt. The backend wants the field set.
pub const DEFAULT_INSTRUCTIONS: &str = "You are a helpful assistant.";

/// Converts a Chat Completions request to a Responses request. The answer is always asked for as a stream.
pub fn openai_to_responses(body: &[u8]) -> Result<Vec<u8>, String> {
    let mut request = decode(body)?;
    let mut out = json!({"model": take(&mut request, "model"), "stream": true, "store": false});
    let (mut instructions, mut input) = (Vec::new(), Vec::new());
    for msg in list(&request["messages"]) {
        let role = text(&msg["role"]);
        match role {
            "system" | "developer" => instructions.extend(Some(content_text(&msg["content"])).filter(|text| !text.is_empty())),
            "user" | "assistant" => {
                let parts = response_parts(&msg["content"], role == "user");
                if !parts.is_empty() {
                    input.push(json!({"type": "message", "role": role, "content": parts}));
                }
                if role == "assistant" {
                    input.extend(list(&msg["tool_calls"]).iter().map(|call| {
                        let function = &call["function"];
                        let arguments = text(&function["arguments"]);
                        json!({"type": "function_call", "call_id": call["id"], "name": function["name"], "arguments": arguments})
                    }));
                }
            }
            "tool" => input.push(json!({"type": "function_call_output", "call_id": msg["tool_call_id"],
                "output": content_text(&msg["content"])})),
            _ => {}
        }
    }
    if input.is_empty() {
        input.push(json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": "..."}]}));
    }
    out["input"] = input.into();
    out["instructions"] = if instructions.is_empty() { DEFAULT_INSTRUCTIONS.into() } else { instructions.join("\n\n").into() };
    let tools = list(&request["tools"]);
    if !tools.is_empty() {
        out["tools"] = list_or_null(tools.iter().map(|tool| &tool["function"]).filter(|f| f.is_object()).map(function_tool).collect());
    }
    match &request["tool_choice"] {
        Value::String(choice) => out["tool_choice"] = choice.as_str().into(),
        choice => {
            let name = text(&choice["function"]["name"]);
            if !name.is_empty() {
                out["tool_choice"] = json!({"type": "function", "name": name});
            }
        }
    }
    let effort = text(&request["reasoning_effort"]);
    if !effort.is_empty() {
        out["reasoning"] = json!({"effort": effort, "summary": "auto"});
        // With store off, the reasoning of a turn comes back encrypted so the next turn can hand it back. The Codex CLI
        // always asks for it.
        out["include"] = json!(["reasoning.encrypted_content"]);
    }
    // Fields that both APIs share keep their value. The Codex CLI sends each of them.
    for key in ["parallel_tool_calls", "service_tier", "prompt_cache_key", "safety_identifier"] {
        if let Some(value) = request.get(key) {
            out[key] = value.clone();
        }
    }
    let mut format = json!({});
    let verbosity = text(&request["verbosity"]);
    if !verbosity.is_empty() {
        format["verbosity"] = verbosity.into();
    }
    let asked = &request["response_format"];
    match text(&asked["type"]) {
        "json_schema" => {
            let schema = &asked["json_schema"];
            // Responses requires a name.
            let name = Some(text(&schema["name"])).filter(|name| !name.is_empty()).unwrap_or("response");
            format["format"] = json!({"type": "json_schema", "name": name, "schema": schema["schema"]});
            if schema["strict"].is_boolean() {
                format["format"]["strict"] = schema["strict"].clone();
            }
        }
        "json_object" => format["format"] = json!({"type": "json_object"}),
        _ => {}
    }
    if format.as_object().is_some_and(|format| !format.is_empty()) {
        out["text"] = format;
    }
    Ok(gojson::marshal(&out))
}

fn function_tool(function: &Value) -> Value {
    let params = match &function["parameters"] {
        Value::Null => json!({"type": "object", "properties": {}}),
        params => params.clone(),
    };
    // Responses turns an omitted strict into strict mode, which forces every optional field. A chat tool is not strict
    // unless it says so.
    let strict = function["strict"] == true;
    let mut tool = json!({"type": "function", "name": function["name"], "parameters": params, "strict": strict});
    let description = text(&function["description"]);
    if !description.is_empty() {
        tool["description"] = description.into();
    }
    tool
}

/// The text of OpenAI message content.
pub(crate) fn content_text(content: &Value) -> String {
    match content {
        Value::String(content) => content.clone(),
        parts => list(parts).iter().map(|part| text(&part["text"])).filter(|text| !text.is_empty()).collect::<Vec<_>>().join("\n"),
    }
}

/// The content of a user or an assistant turn as Responses parts. Only a user turn can have images.
fn response_parts(content: &Value, user: bool) -> Vec<Value> {
    let kind = if user { "input_text" } else { "output_text" };
    let part_of = |text: &str| (!text.is_empty()).then(|| json!({"type": kind, "text": text}));
    if let Value::String(content) = content {
        return part_of(content).into_iter().collect();
    }
    let part = |part: &Value| match text(&part["type"]) {
        "text" | "input_text" | "output_text" => part_of(text(&part["text"])),
        "image_url" if user => {
            let image = &part["image_url"];
            let url = Some(text(&image["url"])).filter(|url| !url.is_empty()).unwrap_or(text(image));
            let detail = Some(text(&image["detail"])).filter(|detail| !detail.is_empty()).unwrap_or("auto");
            (!url.is_empty()).then(|| json!({"type": "input_image", "image_url": url, "detail": detail}))
        }
        _ => None,
    };
    list(content).iter().filter_map(part).collect()
}

/// Reads a Responses event stream and writes the equivalent Chat Completions chunks, with usage and `[DONE]` at the end.
pub fn responses_stream_to_openai() -> impl Stream + Send {
    Converter::new(FromResponses { chunks: Chunks::new(), tools: HashMap::new(), started: false, emitted: false, done: false })
}

struct FromResponses {
    chunks: Chunks,
    /// The id of an output item → its tool call.
    tools: HashMap<String, ToolCall>,
    started: bool,
    /// An output item or text came. `response.created` does not count.
    emitted: bool,
    done: bool,
}

#[derive(Default)]
struct ToolCall {
    index: usize,
    /// Its arguments came as deltas, so the complete item must not repeat them.
    saw_args: bool,
}

impl FromResponses {
    fn start(&mut self, out: &mut Vec<u8>) {
        if !std::mem::replace(&mut self.started, true) {
            self.chunks.start(out);
        }
    }

    fn fail(&mut self, message: &str, out: &mut Vec<u8>) {
        self.done = true;
        write_error(out, message);
    }

    fn delta(&mut self, key: &str, delta: &Value, out: &mut Vec<u8>) {
        self.start(out);
        self.emitted |= !text(delta).is_empty();
        self.chunks.delta(out, key, delta);
    }

    /// Ends the answer with the response of the last event. An event that says the response failed is not an answer,
    /// whatever its type is.
    fn complete(&mut self, typ: &str, response: &Value, out: &mut Vec<u8>) {
        let status = text(&response["status"]);
        if matches!(status, "failed" | "cancelled") {
            return match text(&response["error"]["message"]) {
                "" => self.fail(&format!("upstream response {status}"), out),
                message => self.fail(message, out),
            };
        }
        // An incomplete answer with nothing in it is a refusal. Only one that streamed content ends with "length".
        let reason = text(&response["incomplete_details"]["reason"]);
        let empty = list(&response["output"]).is_empty() && num(&response["usage"]["output_tokens"]) == 0;
        let cut = reason == "max_output_tokens";
        if typ == "response.incomplete" && empty && (!cut || (!self.emitted && self.tools.is_empty())) {
            return self.fail(&format!("upstream response incomplete with no output: {reason}"), out);
        }
        self.start(out);
        let finish = match cut {
            true => "length",
            false if self.tools.is_empty() => "stop",
            false => "tool_calls",
        };
        let usage = response["usage"].is_object().then(|| chat_usage(&response["usage"]));
        self.chunks.finish(out, finish, usage.as_ref());
        self.done = true;
    }
}

fn chat_usage(usage: &Value) -> Value {
    let (input, output) = (num(&usage["input_tokens"]), num(&usage["output_tokens"]));
    let mut out = json!({"prompt_tokens": input, "completion_tokens": output, "total_tokens": input.wrapping_add(output)});
    let cached = num(&usage["input_tokens_details"]["cached_tokens"]);
    if cached > 0 {
        out["prompt_tokens_details"] = json!({"cached_tokens": cached});
    }
    let reasoning = num(&usage["output_tokens_details"]["reasoning_tokens"]);
    if reasoning > 0 {
        out["completion_tokens_details"] = json!({"reasoning_tokens": reasoning});
    }
    out
}

impl Handler for FromResponses {
    fn event(&mut self, name: &str, data: &[u8], out: &mut Vec<u8>) -> bool {
        let Ok(event) = decode(data) else { return true };
        let typ = Some(text(&event["type"])).filter(|typ| !typ.is_empty()).unwrap_or(name);
        match typ {
            "response.created" | "response.in_progress" => {
                let (id, model) = (text(&event["response"]["id"]), text(&event["response"]["model"]));
                if !id.is_empty() {
                    self.chunks.id = format!("chatcmpl-{}", id.strip_prefix("resp_").unwrap_or(id));
                }
                if !model.is_empty() {
                    self.chunks.model = model.to_owned();
                }
                self.start(out);
            }
            "response.output_text.delta" => self.delta("content", &event["delta"], out),
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                self.delta("reasoning_content", &event["delta"], out);
            }
            "response.output_item.added" => {
                self.emitted = true;
                let item = &event["item"];
                if matches!(text(&item["type"]), "function_call" | "custom_tool_call") {
                    self.start(out);
                    let index = self.tools.len();
                    self.tools.entry(text(&item["id"]).to_owned()).or_default().index = index;
                    let function = json!({"name": item["name"], "arguments": ""});
                    let call = json!({"index": index, "id": item["call_id"], "type": "function", "function": function});
                    self.chunks.delta(out, "tool_calls", &[call]);
                }
            }
            "response.function_call_arguments.delta" | "response.custom_tool_call_input.delta" => {
                if let Some(call) = self.tools.get_mut(text(&event["item_id"])) {
                    call.saw_args = true;
                    self.chunks.arguments(out, call.index, &event["delta"]);
                }
            }
            "response.output_item.done" => {
                self.emitted = true;
                let item = &event["item"];
                if let Some(call) = self.tools.get(text(&item["id"])).filter(|call| !call.saw_args) {
                    let args = Some(text(&item["arguments"])).filter(|args| !args.is_empty()).unwrap_or(text(&item["input"]));
                    self.chunks.arguments(out, call.index, &args);
                }
            }
            "response.completed" | "response.done" | "response.incomplete" => {
                self.complete(typ, &event["response"], out);
                return false;
            }
            "response.failed" | "error" => {
                let messages = [&event["error"]["message"], &event["response"]["error"]["message"], &event["message"]];
                self.fail(messages.into_iter().map(text).find(|message| !message.is_empty()).unwrap_or(""), out);
                return false;
            }
            _ => {}
        }
        true
    }

    fn end(&mut self, error: Option<&str>, out: &mut Vec<u8>) {
        match error {
            _ if self.done => {}
            Some(error) => self.fail(&format!("upstream stream ended early: {error}"), out),
            // A stream cut before its last event must not close as a complete answer.
            None => self.fail("upstream stream ended without response.completed", out),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stream::testing::{converted, sse};

    fn chunks(events: &[&str]) -> String {
        converted(responses_stream_to_openai, &sse(events), None)
    }

    #[test]
    fn a_responses_stream_becomes_chunks() {
        let out = chunks(&[
            r#"{"type":"response.created","response":{"id":"resp_1","model":"gpt-5"}}"#,
            r#"{"type":"response.output_text.delta","delta":"Hi"}"#,
            r#"{"type":"response.output_item.added","item":{"id":"fc_1","type":"function_call","call_id":"c2","name":"f"}}"#,
            r#"{"type":"response.function_call_arguments.delta","item_id":"fc_1","delta":"{}"}"#,
            // The complete item repeats the arguments that came as deltas.
            r#"{"type":"response.output_item.done","item":{"id":"fc_1","type":"function_call","arguments":"{}"}}"#,
            r#"{"type":"response.output_item.added","item":{"id":"ct_1","type":"custom_tool_call","call_id":"c3","name":"g"}}"#,
            r#"{"type":"response.output_item.done","item":{"id":"ct_1","type":"custom_tool_call","input":"raw"}}"#,
            r#"{"type":"response.completed","response":{"usage":{"input_tokens":5,"output_tokens":2,"output_tokens_details":{"reasoning_tokens":1}}}}"#,
        ]);
        let delta = |chunk| {
            let (_, delta) = str::split_once(chunk, r#""delta":"#)?;
            Some(delta.split_once(r#","index":0}],"created":0,"id":"chatcmpl-1","model":"gpt-5","#)?.0)
        };
        assert_eq!(
            out.split("\n\n").filter_map(delta).collect::<Vec<_>>(),
            [
                r#"{"content":"","role":"assistant"},"finish_reason":null"#,
                r#"{"content":"Hi"},"finish_reason":null"#,
                r#"{"tool_calls":[{"function":{"arguments":"","name":"f"},"id":"c2","index":0,"type":"function"}]},"finish_reason":null"#,
                r#"{"tool_calls":[{"function":{"arguments":"{}"},"index":0}]},"finish_reason":null"#,
                r#"{"tool_calls":[{"function":{"arguments":"","name":"g"},"id":"c3","index":1,"type":"function"}]},"finish_reason":null"#,
                r#"{"tool_calls":[{"function":{"arguments":"raw"},"index":1}]},"finish_reason":null"#,
                r#"{},"finish_reason":"tool_calls""#,
            ]
        );
        let usage =
            r#""usage":{"completion_tokens":2,"completion_tokens_details":{"reasoning_tokens":1},"prompt_tokens":5,"total_tokens":7}"#;
        assert!(out.ends_with(&format!("{usage}}}\n\ndata: [DONE]\n\n")), "{out}");
    }

    #[test]
    fn an_incomplete_answer_is_a_length_stop_only_with_something_in_it() {
        let created = r#"{"type":"response.created","response":{"id":"resp_1","model":"gpt"}}"#;
        let text = r#"{"type":"response.output_text.delta","delta":"abc"}"#;
        let empty = r#"{"type":"response.output_text.delta","delta":""}"#;
        let think = r#"{"type":"response.reasoning_summary_text.delta","delta":"think"}"#;
        let call = r#"{"type":"response.output_item.added","item":{"type":"function_call","id":"fc_1"}}"#;
        let item = r#"{"type":"response.output_item.added","item":{"type":"reasoning","id":"rs_1"}}"#;
        let hosted = r#"{"type":"response.output_item.done","item":{"type":"web_search_call","id":"ws_1"}}"#;
        for (before, output, reason, tokens, fails) in [
            (created, "[]", "max_output_tokens", 0, true),
            (empty, "[]", "max_output_tokens", 0, true),
            (text, "[]", "max_output_tokens", 0, false),
            (text, "[]", "content_filter", 0, true),
            (think, "[]", "max_output_tokens", 0, false),
            (call, "[]", "max_output_tokens", 0, false),
            (item, "[]", "max_output_tokens", 0, false),
            (item, "[]", "content_filter", 0, true),
            (hosted, "[]", "max_output_tokens", 0, false),
            (created, "[]", "max_output_tokens", 5, false),
            (created, r#"[{"type":"message"}]"#, "max_output_tokens", 0, false),
        ] {
            let last = format!(
                r#"{{"type":"response.incomplete","response":{{"output":{output},"incomplete_details":{{"reason":"{reason}"}},"usage":{{"output_tokens":{tokens}}}}}}}"#
            );
            let out = chunks(&[before, &last]);
            let want = if fails { format!("incomplete with no output: {reason}\"") } else { r#""finish_reason":"length""#.to_owned() };
            assert!(out.contains(&want) && out.contains("[DONE]") != fails, "{before} {last}: {out}");
        }
    }

    #[test]
    fn a_failed_or_cut_response_is_an_error() {
        let text = r#"{"type":"response.output_text.delta","delta":"half"}"#;
        for (last, want) in [
            (r#"{"type":"error","code":"server_error","message":"boom"}"#, "boom"),
            (r#"{"type":"response.failed","response":{"error":{"message":"boom"}}}"#, "boom"),
            (r#"{"type":"response.done","response":{"status":"failed","error":{"message":"boom"}}}"#, "boom"),
            (r#"{"type":"response.completed","response":{"status":"cancelled"}}"#, "upstream response cancelled"),
            ("{}", "upstream stream ended without response.completed"),
        ] {
            let out = chunks(&[text, last]);
            assert!(out.ends_with(&format!("data: {{\"error\":{{\"message\":\"{want}\",\"type\":\"api_error\"}}}}\n\n")), "{out}");
            assert!(!out.contains("[DONE]") && !out.contains(r#""finish_reason":"stop""#));
        }
        for typ in ["response.completed", "response.done"] {
            let out = chunks(&[&format!(r#"{{"type":"{typ}","response":{{"output":[],"usage":{{"output_tokens":0}}}}}}"#)]);
            assert!(out.contains(r#""finish_reason":"stop""#) && out.ends_with("data: [DONE]\n\n"), "{out}");
        }
    }
}
