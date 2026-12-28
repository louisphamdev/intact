//! Chat Completions answers for a caller with the Responses API, whole and streamed.

use std::borrow::Cow;
use std::collections::HashMap;

use intact_core::gojson::{self, marshal_string, text};
use serde::Serialize;
use serde_json::{Value, json};

use crate::common::{Stream, decode, list, new_id, now, num, take};
use crate::response::{first_of, reasoning_of};
use crate::responses::content_text;
use crate::responses_client::{ToolKind, ToolMeta, ToolMetas};
use crate::stream::{Converter, Handler, is_done, write_event};

fn responses_usage(usage: &Value) -> Value {
    let (input, output) = (num(&usage["prompt_tokens"]), num(&usage["completion_tokens"]));
    json!({
        "input_tokens": input,
        "input_tokens_details": {"cached_tokens": num(&usage["prompt_tokens_details"]["cached_tokens"])},
        "output_tokens": output,
        "output_tokens_details": {"reasoning_tokens": num(&usage["completion_tokens_details"]["reasoning_tokens"])},
        "total_tokens": input.wrapping_add(output),
    })
}

/// Reads tool arguments: an object, or null for the text `null`. Models often put raw line feeds inside JSON strings,
/// so a second try escapes the control characters.
fn lenient_args(args: &str) -> Option<Value> {
    let read = |args: &str| gojson::parse(args.as_bytes()).ok().filter(|v| v.is_object() || v.is_null());
    read(args).or_else(|| {
        let mut escaped = String::with_capacity(args.len() + 16);
        for c in args.chars() {
            if c < ' ' {
                escaped.push_str(marshal_string(&c).trim_matches('"'));
            } else {
                escaped.push(c);
            }
        }
        read(&escaped)
    })
}

/// Whether arguments that were cut off still parse. A length stop must not give the caller a call that it would run
/// with half its input.
fn args_complete(args: &str) -> bool {
    args.is_empty() || lenient_args(args).is_some()
}

/// The Responses item of one chat tool call, in the kind of tool the caller declared. `args` is `None` while the call
/// is in progress.
fn tool_item(tools: &ToolMetas, item_id: Option<&str>, call_id: &str, name: &str, args: Option<&str>) -> Value {
    let unknown = || Cow::Owned(ToolMeta { kind: ToolKind::Function, name: name.to_owned(), namespace: String::new() });
    let meta = tools.get(name).map_or_else(unknown, Cow::Borrowed);
    let id = item_id.map_or_else(|| new_id(id_prefix(meta.kind)), str::to_owned);
    let status = if args.is_some() { "completed" } else { "in_progress" };
    let mut item = match meta.kind {
        ToolKind::Custom => {
            let input = match args.map(|args| (args, lenient_args(args))) {
                Some((_, Some(parsed))) => text(&parsed["input"]).to_owned(),
                Some((args, None)) => args.to_owned(),
                None => String::new(),
            };
            json!({"id": id, "type": "custom_tool_call", "status": status, "call_id": call_id, "name": meta.name, "input": input})
        }
        ToolKind::LocalShell => {
            let mut parsed = args.and_then(lenient_args).unwrap_or_default();
            let command = match &mut parsed["command"] {
                Value::Array(command) => std::mem::take(command).into(),
                Value::String(command) if !command.is_empty() => json!(["bash", "-lc", command]),
                _ => json!([]),
            };
            let action = json!({"type": "exec", "command": command, "timeout_ms": parsed["timeout_ms"],
                "working_directory": parsed["workdir"], "env": null, "user": null});
            return json!({"id": id, "type": "local_shell_call", "status": status, "call_id": call_id, "action": action});
        }
        ToolKind::Function => {
            let arguments = match args {
                Some("") => "{}",
                args => args.unwrap_or(""),
            };
            json!({"id": id, "type": "function_call", "status": status, "name": meta.name, "arguments": arguments, "call_id": call_id})
        }
    };
    if !meta.namespace.is_empty() {
        item["namespace"] = meta.namespace.as_str().into();
    }
    item
}

fn id_prefix(kind: ToolKind) -> &'static str {
    match kind {
        ToolKind::Function => "fc_",
        ToolKind::Custom => "ctc_",
        ToolKind::LocalShell => "lsh_",
    }
}

/// Why an answer with this finish reason is not complete.
fn incomplete_reason(finish: &str) -> Option<&'static str> {
    match finish {
        "length" => Some("max_output_tokens"),
        "content_filter" => Some("content_filter"),
        _ => None,
    }
}

/// The status of an answer and its incomplete_details.
fn status(incomplete: Option<&str>) -> (&'static str, Value) {
    incomplete.map_or(("completed", Value::Null), |reason| ("incomplete", json!({"reason": reason})))
}

/// Converts a whole Chat Completion to a Responses object.
pub fn openai_response_to_responses(body: &[u8], tools: &ToolMetas) -> Result<Vec<u8>, String> {
    let mut answer = decode(body)?;
    let choice = first_of(&answer["choices"]);
    let msg = &choice["message"];
    let incomplete = incomplete_reason(text(&choice["finish_reason"]));
    let mut output = Vec::new();
    let reasoning = reasoning_of(msg);
    if !reasoning.is_empty() {
        output.push(json!({"id": new_id("rs_"), "type": "reasoning", "summary": [{"type": "summary_text", "text": reasoning}]}));
    }
    let said = content_text(&msg["content"]) + text(&msg["refusal"]);
    let calls = list(&msg["tool_calls"]);
    if !said.is_empty() || calls.is_empty() {
        output.push(json!({"id": new_id("msg_"), "type": "message", "status": "completed", "role": "assistant",
            "content": [{"type": "output_text", "text": said, "annotations": []}]}));
    }
    for call in calls {
        let args = text(&call["function"]["arguments"]);
        if incomplete.is_some() && !args_complete(args) {
            continue;
        }
        let id = match text(&call["id"]) {
            "" => new_id("call_"),
            id => id.to_owned(),
        };
        output.push(tool_item(tools, None, &id, text(&call["function"]["name"]), Some(args)));
    }
    let (status, details) = status(incomplete);
    let id = text(&answer["id"]);
    Ok(gojson::marshal(&json!({
        "id": format!("resp_{}", id.strip_prefix("chatcmpl-").unwrap_or(id)), "object": "response",
        "created_at": now(), "usage": responses_usage(&answer["usage"]), "model": take(&mut answer, "model"), "status": status,
        "incomplete_details": details, "output": output, "output_text": said,
    })))
}

/// Reads Chat Completions chunks and writes a Responses event stream. The Codex CLI builds its history and runs tools
/// from `response.output_item.done`, so every item goes through added, deltas and done.
pub fn openai_stream_to_responses(tools: ToolMetas) -> impl Stream + Send {
    Converter::new(ToResponses {
        tools,
        wire: Wire { id: new_id("resp_"), model: String::new(), created: now(), sequence: 0 },
        output: Vec::new(),
        reasoning: None,
        message: None,
        calls: Vec::new(),
        by_index: HashMap::new(),
        usage: Value::Null,
        finish_reason: String::new(),
        started: false,
        ended: false,
    })
}

struct ToResponses {
    tools: ToolMetas,
    wire: Wire,
    /// The complete items. The place of an item that is still open, or that was dropped, is empty.
    output: Vec<Option<Value>>,
    reasoning: Option<TextItem>,
    message: Option<TextItem>,
    calls: Vec<ToolCall>,
    /// The index that OpenAI gave a call → its place in `calls`.
    by_index: HashMap<i64, usize>,
    usage: Value,
    finish_reason: String,
    started: bool,
    ended: bool,
}

struct TextItem {
    id: String,
    index: usize,
    text: String,
}

struct ToolCall {
    id: String,
    call_id: String,
    name: String,
    args: String,
    index: usize,
    kind: ToolKind,
    done: bool,
}

/// What the events of one answer share.
struct Wire {
    id: String,
    model: String,
    created: i64,
    sequence: u64,
}

/// An event with a piece of text. The fields are in byte order.
#[derive(Serialize)]
struct Delta<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    content_index: Option<u8>,
    delta: &'a str,
    item_id: &'a str,
    output_index: usize,
    sequence_number: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    summary_index: Option<u8>,
    r#type: &'a str,
}

impl Wire {
    fn next(&mut self) -> u64 {
        self.sequence += 1;
        self.sequence - 1
    }

    fn send(&mut self, typ: &str, mut event: Value, out: &mut Vec<u8>) {
        event["type"] = typ.into();
        event["sequence_number"] = self.next().into();
        write_event(out, typ, &event);
    }

    fn delta(&mut self, typ: &str, (item_id, output_index): (&str, usize), delta: &str, out: &mut Vec<u8>) {
        let content_index = (typ == "response.output_text.delta").then_some(0);
        let summary_index = (typ == "response.reasoning_summary_text.delta").then_some(0);
        let sequence_number = self.next();
        write_event(out, typ, &Delta { content_index, delta, item_id, output_index, sequence_number, summary_index, r#type: typ });
    }

    fn snapshot(&self, status: &str, output: Vec<Value>) -> Value {
        json!({"id": self.id, "object": "response", "created_at": self.created, "model": self.model, "status": status,
            "output": output, "parallel_tool_calls": true, "tool_choice": "auto", "tools": []})
    }
}

impl ToResponses {
    /// Keeps the place of the next output item.
    fn place(&mut self) -> usize {
        self.output.push(None);
        self.output.len() - 1
    }

    fn start(&mut self, out: &mut Vec<u8>) {
        if !std::mem::replace(&mut self.started, true) {
            for typ in ["response.created", "response.in_progress"] {
                let response = self.wire.snapshot("in_progress", Vec::new());
                self.wire.send(typ, json!({"response": response}), out);
            }
        }
    }

    fn item_done(&mut self, index: usize, item: Value, out: &mut Vec<u8>) {
        self.wire.send("response.output_item.done", json!({"output_index": index, "item": item}), out);
        self.output[index] = Some(item);
    }

    fn close_reasoning(&mut self, out: &mut Vec<u8>) {
        let Some(TextItem { id, index, text }) = self.reasoning.take() else { return };
        let part = json!({"type": "summary_text", "text": text});
        let event = |key: &str, value: &Value| json!({"item_id": id, "output_index": index, "summary_index": 0, key: value});
        self.wire.send("response.reasoning_summary_text.done", event("text", &part["text"]), out);
        self.wire.send("response.reasoning_summary_part.done", event("part", &part), out);
        self.item_done(index, json!({"id": id, "type": "reasoning", "summary": [part]}), out);
    }

    fn close_message(&mut self, out: &mut Vec<u8>) {
        let Some(TextItem { id, index, text }) = self.message.take() else { return };
        let part = json!({"type": "output_text", "text": text, "annotations": []});
        let event = |key: &str, value: &Value| json!({"item_id": id, "output_index": index, "content_index": 0, key: value});
        self.wire.send("response.output_text.done", event("text", &part["text"]), out);
        self.wire.send("response.content_part.done", event("part", &part), out);
        let item = json!({"id": id, "type": "message", "status": "completed", "role": "assistant", "content": [part]});
        self.item_done(index, item, out);
    }

    fn close_calls(&mut self, out: &mut Vec<u8>) {
        for at in 0..self.calls.len() {
            let call = &mut self.calls[at];
            if std::mem::replace(&mut call.done, true) {
                continue;
            }
            let item = tool_item(&self.tools, Some(&call.id), &call.call_id, &call.name, Some(&call.args));
            let index = call.index;
            if call.kind == ToolKind::Function {
                let event = json!({"item_id": call.id, "output_index": index, "arguments": item["arguments"]});
                self.wire.send("response.function_call_arguments.done", event, out);
            }
            self.item_done(index, item, out);
        }
    }

    fn think(&mut self, delta: &str, out: &mut Vec<u8>) {
        if self.reasoning.is_none() {
            self.close_message(out);
            self.close_calls(out);
            let (id, index) = (new_id("rs_"), self.place());
            let item = json!({"id": id, "type": "reasoning", "summary": []});
            self.wire.send("response.output_item.added", json!({"output_index": index, "item": item}), out);
            let part = json!({"type": "summary_text", "text": ""});
            let event = json!({"item_id": id, "output_index": index, "summary_index": 0, "part": part});
            self.wire.send("response.reasoning_summary_part.added", event, out);
            self.reasoning = Some(TextItem { id, index, text: String::new() });
        }
        if let Some(item) = &mut self.reasoning {
            item.text.push_str(delta);
            self.wire.delta("response.reasoning_summary_text.delta", (&item.id, item.index), delta, out);
        }
    }

    fn say(&mut self, delta: &str, out: &mut Vec<u8>) {
        if self.message.is_none() {
            self.close_reasoning(out);
            self.close_calls(out);
            let (id, index) = (new_id("msg_"), self.place());
            let item = json!({"id": id, "type": "message", "status": "in_progress", "role": "assistant", "content": []});
            self.wire.send("response.output_item.added", json!({"output_index": index, "item": item}), out);
            let part = json!({"type": "output_text", "text": "", "annotations": []});
            let event = json!({"item_id": id, "output_index": index, "content_index": 0, "part": part});
            self.wire.send("response.content_part.added", event, out);
            self.message = Some(TextItem { id, index, text: String::new() });
        }
        if let Some(item) = &mut self.message {
            item.text.push_str(delta);
            self.wire.delta("response.output_text.delta", (&item.id, item.index), delta, out);
        }
    }

    fn open_call(&mut self, part: &Value, out: &mut Vec<u8>) -> usize {
        self.close_reasoning(out);
        self.close_message(out);
        let name = text(&part["function"]["name"]).to_owned();
        let kind = self.tools.get(&name).map_or(ToolKind::Function, |meta| meta.kind);
        let call_id = match text(&part["id"]) {
            "" => new_id("call_"),
            id => id.to_owned(),
        };
        let (id, index) = (new_id(id_prefix(kind)), self.place());
        if kind != ToolKind::LocalShell {
            let item = tool_item(&self.tools, Some(&id), &call_id, &name, None);
            self.wire.send("response.output_item.added", json!({"output_index": index, "item": item}), out);
        }
        self.calls.push(ToolCall { id, call_id, name, args: String::new(), index, kind, done: false });
        self.calls.len() - 1
    }

    fn call(&mut self, part: &Value, out: &mut Vec<u8>) {
        let key = num(&part["index"]);
        let at = match self.by_index.get(&key) {
            Some(at) => *at,
            None => {
                let at = self.open_call(part, out);
                self.by_index.insert(key, at);
                at
            }
        };
        let call = &mut self.calls[at];
        if call.name.is_empty() {
            call.name.push_str(text(&part["function"]["name"]));
        }
        let args = text(&part["function"]["arguments"]);
        if !args.is_empty() && !call.done {
            call.args.push_str(args);
            if call.kind == ToolKind::Function {
                self.wire.delta("response.function_call_arguments.delta", (&call.id, call.index), args, out);
            }
        }
    }

    fn finish(&mut self, out: &mut Vec<u8>) {
        self.start(out);
        self.close_reasoning(out);
        self.close_message(out);
        let incomplete = incomplete_reason(&self.finish_reason);
        if incomplete.is_some() {
            for call in &mut self.calls {
                call.done |= !args_complete(&call.args);
            }
        }
        self.close_calls(out);
        let (status, details) = status(incomplete);
        self.end_with("response.completed", status, json!({"incomplete_details": details, "usage": responses_usage(&self.usage)}), out);
    }

    fn fail(&mut self, message: &str, out: &mut Vec<u8>) {
        self.start(out);
        self.end_with("response.failed", "failed", json!({"error": {"code": "server_error", "message": message}}), out);
    }

    fn end_with(&mut self, typ: &str, status: &str, mut more: Value, out: &mut Vec<u8>) {
        let output = std::mem::take(&mut self.output).into_iter().flatten().collect();
        let mut response = self.wire.snapshot(status, output);
        if let (Some(response), Some(more)) = (response.as_object_mut(), more.as_object_mut()) {
            response.append(more);
        }
        self.wire.send(typ, json!({"response": response}), out);
        self.ended = true;
    }
}

impl Handler for ToResponses {
    fn event(&mut self, _: &str, data: &[u8], out: &mut Vec<u8>) -> bool {
        if is_done(data) {
            self.finish(out);
            return false;
        }
        let Ok(mut chunk) = decode(data) else { return true };
        let err = &chunk["error"];
        if !err.is_null() {
            let message = match text(&err["message"]) {
                "" => text(err),
                message => message,
            };
            self.fail(message, out);
            return false;
        }
        if self.wire.model.is_empty() {
            self.wire.model.push_str(text(&chunk["model"]));
        }
        self.start(out);
        if chunk["usage"].is_object() {
            self.usage = chunk["usage"].take();
        }
        let choice = first_of(&chunk["choices"]);
        let delta = &choice["delta"];
        let reasoning = reasoning_of(delta);
        if !reasoning.is_empty() {
            self.think(&reasoning, out);
        }
        let said = match (text(&delta["content"]), text(&delta["refusal"])) {
            (content, "") => Cow::from(content),
            (content, refusal) => format!("{content}{refusal}").into(),
        };
        if !said.is_empty() {
            self.say(&said, out);
        }
        for part in list(&delta["tool_calls"]) {
            self.call(part, out);
        }
        let finish = text(&choice["finish_reason"]);
        if !finish.is_empty() {
            finish.clone_into(&mut self.finish_reason);
        }
        true
    }

    fn end(&mut self, error: Option<&str>, out: &mut Vec<u8>) {
        match error {
            _ if self.ended => {}
            Some(error) => self.fail(&format!("upstream stream ended early: {error}"), out),
            // A clean end with no finish reason and no [DONE] is a cut stream, not an answer.
            None if self.finish_reason.is_empty() => self.fail("upstream stream ended without a finish reason", out),
            None => self.finish(out),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stream::testing::{converted, sse};

    fn events(tools: &ToolMetas, chunks: &[&str]) -> Vec<Value> {
        let out = converted(|| openai_stream_to_responses(tools.clone()), &sse(chunks), None);
        let data = out.lines().filter_map(|line| line.strip_prefix("data: "));
        let all: Vec<_> = data.map(|data| gojson::parse(data.as_bytes()).unwrap()).collect();
        for (i, event) in all.iter().enumerate() {
            assert_eq!(event["sequence_number"], i);
            assert!(out.contains(&format!("event: {}\ndata: ", text(&event["type"]))));
        }
        all
    }

    fn done(all: &[Value]) -> Vec<&Value> {
        all.iter().filter(|event| event["type"] == "response.output_item.done").map(|event| &event["item"]).collect()
    }

    #[test]
    fn each_item_is_added_streamed_and_done() {
        let meta = |kind, name: &str, namespace: &str| ToolMeta { kind, name: name.into(), namespace: namespace.into() };
        let tools = ToolMetas::from([
            ("mcp__db__connect".to_owned(), meta(ToolKind::Function, "connect", "mcp__db")),
            ("apply_patch".to_owned(), meta(ToolKind::Custom, "apply_patch", "")),
            ("local_shell".to_owned(), meta(ToolKind::LocalShell, "local_shell", "")),
        ]);
        let all = events(
            &tools,
            &[
                r#"{"model":"m","choices":[{"delta":{"role":"assistant","reasoning_content":"think"}}]}"#,
                r#"{"choices":[{"delta":{"content":"Hel"}}]}"#,
                r#"{"choices":[{"delta":{"content":"lo"}}]}"#,
                r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c9","function":{"name":"mcp__db__connect","arguments":"{\"db\""}}]}}]}"#,
                r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":":\"y\"}"}}]}}]}"#,
                // A model puts raw line feeds in the string.
                r#"{"choices":[{"delta":{"tool_calls":[{"index":1,"id":"c10","function":{"name":"apply_patch","arguments":"{\"input\":\"*** Begin\n\"}"}}]}}]}"#,
                r#"{"choices":[{"delta":{"tool_calls":[{"index":2,"id":"c11","function":{"name":"local_shell","arguments":"{\"command\":\"ls\"}"}}]}}]}"#,
                r#"{"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#,
                r#"{"choices":[],"usage":{"prompt_tokens":10,"completion_tokens":5,"prompt_tokens_details":{"cached_tokens":4}}}"#,
                "[DONE]",
            ],
        );
        let types: Vec<_> = all.iter().map(|event| text(&event["type"]).trim_start_matches("response.")).collect();
        assert_eq!(
            types,
            [
                "created",
                "in_progress",
                "output_item.added",
                "reasoning_summary_part.added",
                "reasoning_summary_text.delta",
                "reasoning_summary_text.done",
                "reasoning_summary_part.done",
                "output_item.done",
                "output_item.added",
                "content_part.added",
                "output_text.delta",
                "output_text.delta",
                "output_text.done",
                "content_part.done",
                "output_item.done",
                "output_item.added",
                "function_call_arguments.delta",
                "function_call_arguments.delta",
                "output_item.added",
                "function_call_arguments.done",
                "output_item.done",
                "output_item.done",
                "output_item.done",
                "completed",
            ]
        );
        let items = json!([
            {"id": "rs_ID", "type": "reasoning", "summary": [{"type": "summary_text", "text": "think"}]},
            {"id": "msg_ID", "type": "message", "status": "completed", "role": "assistant", "content": [{"type": "output_text", "text": "Hello", "annotations": []}]},
            {"id": "fc_ID", "type": "function_call", "status": "completed", "name": "connect", "namespace": "mcp__db", "arguments": r#"{"db":"y"}"#, "call_id": "c9"},
            {"id": "ctc_ID", "type": "custom_tool_call", "status": "completed", "call_id": "c10", "name": "apply_patch", "input": "*** Begin\n"},
            {"id": "lsh_ID", "type": "local_shell_call", "status": "completed", "call_id": "c11", "action": {"type": "exec",
                "command": ["bash", "-lc", "ls"], "timeout_ms": null, "working_directory": null, "env": null, "user": null}},
        ]);
        assert_eq!(json!(done(&all)), items);
        let last = &all[all.len() - 1]["response"];
        assert_eq!((&last["output"], &last["status"], &last["usage"]["total_tokens"]), (&items, &json!("completed"), &json!(15)));
    }

    #[test]
    fn a_call_that_was_cut_is_not_done() {
        for (finish, args, reason, calls) in [
            ("length", r#"{\"a\":"#, "max_output_tokens", 0),
            ("length", r#"{\"a\":1}"#, "max_output_tokens", 1),
            ("content_filter", r#"{\"a\":"#, "content_filter", 0),
            ("content_filter", r#"{\"a\":1}"#, "content_filter", 1),
        ] {
            let call = format!(r#"[{{"index":0,"id":"c","function":{{"name":"f","arguments":"{args}"}}}}]"#);
            let all = events(
                &ToolMetas::new(),
                &[
                    &format!(r#"{{"choices":[{{"delta":{{"tool_calls":{call}}}}}]}}"#),
                    &format!(r#"{{"choices":[{{"delta":{{}},"finish_reason":"{finish}"}}]}}"#),
                ],
            );
            let last = &all[all.len() - 1]["response"];
            assert_eq!((&last["status"], &last["incomplete_details"]), (&json!("incomplete"), &json!({"reason": reason})));
            assert_eq!((done(&all).len(), list(&last["output"]).len()), (calls, calls), "{finish} {args}");

            let whole = format!(r#"{{"choices":[{{"message":{{"tool_calls":{call}}},"finish_reason":"{finish}"}}]}}"#);
            let whole = gojson::parse(&openai_response_to_responses(whole.as_bytes(), &ToolMetas::new()).unwrap()).unwrap();
            assert_eq!((list(&whole["output"]).len(), &whole["incomplete_details"]["reason"]), (calls, &json!(reason)));
        }
    }

    #[test]
    fn a_failed_or_cut_stream_is_not_completed() {
        let said = r#"{"model":"m","choices":[{"delta":{"content":"The answer is "}}]}"#;
        for (last, want) in [
            (r#"{"error":{"message":"quota"}}"#, "quota"),
            (r#"{"error":"gone"}"#, "gone"),
            ("{}", "upstream stream ended without a finish reason"),
        ] {
            let all = events(&ToolMetas::new(), &[said, last]);
            let end = &all[all.len() - 1];
            assert_eq!(end["type"], "response.failed");
            assert_eq!(end["response"]["error"], json!({"code": "server_error", "message": want}));
        }
    }
}
