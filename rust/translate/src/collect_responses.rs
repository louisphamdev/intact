//! A streamed Responses answer as one body.

use intact_core::gojson::{self, text};
use intact_core::util::first_non_empty;
use serde_json::Value;

use crate::common::{Stream, decode, list, take};
use crate::stream::{Converter, Handler};

/// Folds a Responses event stream into the one body a caller asked for. It is the response of the last event. When that
/// one lists no output, the items of `response.output_item.done` fill it, in the order of the stream.
pub struct ResponsesCollector(Converter<Answer>);

#[derive(Default)]
struct Answer {
    items: Vec<Value>,
    response: Value,
    /// Why the upstream gave no answer.
    failure: String,
    /// Why the stream was cut.
    cut: Option<String>,
}

impl Default for ResponsesCollector {
    fn default() -> Self {
        Self(Converter::new(Answer::default()))
    }
}

impl ResponsesCollector {
    pub fn push(&mut self, bytes: &[u8]) {
        self.0.push(bytes, &mut Vec::new());
    }

    /// The answer is complete although the upstream can still be open.
    pub fn over(&self) -> bool {
        self.0.over()
    }

    /// The answer, or the reason why there is none: a failure, an error event or a stream without its last event.
    pub fn finish(mut self, error: Option<&str>) -> Result<Vec<u8>, String> {
        self.0.finish(error, &mut Vec::new());
        let Answer { items, mut response, failure, cut } = self.0.handler;
        if !failure.is_empty() {
            return Err(failure);
        }
        if !response.is_object() {
            return Err(cut.map_or_else(
                || "upstream stream ended without response.completed".to_owned(),
                |cut| format!("upstream stream ended early: {cut}"),
            ));
        }
        if list(&response["output"]).is_empty() && !items.is_empty() {
            response["output"] = items.into();
        }
        Ok(gojson::marshal(&response))
    }
}

/// Collects a complete stream.
pub fn collect_responses_stream(stream: &[u8]) -> Result<Vec<u8>, String> {
    let mut all = ResponsesCollector::default();
    all.push(stream);
    all.finish(None)
}

impl Handler for Answer {
    fn event(&mut self, _: &str, data: &[u8], _: &mut Vec<u8>) -> bool {
        let Ok(mut event) = decode(data) else { return true };
        match text(&event["type"]) {
            "response.output_item.done" => {
                self.items.extend(Some(take(&mut event, "item")).filter(Value::is_object));
                return true;
            }
            "response.completed" | "response.incomplete" => self.response = take(&mut event, "response"),
            "response.failed" => {
                let message = text(&event["response"]["error"]["message"]);
                self.failure = first_non_empty(&[message, "the upstream response failed"]).to_owned();
            }
            "error" => {
                let messages = [text(&event["error"]["message"]), text(&event["message"]), "the upstream stream reported an error"];
                self.failure = first_non_empty(&messages).to_owned();
            }
            _ => return true,
        }
        false
    }

    fn end(&mut self, error: Option<&str>, _: &mut Vec<u8>) {
        self.cut = error.map(str::to_owned);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stream::testing::sse;

    #[test]
    fn the_items_of_the_stream_fill_a_response_without_output() {
        let events = [
            r#"{"type":"response.output_item.done","item":{"type":"reasoning","encrypted_content":"e"}}"#,
            r#"{"type":"response.output_item.done","item":{"type":"message"}}"#,
            r#"{"type":"response.completed","response":{"id":"resp_1","output":[]}}"#,
        ];
        let collect = |events: &[&str]| collect_responses_stream(sse(events).as_bytes()).map(|body| String::from_utf8(body).unwrap());
        let output = r#"[{"encrypted_content":"e","type":"reasoning"},{"type":"message"}]"#;
        assert_eq!(collect(&events), Ok(format!(r#"{{"id":"resp_1","output":{output}}}"#)));
        assert_eq!(collect(&events[..2]), Err("upstream stream ended without response.completed".into()));
        assert_eq!(collect(&[r#"{"type":"response.failed","response":{"error":{"message":"boom"}}}"#]), Err("boom".into()));
    }
}
