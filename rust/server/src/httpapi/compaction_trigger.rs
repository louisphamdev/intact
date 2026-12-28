//! The parts of a Codex compaction request and of its answer.
//!
//! Codex asks for a compaction with an ordinary Responses request whose last input item is
//! {"type":"compaction_trigger"}, and it takes the answer only when that carries exactly one output item of type
//! "compaction". With none of them it raises a fatal error before it replaces the history, so the thread stays as
//! long as it was, and each resume compacts again and dies the same way.
//!
//! The summary goes back in the encrypted_content of that item, in a capsule that intact expands when a later
//! request brings it back. The ciphertext of OpenAI itself is only passed on.

use std::collections::BTreeMap;

use serde::de::{DeserializeOwned, Error};
use serde::{Deserialize, Deserializer};
use serde_json::value::{RawValue, to_raw_value};
use serde_json::{Value, json};

use super::compaction_validation::{has_call, sse_data};
use intact_core::gojson::{self, Raw, null_is_zero, text};
use intact_core::util::uuid;
use intact_translate::{encode_compaction, expand_gateway_compactions};

/// Whether a Responses request asks for a compaction: its last input item is the trigger.
pub fn compaction_trigger(body: &[u8]) -> bool {
    let Some((_, range)) = gojson::top_level(body).and_then(|all| all.filter(|(key, _)| key == "input").last()) else { return false };
    let input = String::from_utf8_lossy(&body[range]);
    let items: Vec<&RawValue> = serde_json::from_str(&input).unwrap_or_default();
    items.last().is_some_and(|item| is_of_type(item, "compaction_trigger"))
}

fn is_of_type(item: &RawValue, kind: &str) -> bool {
    gojson::parse_exact(item.get().as_bytes()).is_ok_and(|item| text(&item["type"]) == kind)
}

/// It takes the place of the trigger, so the provider gets a question and not an item type that it never saw.
const INSTRUCTION: &str = "Summarize this conversation so it can replace the history. \
    Keep: what was asked, the decisions made and why, the files and commands that changed things, \
    the errors and how they were resolved, and what is still pending. Drop: full tool output, \
    intermediate reasoning, and anything already superseded. Write plain prose a continuing \
    agent can act on without the original transcript.";

/// The request to send in the place of the trigger: the same one with the instruction as its last item. The rest
/// stays as the client wrote it, because providers have rules about it: OpenAI refuses this account a request
/// without "store":false and "stream":true. `None` when the request has no input.
pub fn summary_request(body: &[u8]) -> Option<Vec<u8>> {
    let expanded = expand_gateway_compactions(body, true).ok()?;
    let mut request: BTreeMap<String, Raw> = gojson::parse_as(expanded.as_deref().unwrap_or(body)).ok()?;
    let mut items: Vec<Raw> = gojson::parse_as(request.get("input")?.get().as_bytes()).ok()?;
    let ask = json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": INSTRUCTION}]});
    *items.last_mut()? = to_raw_value(&ask).ok()?;
    // The tools stay, because a strict upstream refuses a history of calls without them; but a call is no summary.
    // Codex declares tools in additional_tools items too, so the list at the top is not enough.
    let some = |tools: &Value| tools.as_array().is_some_and(|all| !all.is_empty());
    let declares = request.get("tools").is_some_and(|tools| gojson::parse_exact(tools.get().as_bytes()).is_ok_and(|tools| some(&tools)))
        || items.iter().any(|item| {
            gojson::parse_exact(item.get().as_bytes()).is_ok_and(|item| text(&item["type"]) == "additional_tools" && some(&item["tools"]))
        });
    request.insert("input".into(), to_raw_value(&items).ok()?);
    if declares {
        request.insert("tool_choice".into(), to_raw_value("none").ok()?);
    } else {
        request.remove("tool_choice");
    }
    request.remove("text");
    // The model stays the one that intact rewrote for the account, not the name that the client sent.
    Some(gojson::marshal_plain(&request))
}

// ---------- the answer ----------

fn compaction_item(id: &str, summary: &str) -> Value {
    json!({"type": "compaction", "id": id, "encrypted_content": encode_compaction(summary)})
}

/// The whole answer, for a caller that asked for no stream.
pub fn compaction_body(item: &str, response: &str, summary: &str, model: &str) -> Vec<u8> {
    gojson::marshal_plain(
        &json!({"id": response, "object": "response", "status": "completed", "model": model, "output": [compaction_item(item, summary)]}),
    )
}

/// The same as a stream. Codex takes the item from response.output_item.done and then reads the completed response,
/// so both name the same item, and it must not count twice.
pub fn compaction_stream(item: &str, response: &str, summary: &str, model: &str) -> Vec<u8> {
    let item = compaction_item(item, summary);
    let mut out = Vec::new();
    for event in [
        json!({"type": "response.created", "sequence_number": 0,
            "response": {"id": response, "object": "response", "status": "in_progress", "model": model}}),
        json!({"type": "response.output_item.done", "output_index": 0, "sequence_number": 1, "item": item}),
        json!({"type": "response.completed", "sequence_number": 2,
            "response": {"id": response, "object": "response", "status": "completed", "model": model, "output": [item]}}),
    ] {
        out.extend_from_slice(format!("event: {}\ndata: ", text(&event["type"])).as_bytes());
        out.extend_from_slice(&gojson::marshal_plain(&event));
        out.extend_from_slice(b"\n\n");
    }
    out.extend_from_slice(b"data: [DONE]\n\n");
    out
}

/// The ids of the item and of the response. Codex sees the item in two places, and a shared id reads as two items.
pub fn compaction_ids() -> (String, String) {
    let id = uuid();
    (format!("cmp_{id}"), format!("resp_{id}"))
}

// ---------- the summary in the answer of a provider ----------

/// A struct as Go reads it: a null leaves it empty, and an array is an error, though serde reads the fields from one.
fn object<T: Default + DeserializeOwned, E: Error>(v: Value) -> Result<T, E> {
    match v {
        Value::Null => Ok(T::default()),
        Value::Object(_) => serde_json::from_value(v).map_err(E::custom),
        _ => Err(E::custom("no object")),
    }
}

fn one<'de, D: Deserializer<'de>, T: Default + DeserializeOwned>(d: D) -> Result<T, D::Error> {
    object(Value::deserialize(d)?)
}

fn list<'de, D: Deserializer<'de>, T: Default + DeserializeOwned>(d: D) -> Result<Vec<T>, D::Error> {
    let all: Option<Vec<Value>> = Deserialize::deserialize(d)?;
    all.unwrap_or_default().into_iter().map(object).collect()
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Part {
    #[serde(rename = "type", deserialize_with = "null_is_zero")]
    kind: String,
    #[serde(deserialize_with = "null_is_zero")]
    text: String,
}

/// A part of a Gemini answer. Its "thought" counts only in a stream.
#[derive(Default, Deserialize)]
#[serde(default)]
struct Said {
    #[serde(deserialize_with = "null_is_zero")]
    text: String,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct StreamSaid {
    #[serde(deserialize_with = "null_is_zero")]
    text: String,
    #[serde(deserialize_with = "null_is_zero")]
    thought: bool,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Item {
    #[serde(rename = "type", deserialize_with = "null_is_zero")]
    _kind: String,
    #[serde(deserialize_with = "null_is_zero")]
    call_id: String,
    #[serde(deserialize_with = "null_is_zero")]
    text: String,
    #[serde(deserialize_with = "list")]
    content: Vec<Part>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Message {
    #[serde(deserialize_with = "null_is_zero")]
    content: String,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Choice {
    #[serde(deserialize_with = "one")]
    message: Message,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct ChoiceDelta {
    #[serde(deserialize_with = "one")]
    delta: Message,
}

#[derive(Default, Deserialize)]
#[serde(default, bound = "P: Default + DeserializeOwned")]
struct Content<P> {
    #[serde(deserialize_with = "list")]
    parts: Vec<P>,
}

#[derive(Default, Deserialize)]
#[serde(default, bound = "P: Default + DeserializeOwned")]
struct Candidate<P> {
    #[serde(deserialize_with = "one")]
    content: Content<P>,
}

/// A whole answer in the shape of any provider. A field of another type makes it no answer at all.
#[derive(Default, Deserialize)]
#[serde(default)]
struct Whole {
    #[serde(deserialize_with = "list")]
    content: Vec<Part>,
    #[serde(deserialize_with = "list")]
    output: Vec<Item>,
    #[serde(deserialize_with = "list")]
    choices: Vec<Choice>,
    #[serde(deserialize_with = "list")]
    candidates: Vec<Candidate<Said>>,
}

/// One event of a stream, without its "delta" and "response".
#[derive(Default, Deserialize)]
#[serde(default)]
struct Event {
    #[serde(rename = "type", deserialize_with = "null_is_zero")]
    kind: String,
    #[serde(deserialize_with = "list")]
    choices: Vec<ChoiceDelta>,
    #[serde(deserialize_with = "list")]
    candidates: Vec<Candidate<StreamSaid>>,
}

/// The texts as one, without the space around it. `None` when nothing is left.
fn joined<'a>(texts: impl IntoIterator<Item = &'a String>) -> Option<String> {
    let all: String = texts.into_iter().map(String::as_str).collect();
    Some(all.trim().to_owned()).filter(|text| !text.is_empty())
}

/// The text of an ordinary answer, in any of the shapes that intact relays. "" when it holds a tool call, or no text:
/// an empty summary would replace the history with nothing, so the caller reports it.
pub fn compaction_summary(answer: Value) -> String {
    if has_call(&answer) {
        return String::new();
    }
    let Ok(whole) = object::<Whole, serde_json::Error>(answer) else { return String::new() };
    for item in &whole.output {
        if !item.call_id.is_empty() {
            return String::new();
        }
        if let Some(said) = joined([&item.text]).or_else(|| joined(item.content.iter().map(|part| &part.text))) {
            return said;
        }
    }
    let choice = whole.choices.iter().find_map(|choice| joined([&choice.message.content]));
    let said = choice.or_else(|| whole.candidates.iter().find_map(|c| joined(c.content.parts.iter().map(|part| &part.text))));
    said.or_else(|| joined(whole.content.iter().filter(|part| part.kind == "text").map(|part| &part.text))).unwrap_or_default()
}

/// The text of a streamed answer.
pub fn compaction_summary_from_stream(body: &[u8]) -> String {
    let (mut said, mut last) = (String::new(), String::new());
    for data in sse_data(body) {
        let Ok(Value::Object(mut event)) = gojson::parse(data.as_bytes()) else { continue };
        let (delta, response) = (event.remove("delta").unwrap_or_default(), event.remove("response").unwrap_or_default());
        let Ok(event) = serde_json::from_value::<Event>(event.into()) else { continue };
        match event.kind.as_str() {
            "response.output_text.delta" => said.push_str(text(&delta)),
            "content_block_delta" if text(&delta["type"]) == "text_delta" => said.push_str(text(&delta["text"])),
            "content_block_delta" => {}
            "response.completed" => last = compaction_summary(response),
            _ => {
                said.extend(event.choices.iter().map(|choice| choice.delta.content.as_str()));
                let parts = event.candidates.iter().flat_map(|c| &c.content.parts);
                said.extend(parts.filter(|part| !part.thought).map(|part| part.text.as_str()));
            }
        }
    }
    if said.is_empty() { last } else { said.trim().to_owned() }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TRIGGER: &str = r#"{"model":"m","stream":false,"input":[{"type":"message","role":"user","content":[{"type":"input_text","text":"start"}]},{"type":"message","role":"assistant","content":[{"type":"output_text","text":"ok"}]},{"type":"compaction_trigger"}]}"#;

    fn request(body: &str) -> Value {
        gojson::parse(&summary_request(body.as_bytes()).unwrap()).unwrap()
    }

    #[test]
    fn the_trigger_is_the_last_input_item() {
        for (body, want) in [
            (TRIGGER, true),
            (r#"{"input":[],"input":[{"type":"compaction_trigger"}]}"#, true),
            (r#"{"input":[{"type":"compaction_trigger"},{"type":"message","role":"user","content":[]}]}"#, false),
            (r#"{"messages":[{"role":"user","content":"start"}]}"#, false),
            (r#"{"input":"compaction_trigger"}"#, false),
            (r#"{"input":[]}"#, false),
            ("{", false),
        ] {
            assert_eq!(compaction_trigger(body.as_bytes()), want, "{body}");
        }
        assert!(compaction_trigger(b"{\"input\":[\"\xff\",{\"type\":\"compaction_trigger\"}]}"));
    }

    #[test]
    fn a_summary_request_is_the_request_of_the_client_with_a_question() {
        let asked = request(TRIGGER);
        let items = asked["input"].as_array().unwrap();
        assert_eq!(items.len(), 3);
        assert_eq!(items[2], json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": INSTRUCTION}]}));
        assert!(!asked.to_string().contains("compaction_trigger") && asked.get("tool_choice").is_none());

        let body = br#"{"text":{"format":1},"store":false,"stream":true, "n":1.0,"tool_choice":"required","input":[{"b":"<\/>","a":1.50},{"type":"compaction_trigger"}],"include":["x"]}"#;
        let asked = String::from_utf8(summary_request(body).unwrap()).unwrap();
        assert!(asked.starts_with(r#"{"include":["x"],"input":[{"b":"<\/>","a":1.50},{"content":["#), "{asked}");
        assert!(asked.ends_with(r#""type":"message"}],"n":1.0,"store":false,"stream":true}"#), "{asked}");
        for body in ["null", "[]", r#"{"input":[]}"#, r#"{"input":null}"#, r#"{"input":"x"}"#, "{}"] {
            assert_eq!(summary_request(body.as_bytes()), None, "{body}");
        }
    }

    #[test]
    fn a_summary_request_that_declares_tools_calls_none() {
        for (tools, item, want) in [
            (r#"[{"type":"function","name":"exec"}]"#, r#"{"type":"message"}"#, json!("none")),
            ("[]", r#"{"type":"additional_tools","tools":[{"type":"function"}]}"#, json!("none")),
            ("null", r#"{"type":"additional_tools","tools":[]}"#, Value::Null),
            ("[]", r#"{"type":"message","tools":[{}]}"#, Value::Null),
        ] {
            let asked = request(&format!(r#"{{"tool_choice":"auto","tools":{tools},"input":[{item},{{"type":"compaction_trigger"}}]}}"#));
            assert_eq!(asked["tool_choice"], want, "{tools} {item}");
        }
    }

    /// Codex fails with "got N from M output items" for any number of compaction items but one.
    #[test]
    fn an_answer_names_one_compaction_item() {
        let (item, response) = compaction_ids();
        assert_eq!((item.len(), response.len(), &item[4..]), (40, 41, &response[5..]));
        let want = json!({"type": "compaction", "id": item, "encrypted_content": encode_compaction("the <summary>")});
        let body = gojson::parse(&compaction_body(&item, &response, "the <summary>", "m")).unwrap();
        assert_eq!(body["output"], json!([want]));
        let stream = compaction_stream(&item, &response, "the <summary>", "m");
        let events: Vec<Value> = sse_data(&stream).iter().filter_map(|data| gojson::parse(data.as_bytes()).ok()).collect();
        assert_eq!((events.len(), &events[1]["item"], &events[2]["response"]["output"]), (3, &want, &json!([want])));
        // A later request brings the item back, and the summary goes to the model again.
        let again = request(&format!(r#"{{"input":[{want},{{"type":"compaction_trigger"}}]}}"#));
        assert!(text(&again["input"][0]["content"][0]["text"]).ends_with("the <summary>"));
    }

    #[test]
    fn a_summary_is_read_from_the_shape_of_each_provider() {
        for (body, want) in [
            (
                json!({"output": [{"type": "message", "content": [{"type": "output_text", "text": " the "}, {"text": "summary\n"}]}]}),
                "the summary",
            ),
            (json!({"output": [null, {"type": "reasoning"}, {"type": "message", "text": "the summary"}]}), "the summary"),
            (json!({"choices": [{"message": {"content": null}}, {"message": {"content": "the summary"}}]}), "the summary"),
            (json!({"candidates": [{"content": {"parts": [{"text": "the "}, {"text": "summary"}]}}]}), "the summary"),
            (json!({"content": [{"type": "thinking", "text": "no"}, {"type": "text", "text": "the summary"}]}), "the summary"),
            (json!({"output": [{"type": "message", "call_id": "c"}], "choices": [{"message": {"content": "no"}}]}), ""),
            (json!({"output": [{"type": "function_call", "name": "shell"}], "choices": [{"message": {"content": "no"}}]}), ""),
            (json!({"choices": [{"message": {"content": "no"}}], "output": 5}), ""),
            (json!(null), ""),
            // A value of another type anywhere in these fields makes it no answer. An array is no struct.
            (json!({"candidates": [{"content": []}, {"content": {"parts": [{"text": "no"}]}}]}), ""),
            (json!({"output": [[null], {"type": "message", "text": "no"}]}), ""),
            (json!({"choices": [{"message": {"content": "no"}}, {"message": [null]}]}), ""),
            (json!([[{"type": "text", "text": "no"}]]), ""),
            (json!({"candidates": [{"content": {"parts": [{"text": "the summary", "thought": {}, "type": 5}]}}]}), "the summary"),
        ] {
            assert_eq!(compaction_summary(body.clone()), want, "{body}");
        }
    }

    #[test]
    fn a_summary_is_read_from_a_stream() {
        for (events, want) in [
            (
                &[
                    r#"{"type":"response.output_text.delta","delta":"the "}"#,
                    r#"{"type":"response.output_text.delta","delta":"summary"}"#,
                    "[DONE]",
                ][..],
                "the summary",
            ),
            (&[r#"{"choices":[{"delta":{"content":"the "}}]}"#, "half", r#"{"choices":[{"delta":{"content":"summary"}}]}"#], "the summary"),
            (
                &[
                    r#"{"type":"content_block_delta","delta":{"type":"thinking_delta","text":"no"}}"#,
                    r#"{"type":"content_block_delta","delta":{"type":"text_delta","text":"the summary"}}"#,
                ],
                "the summary",
            ),
            (&[r#"{"candidates":[{"content":{"parts":[{"text":"no","thought":true},{"text":"the summary"}]}}]}"#], "the summary"),
            (&[r#"{"type":"response.completed","response":{"output":[{"text":"the summary"}]}}"#], "the summary"),
            // An event with a value of another type does not count.
            (&[r#"{"choices":[{"delta":{"content":"no"}},[]]}"#, r#"{"choices":[{"delta":{"content":"the summary"}}]}"#], "the summary"),
            (
                &[
                    r#"{"candidates":[{"content":{"parts":[{"text":"no"},{"thought":{}}]}}]}"#,
                    r#"{"choices":[{"delta":{"content":"the summary"}}]}"#,
                ],
                "the summary",
            ),
            (
                &[
                    r#"{"type":"response.output_text.delta","delta":"the summary"}"#,
                    r#"{"type":"response.completed","response":{"output":[{"text":"the summary"}]}}"#,
                ],
                "the summary",
            ),
        ] {
            let stream: String = events.iter().map(|event| format!("data: {event}\r\n\r\n")).collect();
            assert_eq!(compaction_summary_from_stream(stream.as_bytes()), want, "{stream}");
        }
    }
}
