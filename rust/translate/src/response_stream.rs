//! Streamed answers between Messages and Chat Completions.

use std::collections::HashMap;

use intact_core::gojson::{marshal_string, text};
use serde::Serialize;
use serde_json::{Value, json};

use crate::common::{Stream, decode, list, num, take};
use crate::request::parse_args;
use crate::response::{
    Reply, anthropic_usage, finish_reason, first_of, message_id, openai_usage, reasoning_of, settle_stop, stop_reason, tool_id,
};
use crate::response_error::anthropic_error_type;
use crate::stream::{Chunks, Converter, Handler, Pairs, is_done, write_data, write_error, write_event};
use crate::websearch::with_search_usage;

/// Reads a Messages event stream and writes the equivalent Chat Completions chunks.
pub fn anthropic_stream_to_openai() -> impl Stream + Send {
    Converter::new(FromAnthropic { chunks: Chunks::new(), tools: HashMap::new(), usage: Value::Null, finish: "", stopped: false })
}

struct FromAnthropic {
    chunks: Chunks,
    /// The index of a content block → the index of its tool call.
    tools: HashMap<i64, usize>,
    usage: Value,
    finish: &'static str,
    stopped: bool,
}

impl Handler for FromAnthropic {
    fn event(&mut self, _: &str, data: &[u8], out: &mut Vec<u8>) -> bool {
        let Ok(mut event) = decode(data) else { return true };
        match text(&event["type"]) {
            "message_start" => {
                let msg = &mut event["message"];
                self.chunks.model = text(&msg["model"]).to_owned();
                self.usage = if msg["usage"].is_object() { msg["usage"].take() } else { Value::Null };
                self.chunks.start(out);
            }
            "content_block_start" => {
                let block = &event["content_block"];
                if text(&block["type"]) == "tool_use" {
                    let index = self.tools.len();
                    self.tools.insert(num(&event["index"]), index);
                    let function = json!({"name": block["name"], "arguments": ""});
                    let call = json!({"index": index, "id": block["id"], "type": "function", "function": function});
                    self.chunks.delta(out, "tool_calls", &[call]);
                }
            }
            "content_block_delta" => {
                let delta = &event["delta"];
                match text(&delta["type"]) {
                    "text_delta" => self.chunks.delta(out, "content", &delta["text"]),
                    "thinking_delta" => self.chunks.delta(out, "reasoning_content", &delta["thinking"]),
                    "input_json_delta" => {
                        let index = self.tools.get(&num(&event["index"])).copied().unwrap_or(0);
                        self.chunks.arguments(out, index, &delta["partial_json"]);
                    }
                    _ => {}
                }
            }
            "message_delta" => {
                let finish = finish_reason(text(&event["delta"]["stop_reason"]));
                if !finish.is_empty() {
                    self.finish = finish;
                }
                if let Value::Object(new) = take(&mut event, "usage") {
                    match &mut self.usage {
                        Value::Object(usage) => usage.extend(new),
                        usage => *usage = new.into(),
                    }
                }
            }
            "message_stop" => {
                self.stopped = true;
                let finish = if self.finish.is_empty() { "stop" } else { self.finish };
                let usage = self.usage.is_object().then(|| openai_usage(&self.usage));
                self.chunks.finish(out, finish, usage.as_ref());
                return false;
            }
            "error" => {
                self.stopped = true;
                let err = Some(&event["error"]).filter(|err| err.is_object());
                write_data(out, &Pairs([("error", err)]));
                return false;
            }
            _ => {}
        }
        true
    }

    fn end(&mut self, error: Option<&str>, out: &mut Vec<u8>) {
        if let Some(error) = error.or((!self.stopped).then_some("no message_stop")) {
            write_error(out, &format!("upstream stream ended early: {error}"));
        }
    }
}

/// Reads Chat Completions chunks and writes the equivalent Messages event stream.
pub fn openai_stream_to_anthropic(reply: Reply) -> impl Stream + Send {
    Converter::new(ToAnthropic {
        reply,
        started: false,
        block: None,
        next: 0,
        tools: Vec::new(),
        by_index: HashMap::new(),
        last_tool: -1,
        stop: "",
        usage: None,
        done: false,
    })
}

struct ToAnthropic {
    reply: Reply,
    started: bool,
    /// The kind of the content block that is open.
    block: Option<&'static str>,
    /// The index of the next content block. An open block has the one before it.
    next: usize,
    /// Tool calls are kept until the end and sent as whole blocks. Anthropic allows one open content block at a time,
    /// so a second tool call would close the first, and the arguments that still come for it would be lost.
    tools: Vec<ToolCall>,
    /// The index that OpenAI gave a call → its place in `tools`.
    by_index: HashMap<i64, usize>,
    last_tool: i64,
    stop: &'static str,
    usage: Option<Value>,
    done: bool,
}

#[derive(Default)]
struct ToolCall {
    id: String,
    name: String,
    args: String,
}

#[derive(Serialize)]
struct BlockDelta<'a> {
    delta: Pairs<'a, &'a str, 2>,
    index: usize,
    r#type: &'static str,
}

impl ToAnthropic {
    fn start(&mut self, id: &str, model: &str, out: &mut Vec<u8>) {
        if self.started {
            return;
        }
        self.started = true;
        let model = if self.reply.model.is_empty() { model } else { &self.reply.model };
        let message = json!({
            "id": message_id(id), "type": "message", "role": "assistant", "model": model, "content": [],
            "stop_reason": null, "stop_sequence": null, "usage": {"input_tokens": self.reply.input_tokens, "output_tokens": 0},
        });
        write_event(out, "message_start", &json!({"type": "message_start", "message": message}));
        write_event(out, "ping", &json!({"type": "ping"}));
    }

    /// Sends a delta with one text for the open block. The key comes before "type" in byte order.
    fn delta(&self, key: &str, value: &str, kind: &str, out: &mut Vec<u8>) {
        let delta = Pairs([(key, value), ("type", kind)]);
        write_event(out, "content_block_delta", &BlockDelta { delta, index: self.next - 1, r#type: "content_block_delta" });
    }

    fn close_block(&mut self, out: &mut Vec<u8>) {
        let Some(kind) = self.block.take() else { return };
        if kind == "thinking" {
            self.delta("signature", "", "signature_delta", out);
        }
        write_event(out, "content_block_stop", &json!({"type": "content_block_stop", "index": self.next - 1}));
    }

    fn open(&mut self, kind: &'static str, block: Value, out: &mut Vec<u8>) {
        self.close_block(out);
        self.block = Some(kind);
        write_event(out, "content_block_start", &json!({"type": "content_block_start", "index": self.next, "content_block": block}));
        self.next += 1;
    }

    /// Writes the search that intact ran, in the order Anthropic's servers would have sent it. The call streams its
    /// input like any tool use, and the result comes whole.
    fn search_blocks(&mut self, out: &mut Vec<u8>) {
        let Some(search) = &self.reply.search else { return };
        let (mut call, result) = search.blocks();
        let input = marshal_string(&call["input"]);
        call["input"] = json!({});
        self.open("search", call, out);
        self.delta("partial_json", &input, "input_json_delta", out);
        self.open("search_result", result, out);
        self.close_block(out);
    }

    /// Finds the call that a fragment belongs to. A fragment with no index belongs to the call before it, unless it
    /// names a new id.
    fn tool(&mut self, call: &Value) -> &mut ToolCall {
        let mut index = num(&call["index"]);
        if call["index"].is_null() {
            index = self.last_tool.max(0);
            let id = text(&call["id"]);
            let known = self.by_index.get(&index).map_or("", |&at| &self.tools[at].id);
            if !id.is_empty() && !known.is_empty() && known != id {
                index = self.tools.len() as i64;
            }
        }
        self.last_tool = index;
        let at = *self.by_index.entry(index).or_insert(self.tools.len());
        if at == self.tools.len() {
            self.tools.push(ToolCall::default());
        }
        &mut self.tools[at]
    }

    fn fragment(&mut self, call: &Value, function: &Value) {
        let tool = self.tool(call);
        for (known, new) in [(&mut tool.id, text(&call["id"])), (&mut tool.name, text(&function["name"]))] {
            if !new.is_empty() {
                new.clone_into(known);
            }
        }
        tool.args.push_str(text(&function["arguments"]));
    }

    fn finish(&mut self, out: &mut Vec<u8>) {
        self.done = true;
        self.start("", "", out);
        self.close_block(out);
        self.search_blocks(out);
        let tools = std::mem::take(&mut self.tools);
        for tool in &tools {
            let name = self.reply.tools.to_client(&tool.name);
            self.open("tool", json!({"type": "tool_use", "id": tool_id(&tool.id), "name": name, "input": {}}), out);
            // A stream with broken arguments gives the same object as a whole answer, not a parse error later.
            self.delta("partial_json", &marshal_string(&parse_args(&tool.args)), "input_json_delta", out);
        }
        self.close_block(out);
        let stop = settle_stop(self.stop, !tools.is_empty());
        let usage = self.usage.as_ref().map_or_else(|| json!({"output_tokens": 0}), anthropic_usage);
        let usage = with_search_usage(usage, self.reply.search.as_deref());
        let delta = json!({"stop_reason": stop, "stop_sequence": null});
        write_event(out, "message_delta", &json!({"type": "message_delta", "delta": delta, "usage": usage}));
        write_event(out, "message_stop", &json!({"type": "message_stop"}));
    }

    fn fail(&mut self, typ: &str, message: &str, out: &mut Vec<u8>) {
        self.done = true;
        self.start("", "", out);
        write_event(out, "error", &json!({"type": "error", "error": {"type": typ, "message": message}}));
    }
}

impl Handler for ToAnthropic {
    fn event(&mut self, _: &str, data: &[u8], out: &mut Vec<u8>) -> bool {
        if is_done(data) {
            self.finish(out);
            return false;
        }
        let Ok(mut chunk) = decode(data) else { return true };
        let err = &chunk["error"];
        if err.is_object() {
            self.fail(anthropic_error_type(0, text(&err["type"])), text(&err["message"]), out);
            return false;
        }
        self.start(text(&chunk["id"]), text(&chunk["model"]), out);
        if chunk["usage"].is_object() {
            self.usage = Some(chunk["usage"].take());
        }
        let choice = first_of(&chunk["choices"]);
        let delta = &choice["delta"];
        if self.reply.thinking {
            let reasoning = reasoning_of(delta);
            if !reasoning.is_empty() {
                if self.block != Some("thinking") {
                    self.open("thinking", json!({"type": "thinking", "thinking": "", "signature": ""}), out);
                }
                self.delta("thinking", &reasoning, "thinking_delta", out);
            }
        }
        let (content, refusal) = (text(&delta["content"]), text(&delta["refusal"]));
        if !content.is_empty() || !refusal.is_empty() {
            if self.block != Some("text") {
                self.open("text", json!({"type": "text", "text": ""}), out);
            }
            let both;
            let said = if refusal.is_empty() {
                content
            } else {
                both = format!("{content}{refusal}");
                &both
            };
            self.delta("text", said, "text_delta", out);
        }
        for call in list(&delta["tool_calls"]) {
            self.fragment(call, &call["function"]);
        }
        if delta["function_call"].is_object() {
            self.fragment(&json!({"index": 0}), &delta["function_call"]);
        }
        let stop = stop_reason(text(&choice["finish_reason"]));
        if !stop.is_empty() {
            self.stop = stop;
        }
        true
    }

    fn end(&mut self, error: Option<&str>, out: &mut Vec<u8>) {
        if self.done {
            return;
        }
        // A stream that ended without [DONE] and without a finish reason was cut. The caller must not take a part of
        // the text, or half a tool call, for a finished answer.
        match error {
            Some(error) => self.fail("api_error", &format!("upstream stream ended early: {error}"), out),
            None if self.stop.is_empty() => self.fail("api_error", "upstream stream ended early", out),
            None => self.finish(out),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stream::testing::{converted, sse};
    use crate::websearch::{WebResult, WebSearch};

    fn to_anthropic(events: &[&str], reply: &Reply, error: Option<&str>) -> String {
        converted(|| openai_stream_to_anthropic(reply.clone()), &sse(events), error)
    }

    #[test]
    fn blocks_open_one_after_the_other() {
        let events = [
            r#"{"id":"chatcmpl-1","model":"up","choices":[{"delta":{"role":"assistant","reasoning":"hm"}}]}"#,
            r#"{"choices":[{"delta":{"content":"Chào "}}]}"#,
            r#"{"choices":[{"delta":{"content":"<b>"}}]}"#,
            // Two calls at once, with the arguments of the first one after the start of the second.
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"a:0","function":{"name":"f","arguments":"{\"x\""}},{"index":1,"function":{"name":"g"}}]}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":":1.0}"}},{"index":1,"function":{"arguments":"{bad"}}]}}]}"#,
            r#"{"choices":[{"delta":{},"finish_reason":"stop"}]}"#,
            r#"{"choices":[],"usage":{"prompt_tokens":9,"completion_tokens":2,"prompt_tokens_details":{"cached_tokens":4}}}"#,
            "[DONE]",
        ];
        let reply = Reply { model: "zen/up".into(), input_tokens: 42, thinking: true, ..Reply::default() };
        let want = r#"event: message_start
data: {"message":{"content":[],"id":"msg_1","model":"zen/up","role":"assistant","stop_reason":null,"stop_sequence":null,"type":"message","usage":{"input_tokens":42,"output_tokens":0}},"type":"message_start"}

event: ping
data: {"type":"ping"}

event: content_block_start
data: {"content_block":{"signature":"","thinking":"","type":"thinking"},"index":0,"type":"content_block_start"}

event: content_block_delta
data: {"delta":{"thinking":"hm","type":"thinking_delta"},"index":0,"type":"content_block_delta"}

event: content_block_delta
data: {"delta":{"signature":"","type":"signature_delta"},"index":0,"type":"content_block_delta"}

event: content_block_stop
data: {"index":0,"type":"content_block_stop"}

event: content_block_start
data: {"content_block":{"text":"","type":"text"},"index":1,"type":"content_block_start"}

event: content_block_delta
data: {"delta":{"text":"Chào ","type":"text_delta"},"index":1,"type":"content_block_delta"}

event: content_block_delta
data: {"delta":{"text":"\u003cb\u003e","type":"text_delta"},"index":1,"type":"content_block_delta"}

event: content_block_stop
data: {"index":1,"type":"content_block_stop"}

event: content_block_start
data: {"content_block":{"id":"a_0_HASH","input":{},"name":"f","type":"tool_use"},"index":2,"type":"content_block_start"}

event: content_block_delta
data: {"delta":{"partial_json":"{\"x\":1.0}","type":"input_json_delta"},"index":2,"type":"content_block_delta"}

event: content_block_stop
data: {"index":2,"type":"content_block_stop"}

event: content_block_start
data: {"content_block":{"id":"toolu_ID","input":{},"name":"g","type":"tool_use"},"index":3,"type":"content_block_start"}

event: content_block_delta
data: {"delta":{"partial_json":"{}","type":"input_json_delta"},"index":3,"type":"content_block_delta"}

event: content_block_stop
data: {"index":3,"type":"content_block_stop"}

event: message_delta
data: {"delta":{"stop_reason":"tool_use","stop_sequence":null},"type":"message_delta","usage":{"cache_read_input_tokens":4,"input_tokens":5,"output_tokens":2}}

event: message_stop
data: {"type":"message_stop"}

"#;
        assert_eq!(to_anthropic(&events, &reply, None), want.replace("a_0_HASH", &tool_id("a:0")));
        assert!(!to_anthropic(&events, &Reply::default(), None).contains("thinking"));
    }

    #[test]
    fn a_cut_or_failed_stream_does_not_stop_as_an_answer() {
        let said = r#"{"id":"c","choices":[{"delta":{"content":"par"}}]}"#;
        let finished = r#"{"id":"c","choices":[{"delta":{},"finish_reason":"stop"}]}"#;
        let limited = r#"{"error":{"type":"rate_limit_exceeded","message":"slow"}}"#;
        for (events, error, want) in [
            (vec![said], None, r#"{"message":"upstream stream ended early","type":"api_error"}"#),
            (vec![said, finished], Some("reset"), r#"{"message":"upstream stream ended early: reset","type":"api_error"}"#),
            (vec![said, limited, "[DONE]"], None, r#"{"message":"slow","type":"rate_limit_error"}"#),
        ] {
            let out = to_anthropic(&events, &Reply::default(), error);
            assert!(out.ends_with(&format!("event: error\ndata: {{\"error\":{want},\"type\":\"error\"}}\n\n")), "{out}");
            assert!(!out.contains("message_stop"));
        }
        assert!(to_anthropic(&[said, finished], &Reply::default(), None).contains(r#""stop_reason":"end_turn""#));
    }

    #[test]
    fn a_search_leaves_as_the_blocks_of_the_hosted_tool() {
        let results = vec![WebResult { title: "T".into(), url: "u".into(), snippet: "s".into(), age: String::new() }];
        let search = Some(WebSearch { query: "q".into(), results, failure: String::new() }.into());
        let out = to_anthropic(&["[DONE]"], &Reply { search, ..Reply::default() }, None);
        for want in [
            r#""content_block":{"id":"srvtoolu_ID","input":{},"name":"web_search","type":"server_tool_use"}"#,
            r#""partial_json":"{\"query\":\"q\"}""#,
            r#""content":[{"encrypted_content":"s","page_age":null,"title":"T","type":"web_search_result","url":"u"}],"tool_use_id":"srvtoolu_ID""#,
            r#""usage":{"output_tokens":0,"server_tool_use":{"web_search_requests":1}}"#,
        ] {
            assert!(out.contains(want), "{want} is not in {out}");
        }
    }

    #[test]
    fn a_messages_stream_becomes_chunks() {
        let events = [
            r#"{"type":"message_start","message":{"id":"msg_1","model":"claude","usage":{"input_tokens":7,"cache_read_input_tokens":3}}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"hm"}}"#,
            r#"{"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"Hel"}}"#,
            r#"{"type":"content_block_start","index":2,"content_block":{"type":"tool_use","id":"t","name":"f"}}"#,
            r#"{"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"{}"}}"#,
            r#"{"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":4}}"#,
            r#"{"type":"message_stop"}"#,
        ];
        let run = |events: &[&str], error| converted(anthropic_stream_to_openai, &sse(events), error);
        let chunk = |delta: &str, finish: &str, usage: &str| {
            let choice = format!(r#"[{{"delta":{delta},"finish_reason":{finish},"index":0}}]"#);
            format!(
                "data: {{\"choices\":{choice},\"created\":0,\"id\":\"chatcmpl-ID\",\"model\":\"claude\",\"object\":\"chat.completion.chunk\"{usage}}}\n\n"
            )
        };
        let usage = r#","usage":{"completion_tokens":4,"prompt_tokens":10,"prompt_tokens_details":{"cached_tokens":3},"total_tokens":14}"#;
        let want = [
            chunk(r#"{"content":"","role":"assistant"}"#, "null", ""),
            chunk(r#"{"reasoning_content":"hm"}"#, "null", ""),
            chunk(r#"{"content":"Hel"}"#, "null", ""),
            chunk(r#"{"tool_calls":[{"function":{"arguments":"","name":"f"},"id":"t","index":0,"type":"function"}]}"#, "null", ""),
            chunk(r#"{"tool_calls":[{"function":{"arguments":"{}"},"index":0}]}"#, "null", ""),
            chunk("{}", r#""tool_calls""#, usage),
            "data: [DONE]\n\n".to_owned(),
        ];
        assert_eq!(run(&events, None), want.concat());
        for (error, why) in [(None, "no message_stop"), (Some("reset"), "reset")] {
            let end = format!("data: {{\"error\":{{\"message\":\"upstream stream ended early: {why}\",\"type\":\"api_error\"}}}}\n\n");
            assert_eq!(run(&events[..6], error), want[..5].concat() + &end);
        }
    }
}
