//! A streamed Chat Completions answer as one body.

use std::collections::BTreeMap;

use intact_core::gojson::{self, text};
use serde_json::{Value, json};

use crate::common::{Stream, decode, list, new_id, now, num};
use crate::response::{first_of, reasoning_of};
use crate::stream::{Converter, Handler, is_done};

/// The highest tool_calls index a stream may use. The index comes from the upstream, so a larger or a negative one is
/// dropped, and never merged into another call.
const MAX_TOOL_CALL_INDEX: i64 = 127;

/// Reads Chat Completions chunks and gives the one chat.completion they add up to. An upstream that only streams can
/// still answer a caller that asked for a whole response.
pub struct OpenAiCollector(Converter<Answer>);

#[derive(Default)]
struct Answer {
    id: String,
    model: String,
    content: String,
    reasoning: String,
    calls: BTreeMap<i64, ToolCall>,
    finish: String,
    usage: Value,
    error: Value,
    saw_done: bool,
    /// Why the stream was cut.
    cut: Option<String>,
}

#[derive(Default)]
struct ToolCall {
    id: String,
    name: String,
    args: String,
}

impl Default for OpenAiCollector {
    fn default() -> Self {
        Self(Converter::new(Answer::default()))
    }
}

impl OpenAiCollector {
    pub fn push(&mut self, bytes: &[u8]) {
        self.0.push(bytes, &mut Vec::new());
    }

    /// The answer is complete although the upstream can still be open.
    pub fn over(&self) -> bool {
        self.0.over()
    }

    /// The answer, or an error body for a stream that failed or was cut.
    pub fn finish(mut self, error: Option<&str>) -> Vec<u8> {
        self.0.finish(error, &mut Vec::new());
        gojson::marshal(&self.0.handler.body())
    }
}

/// Collects a complete stream.
pub fn collect_openai_stream(stream: &[u8]) -> Vec<u8> {
    let mut all = OpenAiCollector::default();
    all.push(stream);
    all.finish(None)
}

impl Handler for Answer {
    fn event(&mut self, _: &str, data: &[u8], _: &mut Vec<u8>) -> bool {
        if is_done(data) {
            self.saw_done = true;
            return false;
        }
        let Ok(mut chunk) = decode(data) else { return true };
        if chunk["error"].is_object() {
            self.error = chunk["error"].take();
            return false;
        }
        for (known, key) in [(&mut self.id, "id"), (&mut self.model, "model")] {
            if known.is_empty() {
                known.push_str(text(&chunk[key]));
            }
        }
        if chunk["usage"].is_object() {
            self.usage = chunk["usage"].take();
        }
        let choice = first_of(&chunk["choices"]);
        let delta = &choice["delta"];
        self.content.push_str(text(&delta["content"]));
        self.reasoning.push_str(&reasoning_of(delta));
        for part in list(&delta["tool_calls"]) {
            let index = num(&part["index"]);
            if !(0..=MAX_TOOL_CALL_INDEX).contains(&index) {
                continue;
            }
            let call = self.calls.entry(index).or_default();
            let function = &part["function"];
            for (known, new) in [(&mut call.id, text(&part["id"])), (&mut call.name, text(&function["name"]))] {
                if !new.is_empty() {
                    new.clone_into(known);
                }
            }
            call.args.push_str(text(&function["arguments"]));
        }
        let finish = text(&choice["finish_reason"]);
        if !finish.is_empty() {
            finish.clone_into(&mut self.finish);
        }
        true
    }

    fn end(&mut self, error: Option<&str>, _: &mut Vec<u8>) {
        self.cut = error.map(str::to_owned);
    }
}

impl Answer {
    fn body(self) -> Value {
        if self.error.is_object() {
            return json!({"error": self.error});
        }
        // A stream with neither [DONE] nor a finish reason was cut. The caller must not take a part of the text for a
        // complete answer.
        if !self.saw_done && self.finish.is_empty() {
            let cut = self.cut.map(|cut| format!(": {cut}")).unwrap_or_default();
            return json!({"error": {"message": format!("upstream stream ended early{cut}"), "type": "api_error"}});
        }
        let mut msg = json!({"role": "assistant", "content": self.content});
        if !self.reasoning.is_empty() {
            msg["reasoning_content"] = self.reasoning.into();
        }
        if !self.calls.is_empty() {
            let call = |c: ToolCall| json!({"id": c.id, "type": "function", "function": {"name": c.name, "arguments": c.args}});
            msg["tool_calls"] = self.calls.into_values().map(call).collect();
        }
        let id = if self.id.is_empty() { new_id("chatcmpl-") } else { self.id };
        let finish = if self.finish.is_empty() { "stop" } else { &self.finish };
        let mut out = json!({"id": id, "object": "chat.completion", "created": now(), "model": self.model,
            "choices": [{"index": 0, "message": msg, "finish_reason": finish}]});
        if self.usage.is_object() {
            out["usage"] = self.usage;
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stream::testing::sse;

    fn collect(events: &[&str], error: Option<&str>) -> Value {
        let mut all = OpenAiCollector::default();
        sse(events).as_bytes().chunks(3).for_each(|piece| all.push(piece));
        assert_eq!(all.over(), events.iter().any(|event| *event == "[DONE]" || event.contains("error")));
        gojson::parse(&all.finish(error)).unwrap()
    }

    #[test]
    fn chunks_add_up_to_one_answer() {
        let call = |index: i64| {
            format!(
                r#"{{"choices":[{{"delta":{{"tool_calls":[{{"index":{index},"id":"t{index}","function":{{"name":"f","arguments":"{{\"a\""}}}}]}}}}]}}"#
            )
        };
        let answer = collect(
            &[
                r#"{"id":"c1","model":"m","choices":[{"delta":{"content":"Hel","reasoning":"a"}}]}"#,
                r#"{"id":"c2","choices":[{"delta":{"content":"lo","reasoning_content":"b"}}]}"#,
                &call(MAX_TOOL_CALL_INDEX),
                &call(MAX_TOOL_CALL_INDEX + 1),
                &call(-1),
                &call(0),
                r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":":1}"}}]},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":2}}"#,
                "[DONE]",
            ],
            None,
        );
        assert_eq!((&answer["id"], &answer["usage"]), (&json!("c1"), &json!({"prompt_tokens": 2})));
        let call = |id: &str, args: &str| json!({"id": id, "type": "function", "function": {"name": "f", "arguments": args}});
        assert_eq!(
            answer["choices"],
            json!([{"index": 0, "finish_reason": "tool_calls", "message": {"role": "assistant", "content": "Hello",
            "reasoning_content": "ab", "tool_calls": [call("t0", r#"{"a":1}"#), call("t127", r#"{"a""#)]}}])
        );
    }

    #[test]
    fn a_cut_stream_is_an_error() {
        let said = r#"{"id":"c","choices":[{"delta":{"content":"partial"}}]}"#;
        let message = |error| collect(&[said], error)["error"]["message"].clone();
        assert_eq!(message(None), "upstream stream ended early");
        assert_eq!(message(Some("reset")), "upstream stream ended early: reset");
        assert_eq!(collect(&[said, r#"{"error":{"message":"boom"}}"#], None), json!({"error": {"message": "boom"}}));
    }
}
