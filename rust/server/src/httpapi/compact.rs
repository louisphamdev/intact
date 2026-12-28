//! A conversation shortened for the retry after a 429.
//!
//! The limits count tokens per minute, and the account that answers next holds no cache for this conversation, so a
//! long history costs it the full price. A shorter one is cheaper and likelier to be taken. It loses text, so it
//! happens only after a real 429, and only when another account of a round-robin rotation is ready.
//!
//! It is no summary of a model: that costs a request which can meet the same limit. A cut cannot fail.

use std::borrow::Cow;
use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::value::{RawValue, to_raw_value};
use serde_json::{Value, json};

use super::Api;
use super::catalog::body_model;
use super::rotation::ROUND_ROBIN;
use intact_core::gojson::{self, Raw, null_is_zero};
use intact_core::log;
use intact_store::Connection;

/// What a compaction cut.
#[derive(Clone, Copy, Default, Debug, PartialEq)]
pub struct CompactStat {
    pub dropped_middle: usize,
    /// The part of them that held only a tool result.
    pub dropped_tool_only: usize,
}

const POLICY_KEY: &str = "cache:rate-limit-compact";

/// How much of a conversation stays: the request at its start, the words of the turns in the middle, and the recent
/// turns with their tool calls, which the next turn builds on. The lengths are in bytes.
struct Policy {
    on: bool,
    /// Whether a message says what was cut.
    marker: bool,
    keep_recent: usize,
    head: usize,
    user: usize,
    assistant: usize,
    min: usize,
}

impl Policy {
    fn read(stored: &str) -> Result<Self, String> {
        #[derive(Deserialize, Default)]
        #[serde(default, rename_all = "camelCase")]
        struct Stored {
            enabled: Option<bool>,
            marker: Option<bool>,
            #[serde(deserialize_with = "null_is_zero")]
            keep_recent: i64,
            #[serde(deserialize_with = "null_is_zero")]
            head_bytes: i64,
            #[serde(deserialize_with = "null_is_zero")]
            user_bytes: i64,
            #[serde(deserialize_with = "null_is_zero")]
            assistant_bytes: i64,
            #[serde(deserialize_with = "null_is_zero")]
            min_bytes: i64,
        }
        let p: Stored =
            if stored.is_empty() { Stored::default() } else { gojson::parse_as::<Option<_>>(stored.as_bytes())?.unwrap_or_default() };
        let or = |n: i64, default: usize| usize::try_from(n).ok().filter(|n| *n > 0).unwrap_or(default);
        Ok(Self {
            on: p.enabled.unwrap_or(true),
            marker: p.marker.unwrap_or(true),
            keep_recent: if p.keep_recent > 100_000 { 6 } else { or(p.keep_recent, 6) },
            head: or(p.head_bytes, 6000),
            user: or(p.user_bytes, 3000),
            assistant: or(p.assistant_bytes, 1500),
            min: or(p.min_bytes, 24_000),
        })
    }
}

impl Api {
    /// The body with a shorter history, for the retry on another account after a 429. `None` leaves it as it is.
    /// `rest` is the accounts still to be tried.
    pub async fn compact_for_rate_limit(&self, provider: &str, rest: &[Connection], body: &[u8]) -> Option<(Vec<u8>, CompactStat)> {
        if rest.is_empty() || body_model(body).is_none_or(|model| model.is_empty()) {
            return None;
        }
        let stored = self.store.run(|db| db.get_setting(POLICY_KEY)).await.unwrap_or_default();
        // A setting that does not parse refuses the cut: the whole conversation is the safe one.
        let policy = Policy::read(&stored).inspect_err(|err| log!("cache: {POLICY_KEY}: {err}; refusing lossy compaction")).ok()?;
        if !policy.on || body.len() < policy.min {
            return None;
        }
        // In another rotation one account keeps the session, so no second one is there to take it. A standby is the
        // last resort and not worth the loss.
        if self.rotation(provider).await.mode != ROUND_ROBIN || rest.iter().all(|c| c.standby) {
            return None;
        }
        compact_conversation(body, &policy, &format!("{provider} answered 429 for it"))
    }
}

/// Where a request keeps its conversation.
enum History {
    /// Chat Completions and Messages.
    Messages,
    /// Responses.
    Input,
    /// The contents of Gemini in the "request" of a Code Assist envelope.
    Contents(BTreeMap<String, Raw>),
}

impl History {
    fn find(top: &BTreeMap<String, Raw>) -> Option<(Self, Raw)> {
        let filled = |raw: &&Raw| raw.get().len() > 2;
        if let Some(raw) = top.get("messages").filter(filled) {
            return Some((Self::Messages, raw.clone()));
        }
        if let Some(raw) = top.get("input").filter(filled) {
            return Some((Self::Input, raw.clone()));
        }
        let envelope: BTreeMap<String, Raw> = gojson::parse_as(top.get("request")?.get().as_bytes()).ok()?;
        let raw = envelope.get("contents").filter(filled)?.clone();
        Some((Self::Contents(envelope), raw))
    }

    /// A message of plain text in the shape of this history.
    fn message(&self, role: &str, text: &str) -> serde_json::Result<Raw> {
        #[derive(Serialize)]
        struct Message<'a> {
            role: &'a str,
            content: &'a str,
        }
        match self {
            Self::Messages => to_raw_value(&Message { role, content: text }),
            Self::Input => {
                let kind = if role == "user" { "input_text" } else { "output_text" };
                to_raw_value(&json!({"type": "message", "role": role, "content": [{"type": kind, "text": text}]}))
            }
            Self::Contents(_) => {
                let role = if role == "assistant" { "model" } else { role };
                to_raw_value(&json!({"role": role, "parts": [{"text": text}]}))
            }
        }
    }

    /// Puts the history back. Every other field stays as it was.
    fn put(self, mut top: BTreeMap<String, Raw>, items: &[Cow<'_, RawValue>]) -> serde_json::Result<Vec<u8>> {
        let items = to_raw_value(items)?;
        match self {
            Self::Messages => top.insert("messages".into(), items),
            Self::Input => top.insert("input".into(), items),
            Self::Contents(mut envelope) => {
                envelope.insert("contents".into(), items);
                top.insert("request".into(), to_raw_value(&envelope)?)
            }
        };
        Ok(gojson::marshal_plain(&top))
    }
}

/// Shortens the history of a request. `None` when that is not worth it: few messages, few bytes, or nothing between
/// the first request and the recent turns.
fn compact_conversation(body: &[u8], p: &Policy, reason: &str) -> Option<(Vec<u8>, CompactStat)> {
    let top: BTreeMap<String, Raw> = gojson::parse_as(body).ok()?;
    let (history, raw) = History::find(&top)?;
    let raws: Vec<Raw> = gojson::parse_as(raw.get().as_bytes()).ok()?;
    if p.keep_recent < 2 || p.keep_recent + 2 >= raws.len() || body.len() < p.min {
        return None;
    }
    let items: Vec<Item> = raws.iter().map(|raw| Item::read(raw)).collect();
    // The first request is what the whole conversation is for, so it stays.
    let head = items.iter().position(|it| it.role != "system" && it.role != "developer")?;
    // The recent turns stay as the client wrote them. They start on no tool result, because a provider refuses one
    // whose call was cut, and on no system message: Anthropic takes that only after a user message.
    let from = items.len() - p.keep_recent;
    let tail = from + items[from..].iter().take_while(|it| it.has_result || it.role == "system").count();
    if tail <= head + 1 {
        return None;
    }

    let mut stat = CompactStat::default();
    let mut kept: Vec<Cow<'_, RawValue>> = raws[..head].iter().map(|raw| Cow::Borrowed(&**raw)).collect();
    let (first, said) = (&items[head], &items[head].text);
    kept.push(if said.len() <= p.head {
        Cow::Borrowed(&*raws[head])
    } else {
        Cow::Owned(history.message(&first.role, &trim_to(said, p.head)).ok()?)
    });
    let (marker_at, mut kept_middle) = (kept.len(), 0);
    for item in &items[head + 1..tail] {
        // A system message between turns is a reminder of the client and no history. Behind an assistant whose tool
        // call was cut, Anthropic refuses it.
        if item.role == "system" {
            stat.dropped_middle += 1;
            continue;
        }
        let limit = if item.role == "user" { p.user } else { p.assistant };
        if !item.text.is_empty() {
            kept.push(Cow::Owned(history.message(&item.role, &trim_to(&item.text, limit)).ok()?));
            kept_middle += 1;
            continue;
        }
        // No words: a tool call, a tool result or reasoning. They are most of the weight of a session.
        stat.dropped_middle += 1;
        stat.dropped_tool_only += usize::from(item.has_result || item.role == "tool");
    }
    if p.marker {
        let text = marker(reason, kept_middle, stat.dropped_middle, p.keep_recent);
        kept.insert(marker_at, Cow::Owned(history.message("user", &text).ok()?));
    }
    kept.extend(raws[tail..].iter().map(|raw| Cow::Borrowed(&**raw)));
    let out = history.put(top, &kept).ok()?;
    (out.len() < body.len()).then_some((out, stat))
}

/// One message of a conversation, read far enough to know its role, its words and whether it holds a tool result.
#[derive(Default, Debug, PartialEq)]
struct Item {
    role: String,
    text: String,
    has_result: bool,
}

impl Item {
    /// An item of no known shape has no words. That drops it, and no tool call goes out without its result.
    fn read(raw: &RawValue) -> Self {
        let item = gojson::parse_exact(raw.get().as_bytes()).unwrap_or_default();
        let (Some(role), Some(kind)) = (string(&item, "role"), string(&item, "type")) else { return Self::default() };
        let (text, has_result) = match (role, kind) {
            ("tool", _) | (_, "function_call_output" | "custom_tool_call_output" | "local_shell_call_output") => (String::new(), true),
            (_, "function_call" | "custom_tool_call" | "local_shell_call" | "reasoning") => (String::new(), false),
            _ => match (item.get("parts"), item.get("content")) {
                (Some(parts), _) => parts_text(parts).unwrap_or_default(),
                (None, Some(content)) => content_text(content).unwrap_or_default(),
                (None, None) => Default::default(),
            },
        };
        Self { role: role.to_owned(), text, has_result }
    }
}

/// A string field as Go reads it into a struct: "" when it is missing or null, and an error for another type.
fn string<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    match v {
        Value::Null => Some(""),
        Value::Object(all) => all.get(key).filter(|v| !v.is_null()).map_or(Some(""), Value::as_str),
        _ => None,
    }
}

/// The words of a content, and whether a tool result is in it. The blocks that are no words (images, documents,
/// thinking) are left out.
fn content_text(content: &Value) -> Option<(String, bool)> {
    if let Value::String(text) = content {
        return Some((text.clone(), false));
    }
    let (mut said, mut has_result) = (String::new(), false);
    for block in content.as_array()? {
        let (kind, text) = (string(block, "type")?, string(block, "text")?);
        match kind {
            "text" | "input_text" | "output_text" | "summary_text" | "refusal" => said.push_str(text),
            "tool_result" => has_result = true,
            _ => {}
        }
    }
    Some((said, has_result))
}

/// The same for the parts of Gemini: a text, a function call or a function response.
fn parts_text(parts: &Value) -> Option<(String, bool)> {
    let (mut said, mut has_result) = (String::new(), false);
    for part in parts.as_array()? {
        let text = string(part, "text")?;
        said.push_str(text);
        has_result |= text.is_empty() && part.get("functionResponse").is_some();
    }
    Some((said, has_result))
}

/// Cuts a text and says how much is gone, so the model can tell a cut quote from a whole one.
fn trim_to(text: &str, max: usize) -> Cow<'_, str> {
    if text.len() <= max {
        return text.into();
    }
    let (start, rest) = text.split_at(text.floor_char_boundary(max));
    format!("{start}\n[... {} characters cut here ...]", rest.chars().count()).into()
}

/// The one message that a compaction adds: without it the model reads the hole as something that it forgot.
fn marker(reason: &str, kept: usize, dropped: usize, keep_recent: usize) -> String {
    let dropped = match dropped {
        0 => String::new(),
        n => format!(", and {n} were dropped whole because they held only tool calls and their results"),
    };
    format!(
        "[intact] The history between the first request and the recent turns was shortened before this request was sent, because {reason}. \
         The next account holds no cache for this conversation, so the extra length would have been paid for in full and returned nothing. \
         {kept} earlier messages were kept as their text alone{dropped}. The opening request and the last {keep_recent} messages are unchanged."
    )
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;
    use crate::httpapi::oauth::tests::{api, connect};
    use crate::httpapi::shapes::to_provider;
    use intact_translate::{ANTHROPIC, AnthropicOptions, OPENAI};

    const REASON: &str = "openai answered 429 for it";
    const TASK: &str = "fix the failing test";

    fn policy() -> Policy {
        Policy::read("").unwrap()
    }

    fn filler(name: &str, i: usize, len: usize) -> String {
        format!("{name}{i}:{}", "y".repeat(len))
    }

    fn body(history: Value) -> Vec<u8> {
        let mut body = json!({"model": "m", "max_tokens": 4096});
        body.as_object_mut().unwrap().extend(history.as_object().unwrap().clone());
        gojson::marshal_plain(&body)
    }

    /// A session of an agent: the request, then turns of a tool call and a bulky result.
    fn anthropic(turns: usize, len: usize) -> Vec<Value> {
        let mut all = vec![json!({"role": "user", "content": TASK})];
        for i in 0..turns {
            let id = format!("t{i}");
            all.push(json!({"role": "assistant", "content": [{"type": "text", "text": format!("step {i}")},
                {"type": "tool_use", "id": id, "name": "Bash", "input": {"command": "ls"}}]}));
            all.push(json!({"role": "user", "content": [{"type": "tool_result", "tool_use_id": id, "content": filler("turn", i, len)}]}));
        }
        all
    }

    fn openai(turns: usize) -> Vec<Value> {
        let mut all = vec![json!({"role": "system", "content": "be brief"}), json!({"role": "user", "content": TASK})];
        for i in 0..turns {
            let id = format!("c{i}");
            all.push(json!({"role": "assistant", "content": "working",
                "tool_calls": [{"id": id, "type": "function", "function": {"name": "shell", "arguments": "{}"}}]}));
            all.push(json!({"role": "tool", "tool_call_id": id, "content": filler("turn", i, 3000)}));
        }
        all
    }

    fn responses(turns: usize) -> Vec<Value> {
        let mut all = vec![json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": TASK}]})];
        for i in 0..turns {
            let id = format!("c{i}");
            all.push(json!({"type": "function_call", "call_id": id, "name": "shell", "arguments": "{}"}));
            all.push(json!({"type": "function_call_output", "call_id": id, "output": filler("turn", i, 3000)}));
        }
        all
    }

    fn gemini(turns: usize) -> Vec<Value> {
        let mut all = vec![json!({"role": "user", "parts": [{"text": TASK}]})];
        for i in 0..turns {
            all.push(json!({"role": "model", "parts": [{"text": format!("step {i}")}, {"functionCall": {"name": "shell", "args": {}}}]}));
            let output = filler("turn", i, 3000);
            all.push(json!({"role": "user", "parts": [{"functionResponse": {"name": "shell", "response": {"output": output}}}]}));
        }
        all
    }

    #[test]
    fn every_shape_keeps_its_first_request_and_its_recent_turns() {
        let cases = [
            ("/messages", 0, anthropic(8, 3000), json!({"messages": anthropic(8, 3000)})),
            ("/messages", 1, openai(8), json!({"messages": openai(8)})),
            ("/input", 0, responses(8), json!({"input": responses(8)})),
            ("/request/contents", 0, gemini(8), json!({"request": {"contents": gemini(8), "sessionId": "s"}})),
        ];
        for (path, head, sent, request) in cases {
            let request = body(request);
            let (out, stat) = compact_conversation(&request, &policy(), REASON).unwrap_or_else(|| panic!("{path} was not cut"));
            assert!(out.len() < request.len() && stat.dropped_tool_only > 0, "{path}: {stat:?}");
            let (mut was, mut now) = (gojson::parse(&request).unwrap(), gojson::parse(&out).unwrap());
            let kept = now.pointer_mut(path).unwrap().take();
            let kept = kept.as_array().unwrap();
            assert_eq!(kept[..=head], sent[..=head], "{path}");
            let marker = kept[head + 1].to_string();
            assert!(marker.contains("[intact]") && marker.contains(REASON), "{path}: {marker}");
            // The recent turns: six messages, and none of them starts on a result without its call.
            assert_eq!(kept[kept.len() - 5..], sent[sent.len() - 5..], "{path}");
            let text = String::from_utf8_lossy(&out);
            assert!(!text.contains("turn1:") && !text.contains("turn4:") && text.contains("turn7:"), "{path}");
            // The other fields are as they were.
            was.pointer_mut(path).unwrap().take();
            assert_eq!(was, now, "{path}");
        }
    }

    #[test]
    fn the_words_of_the_middle_stay_and_no_result_is_without_its_call() {
        let (out, stat) = compact_conversation(&body(json!({"messages": anthropic(9, 3000)})), &policy(), REASON).unwrap();
        // Results 0 to 5; the tail starts on the call of turn 6.
        assert_eq!(stat, CompactStat { dropped_middle: 6, dropped_tool_only: 6 });
        let out = gojson::parse(&out).unwrap();
        let mut calls = HashSet::new();
        for block in out["messages"].as_array().unwrap().iter().filter_map(|m| m["content"].as_array()).flatten() {
            calls.extend(block["id"].as_str());
            assert!(block["type"] != "tool_result" || calls.contains(block["tool_use_id"].as_str().unwrap()), "{block}");
        }
        assert_eq!(out["messages"][5], json!({"role": "assistant", "content": "step 3"}));
    }

    #[test]
    fn the_text_that_stays_is_not_escaped() {
        let mut messages = anthropic(8, 3000);
        messages[0]["content"] = json!("compare a < b && c > d");
        let (out, _) = compact_conversation(&body(json!({"messages": messages})), &policy(), REASON).unwrap();
        assert!(String::from_utf8(out).unwrap().contains(r#""compare a < b && c > d""#));
    }

    #[test]
    fn a_long_text_is_cut_between_characters() {
        let mut messages = anthropic(8, 3000);
        messages[0]["content"] = json!("đ".repeat(4000));
        messages[1]["content"] = json!("a".repeat(1501));
        messages[2]["content"] = json!("b".repeat(3000));
        let (out, _) = compact_conversation(&body(json!({"messages": messages})), &policy(), REASON).unwrap();
        let out = gojson::parse(&out).unwrap();
        assert_eq!(out["messages"][0]["content"], format!("{}\n[... 1000 characters cut here ...]", "đ".repeat(3000)));
        assert_eq!(out["messages"][2]["content"], format!("{}\n[... 1 characters cut here ...]", "a".repeat(1500)));
        assert_eq!(out["messages"][3]["content"], "b".repeat(3000));
        assert_eq!(trim_to("ađ", 2), "a\n[... 1 characters cut here ...]");
    }

    /// Claude Code puts system messages between turns, and Anthropic takes one only after a user message.
    #[test]
    fn no_system_message_follows_an_assistant() {
        let mut messages = Vec::new();
        for (i, message) in anthropic(10, 3000).into_iter().enumerate() {
            let reminder = i > 0 && message["role"] == "user";
            messages.push(message);
            if reminder {
                messages.push(json!({"role": "system", "content": format!("output style reminder {i}")}));
            }
        }
        let request = body(json!({"messages": messages}));
        for keep_recent in 2..=12 {
            let (out, _) = compact_conversation(&request, &Policy { keep_recent, ..policy() }, REASON).unwrap();
            let out = gojson::parse(&out).unwrap();
            for pair in out["messages"].as_array().unwrap().windows(2) {
                assert!(pair[1]["role"] != "system" || pair[0]["role"] == "user", "{keep_recent}: {pair:?}");
            }
        }
    }

    #[test]
    fn a_shortened_body_still_translates() {
        let (out, _) = compact_conversation(&body(json!({"messages": openai(8)})), &policy(), REASON).unwrap();
        let (hub, _) = to_provider(&out, OPENAI, ANTHROPIC, "openai", AnthropicOptions::default()).unwrap();
        // Two user messages in a row become one for Anthropic.
        let said = gojson::parse(&hub).unwrap()["messages"][0]["content"].take();
        assert_eq!(said[0], json!({"type": "text", "text": TASK}));
        assert!(said[1]["text"].as_str().unwrap().starts_with("[intact]") && said[2].is_null(), "{said}");
    }

    #[test]
    fn what_is_short_or_of_no_known_shape_stays() {
        let short = |n: usize| body(json!({"messages": anthropic(n, 30_000)}));
        assert!(compact_conversation(&short(3), &policy(), REASON).is_none(), "seven messages are too few");
        assert!(compact_conversation(&short(4), &policy(), REASON).is_some());
        assert!(compact_conversation(&body(json!({"messages": anthropic(9, 10)})), &policy(), REASON).is_none());
        for history in [
            json!({}),
            json!({"messages": "x".repeat(30_000)}),
            json!({"messages": vec![json!({"role": "system", "content": "x".repeat(5000)}); 20]}),
        ] {
            assert!(compact_conversation(&body(history), &policy(), REASON).is_none());
        }
        assert!(compact_conversation(b"not json", &policy(), REASON).is_none());
    }

    #[test]
    fn a_setting_changes_what_it_names() {
        let p = Policy::read(r#"{"marker":false,"keepRecent":4,"headBytes":-1,"userBytes":10,"minBytes":null}"#).unwrap();
        assert_eq!((p.on, p.marker, p.keep_recent, p.head, p.user, p.assistant, p.min), (true, false, 4, 6000, 10, 1500, 24_000));
        assert_eq!(Policy::read(r#"{"keepRecent":100001}"#).unwrap().keep_recent, 6);
        assert!(!Policy::read(r#"{"enabled":false}"#).unwrap().on);
        assert!(Policy::read("null").unwrap().on && Policy::read("{not json").is_err() && Policy::read("[]").is_err());
        let (out, _) = compact_conversation(&body(json!({"messages": anthropic(8, 3000)})), &p, REASON).unwrap();
        assert!(!String::from_utf8(out).unwrap().contains("[intact]"));
    }

    #[tokio::test]
    async fn only_a_ready_account_of_a_round_robin_gets_a_shorter_conversation() {
        let api = api(&[]).await;
        let ready = [connect(&api, "openai", "k").await];
        let standby = [Connection { standby: true, ..ready[0].clone() }];
        let (long, short) = (body(json!({"messages": anthropic(9, 4000)})), body(json!({"messages": anthropic(2, 10)})));
        let set = async |key: &'static str, value: &'static str| api.store.run(move |db| db.set_setting(key, value)).await.unwrap();
        let cut = async |rest: &[Connection], body: &[u8]| api.compact_for_rate_limit("openai", rest, body).await.is_some();

        set("rotation:openai", r#"{"mode":"fallback"}"#).await;
        assert!(!cut(&ready, &long).await, "one account keeps the session");
        set("rotation:openai", r#"{"mode":"round-robin"}"#).await;
        assert!(cut(&ready, &long).await);
        assert!(!cut(&standby, &long).await && !cut(&[], &long).await && !cut(&ready, &short).await);
        assert!(!cut(&ready, &body(json!({"messages": anthropic(9, 4000), "model": ""}))).await, "a request without a model");
        for off in [r#"{"enabled":false}"#, "{not json"] {
            set(POLICY_KEY, off).await;
            assert!(!cut(&ready, &long).await, "{off}");
        }
    }
}
