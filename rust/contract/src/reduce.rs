//! Turns a request or a response into a shape record: the paths, the types and the lengths, and no text but the
//! values of a few enums.

use std::collections::{BTreeMap, HashSet};
use std::ops::ControlFlow;

use aws_lc_rs::hmac;
use intact_core::{gojson, util};
use serde::{Deserialize, Serialize, Serializer};

use crate::drift::shape::{self, Event, join};
use crate::json::{self, Doc, Json};

/// A record is compared only with one of the same version.
pub const REDUCER_VERSION: i64 = 1;

const MAX_DEPTH: usize = 12;
const MAX_LEAVES_PER_EVENT: usize = 1500;
const MAX_LEAVES_PER_RECORD: usize = 5000;

/// One field or the end of a shape record.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Leaf {
    pub path: String,
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(skip_serializing_if = "is_zero")]
    pub len: usize,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub hash: String,
    #[serde(rename = "enum", skip_serializing_if = "String::is_empty")]
    pub enum_value: String,
    #[serde(skip_serializing_if = "is_zero")]
    pub deltas: usize,
}

/// The leaves of one document or of one event of a stream.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Record {
    #[serde(skip_serializing_if = "String::is_empty")]
    pub event: String,
    #[serde(serialize_with = "null_when_empty", deserialize_with = "gojson::null_is_zero")]
    pub leaves: Vec<Leaf>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ShapeRecord {
    pub reducer_version: i64,
    #[serde(deserialize_with = "gojson::null_is_zero")]
    pub records: Vec<Record>,
}

fn is_zero(n: &usize) -> bool {
    *n == 0
}

/// The leaves of a broken event are a nil slice in the Go build.
fn null_when_empty<S: Serializer>(leaves: &[Leaf], to: S) -> Result<S::Ok, S::Error> {
    (!leaves.is_empty()).then_some(leaves).serialize(to)
}

impl Leaf {
    fn new(path: &str, kind: &str) -> Self {
        Self { path: path.to_owned(), kind: kind.to_owned(), ..Self::default() }
    }

    fn cut() -> Self {
        Self::new("{cut}", "cut")
    }

    pub(crate) fn is_cut(&self) -> bool {
        self.kind == "cut" || self.path.ends_with("{cut}")
    }

    /// The text of a stream comes in pieces under such a path.
    fn is_delta(&self) -> bool {
        self.kind == "string"
            && self.enum_value.is_empty()
            && ["delta", "content", "text", "arguments"].iter().any(|part| self.path.contains(part))
    }
}

impl ShapeRecord {
    fn new(records: Vec<Record>) -> Self {
        Self { reducer_version: REDUCER_VERSION, records }
    }

    fn invalid() -> Self {
        Self::new(vec![Record { leaves: vec![Leaf::new("", "invalid")], ..Record::default() }])
    }

    pub(crate) fn has_cut_leaf(&self) -> bool {
        self.records.iter().flat_map(|record| &record.leaves).any(Leaf::is_cut)
    }

    /// Notes that the body was longer than a capture keeps.
    pub(crate) fn mark_cut(&mut self) {
        match self.records.last_mut() {
            Some(last) => last.leaves.push(Leaf::cut()),
            None => self.records.push(Record { leaves: vec![Leaf::cut()], ..Record::default() }),
        }
    }
}

/// Reduces a body. The secret `key` makes the hash of a text useless outside this gateway.
pub fn reduce(body: &[u8], sse: bool, key: &[u8]) -> ShapeRecord {
    let key = &hmac::Key::new(hmac::HMAC_SHA256, key);
    if !sse {
        // Go trims every white space of Unicode here, and JSON knows only four.
        let start = body.utf8_chunks().next().map_or(0, |chunk| chunk.valid().len() - chunk.valid().trim_start().len());
        return match json::first(&body[start..]) {
            Some(doc) => ShapeRecord::new(vec![Record { leaves: leaves(&doc, key), ..Record::default() }]),
            None => ShapeRecord::invalid(),
        };
    }
    let mut stream = Stream::default();
    shape::split_sse(body, |event| stream.event(&event, key));
    if stream.records.is_empty() { ShapeRecord::invalid() } else { ShapeRecord::new(stream.finish()) }
}

/// The texts of a stream are joined by their path, so a stream compares with a whole body.
#[derive(Default)]
struct Stream {
    records: Vec<Record>,
    leaves: usize,
    deltas: BTreeMap<String, Delta>,
    events: BTreeMap<&'static str, DeltaEvent>,
}

struct Delta {
    mac: hmac::Context,
    len: usize,
    count: usize,
    event: &'static str,
}

/// The one record of all the delta events with the same name.
struct DeltaEvent {
    record: usize,
    seen: HashSet<String>,
    leaves: Vec<Leaf>,
}

impl Stream {
    fn event(&mut self, event: &Event<'_>, key: &hmac::Key) -> ControlFlow<()> {
        let name = known_event(event.name).unwrap_or("{*}");
        let mut leaves = event.doc.as_ref().map_or_else(Vec::new, |doc| leaves(doc, key));
        if (name.is_empty() || name.contains("delta")) && leaves.iter().any(Leaf::is_delta) {
            self.delta(name, leaves, event.doc.as_ref(), key);
            return ControlFlow::Continue(());
        }
        if self.leaves + leaves.len() > MAX_LEAVES_PER_RECORD {
            let rest = MAX_LEAVES_PER_RECORD.saturating_sub(self.leaves);
            if rest == 0 {
                if let Some(last) = self.records.last_mut().filter(|last| !last.leaves.iter().any(Leaf::is_cut)) {
                    last.leaves.push(Leaf::cut());
                }
                return ControlFlow::Break(());
            }
            leaves.truncate(rest);
            leaves.push(Leaf::cut());
        }
        self.leaves += leaves.len();
        self.records.push(Record { event: name.to_owned(), leaves });
        ControlFlow::Continue(())
    }

    fn delta(&mut self, name: &'static str, leaves: Vec<Leaf>, doc: Option<&Doc<'_>>, key: &hmac::Key) {
        let records = &mut self.records;
        let event = self.events.entry(name).or_insert_with(|| {
            records.push(Record { event: name.to_owned(), leaves: Vec::new() });
            DeltaEvent { record: records.len() - 1, seen: HashSet::new(), leaves: Vec::new() }
        });
        for leaf in leaves {
            if leaf.is_delta() {
                let text = doc.filter(|doc| doc.strict()).and_then(|doc| text_at(&doc.value, &leaf.path, 0)).unwrap_or("");
                let new = || Delta { mac: hmac::Context::with_key(key), len: 0, count: 0, event: name };
                let delta = self.deltas.entry(leaf.path).or_insert_with(new);
                delta.mac.update(text.as_bytes());
                delta.len += text.len();
                delta.count += 1;
            } else if !event.seen.contains(&leaf.path) {
                event.seen.insert(leaf.path.clone());
                event.leaves.push(leaf);
            }
        }
    }

    /// A path belongs to the event that had it first. An event that owns none keeps its empty record.
    fn finish(mut self) -> Vec<Record> {
        let mut texts: BTreeMap<&str, Vec<Leaf>> = BTreeMap::new();
        for (path, delta) in self.deltas {
            let leaf = Leaf { len: delta.len, hash: short_hash(&delta.mac.sign()), deltas: delta.count, ..Leaf::new(&path, "string") };
            texts.entry(delta.event).or_default().push(leaf);
        }
        for (name, texts) in texts {
            if let Some(event) = self.events.get_mut(name) {
                self.records[event.record].leaves = std::mem::take(&mut event.leaves).into_iter().chain(texts).collect();
            }
        }
        self.records
    }
}

/// The first string whose path in the document, with the real names of the keys, is `path`. A collapsed path has
/// none, so its text stays out of the shape.
fn text_at<'a>(v: &'a Json<'_>, path: &str, at: usize) -> Option<&'a str> {
    let rest = &path[at..];
    match v {
        Json::Text(text) if rest.is_empty() => Some(text),
        Json::Object(all) => {
            let dot = usize::from(at > 0);
            let rest = if dot == 1 { rest.strip_prefix('.')? } else { rest };
            all.iter().filter(|(key, _)| rest.starts_with(&**key)).find_map(|(key, child)| text_at(child, path, at + dot + key.len()))
        }
        Json::Array(all) if rest.starts_with("[]") => all.iter().find_map(|child| text_at(child, path, at + 2)),
        _ => None,
    }
}

fn short_hash(tag: &hmac::Tag) -> String {
    util::hex(&tag.as_ref()[..12])
}

/// The event names that a record keeps. They are enum values of a field too.
fn known_event(name: &str) -> Option<&'static str> {
    const EVENTS: [&str; 23] = [
        "",
        "message_start",
        "content_block_start",
        "content_block_delta",
        "content_block_stop",
        "message_delta",
        "message_stop",
        "ping",
        "error",
        "response.created",
        "response.done",
        "response.completed",
        "response.output_item.added",
        "response.output_item.done",
        "response.content_part.added",
        "response.content_part.done",
        "response.text.delta",
        "response.text.done",
        "response.output_text.delta",
        "response.output_text.done",
        "response.function_call_arguments.delta",
        "response.function_call_arguments.done",
        "rate_limits.updated",
    ];
    EVENTS.into_iter().find(|event| *event == name)
}

fn enum_field(name: &str) -> bool {
    matches!(name, "type" | "role" | "object" | "finish_reason" | "stop_reason" | "status" | "event" | "model")
        || known_event(name).is_some()
}

/// The text has 1 to `max` characters: ASCII letters, digits and those of `also`.
pub(crate) fn made_of(text: &str, max: usize, also: &[u8]) -> bool {
    (1..=max).contains(&text.len()) && text.bytes().all(|c| c.is_ascii_alphanumeric() || also.contains(&c))
}

fn leaves(doc: &Doc<'_>, key: &hmac::Key) -> Vec<Leaf> {
    let mut walk = Walk { key, path: String::new(), leaves: Vec::new() };
    walk.value(&doc.value, "", false, false, 0);
    walk.leaves
}

struct Walk<'k> {
    key: &'k hmac::Key,
    path: String,
    leaves: Vec<Leaf>,
}

impl Walk<'_> {
    fn leaf(&mut self, kind: &str) {
        self.leaves.push(Leaf::new(&self.path, kind));
    }

    /// `in_text`: the value was in a string of JSON. `in_data`: a user or a tool chose the names above it.
    fn value(&mut self, v: &Json<'_>, parent: &str, in_text: bool, in_data: bool, depth: usize) {
        if self.leaves.len() >= MAX_LEAVES_PER_EVENT {
            // The shape must say that it was cut, or a diff reports the rest of the fields as lost.
            if self.leaves.len() == MAX_LEAVES_PER_EVENT {
                self.leaves.push(Leaf::cut());
            }
            return;
        }
        let len = self.path.len();
        if depth > MAX_DEPTH {
            join(&mut self.path, "{cut}");
            self.leaf("cut");
            self.path.truncate(len);
            return;
        }
        match v {
            Json::Object(all) if all.is_empty() => self.leaf("object"),
            Json::Array(all) if all.is_empty() => self.leaf("array"),
            Json::Object(all) => {
                let in_data = in_data || shape::data_parent(parent);
                let names = in_data || in_text || shape::wide_object(all.len()) || shape::dynamic_parent(parent) || self.in_tool_input();
                for (key, child) in all {
                    let field = !names && made_of(key, 64, b"_$-") && !shape::generated_id(key);
                    join(&mut self.path, if field { key } else { "{*}" });
                    self.value(child, key, in_text, in_data, depth + 1);
                    self.path.truncate(len);
                }
            }
            Json::Array(all) => {
                self.path.push_str("[]");
                all.iter().for_each(|child| self.value(child, parent, in_text, in_data, depth + 1));
                self.path.truncate(len);
            }
            Json::Text(text) => self.text(text, parent, in_text, in_data, depth),
            Json::Number => self.leaf("number"),
            Json::Bool => self.leaf("boolean"),
            Json::Null => self.leaf("null"),
        }
    }

    fn text(&mut self, text: &str, parent: &str, in_text: bool, in_data: bool, depth: usize) {
        let trimmed = text.trim();
        let json = |open, close| trimmed.starts_with(open) && trimmed.ends_with(close);
        if !in_text
            && (json('{', '}') || json('[', ']'))
            && let Some(doc) = json::first(trimmed.as_bytes())
        {
            let len = self.path.len();
            self.path.push_str("#json");
            self.value(&doc.value, parent, true, in_data, depth + 1);
            self.path.truncate(len);
            return;
        }
        let name = self.path.rsplit_once('.').map_or(parent, |(_, last)| last).trim_end_matches(['[', ']']);
        let is_enum = !in_text && !in_data && !self.in_tool_input() && enum_field(name) && made_of(text, 64, b"_.:/-");
        self.leaves.push(if is_enum {
            Leaf { enum_value: text.to_owned(), ..Leaf::new(&self.path, "string") }
        } else {
            Leaf { len: text.len(), hash: short_hash(&hmac::sign(self.key, text.as_bytes())), ..Leaf::new(&self.path, "string") }
        });
    }

    /// Under the arguments of an Anthropic tool call.
    fn in_tool_input(&self) -> bool {
        self.path.contains("content[].input")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &[u8] = b"12345678901234567890123456789012";

    /// The leaves of a body as "path type" with the length, the enum and the count of deltas.
    fn shown(body: &str, sse: bool) -> Vec<String> {
        let leaf = |l: &Leaf| {
            let number = |name: &str, n| if n > 0 { format!(" {name}{n}") } else { String::new() };
            format!(
                "{} {}{}{}{}",
                l.path,
                l.kind,
                number("len", l.len),
                number("deltas", l.deltas),
                if l.enum_value.is_empty() { String::new() } else { format!(" ={}", l.enum_value) }
            )
        };
        let record = |r: &Record| format!("{}: {}", r.event, r.leaves.iter().map(leaf).collect::<Vec<_>>().join(", "));
        reduce(body.as_bytes(), sse, KEY).records.iter().map(record).collect()
    }

    #[test]
    fn a_shape_keeps_no_name_and_no_text_of_a_user() {
        for (body, want) in [
            ("", ": invalid"),
            ("not json", ": invalid"),
            (r#"{"type":"message_start","custom":"secret"}"#, ": custom string len6, type string =message_start"),
            (r#"{"arguments":"{\"my secret file\":1,\"status\":\"abc\"}"}"#, ": arguments#json.{*} number, arguments#json.{*} string len3"),
            (r#"{"x');require('child_process')":123}"#, ": {*} number"),
            (
                r#"{"messages":[{"content":[{"input":{"my_arg":1,"status":"/home/x"}}]}]}"#,
                ": messages[].content[].input.{*} number, messages[].content[].input.{*} string len7",
            ),
            (r#"{"b":[],"a":{},"c":[null,true]}"#, ": a object, b array, c[] null, c[] boolean"),
        ] {
            assert_eq!(shown(body, false), [want.replace(": invalid", ":  invalid")], "{body}");
        }
    }

    #[test]
    fn a_text_in_pieces_has_the_hash_of_the_whole_text() {
        let text = "This is a long sentence that will be split into many small chunks.";
        let events = text.as_bytes().chunks(3).map(|piece| {
            format!(
                "event: content_block_delta\ndata: {{\"type\":\"content_block_delta\",\"index\":0,\"delta\":{{\"text\":\"{}\"}}}}\n\n",
                String::from_utf8_lossy(piece)
            )
        });
        let stream = reduce(events.collect::<String>().as_bytes(), true, KEY);
        let whole = reduce(format!("{{\"text\":\"{text}\"}}").as_bytes(), false, KEY);
        let [record] = &stream.records[..] else { panic!("{stream:?}") };
        assert_eq!(record.leaves.iter().map(|l| &*l.path).collect::<Vec<_>>(), ["index", "type", "delta.text"]);
        let (joined, one) = (&record.leaves[2], &whole.records[0].leaves[0]);
        assert_eq!((&joined.hash, joined.len, joined.deltas), (&one.hash, one.len, 22));
    }

    #[test]
    fn a_path_belongs_to_the_event_that_had_it_first() {
        let stream = "event: message_delta\ndata: {\"delta\":{\"text\":\"a\"}}\n\n\
                      event: content_block_delta\ndata: {\"n\":1,\"delta\":{\"text\":\"b\"}}\n\nevent: IGNORE_x\ndata: {broken\n\n";
        assert_eq!(shown(stream, true), ["message_delta: delta.text string len2 deltas2", "content_block_delta: ", "{*}: "]);
        let record = reduce(stream.as_bytes(), true, KEY);
        assert!(
            gojson::marshal_string(&record).ends_with(r#"{"event":"content_block_delta","leaves":null},{"event":"{*}","leaves":null}]}"#)
        );
        assert_eq!(gojson::parse_as::<ShapeRecord>(&gojson::marshal(&record)).unwrap(), record);
    }

    #[test]
    fn a_shape_says_where_it_was_cut() {
        let deep = "{\"a\":".repeat(14) + "1" + &"}".repeat(14);
        assert_eq!(shown(&deep, false), [format!(": {}{{cut}} cut", "a.".repeat(13))]);
        let items = |n: usize| vec!["\"x\""; n].join(",");
        let big = reduce(format!("{{\"m\":[{}]}}", items(MAX_LEAVES_PER_EVENT + 10)).as_bytes(), false, KEY);
        assert_eq!((big.records[0].leaves.len(), big.has_cut_leaf()), (MAX_LEAVES_PER_EVENT + 1, true));
        // Four events of 1,400 leaves pass the limit of a record: the fourth is cut, and the fifth ends the shape.
        let stream = reduce(format!("event: ping\ndata: {{\"m\":[{}]}}\n\n", items(1400)).repeat(6).as_bytes(), true, KEY);
        assert_eq!(stream.records.iter().map(|r| r.leaves.len()).collect::<Vec<_>>(), [1400, 1400, 1400, 801]);
        assert!(stream.records[3].leaves[800].is_cut());
    }
}
