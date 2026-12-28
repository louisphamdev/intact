//! The structure of a JSON document: the path of each field and the types found there.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fmt;
use std::ops::{BitOrAssign, ControlFlow};

use intact_core::util;

use crate::json::{self, Doc, Json};

/// Limits keep one huge document from costing more than it tells.
const MAX_DEPTH: usize = 12;
const MAX_PATHS: usize = 1500;

/// Parents of names that a client or a provider chose (tool parameters, question names, message ids), not of the
/// fields of the API.
pub fn dynamic_parent(key: &str) -> bool {
    matches!(key, "properties" | "patternProperties" | "$defs" | "definitions" | "answers" | "criteria" | "legend" | "probabilities")
}

/// Parents of values that a user or a tool chose: their keys collapse to "{*}" and nothing under them is learned
/// but the type of each value. The "properties" of a tool schema are not one of them: the blacklist acts on the
/// schema keywords under it.
pub fn data_parent(key: &str) -> bool {
    matches!(key, "args" | "arguments" | "metadata" | "client_metadata" | "extra_body" | "headers")
}

/// A very wide object is a map of names, not a record of fields: a Responses object has about 40 fields.
pub fn wide_object(keys: usize) -> bool {
    keys > 96
}

/// The key is a name that a client or a provider made up, not a field of the API: a hex blob, a name with three or
/// more digits, or the shape "prefix_random". The last one also fits field names such as top_logprobs, so a real
/// field name is exempt from it.
pub fn generated_id(key: &str) -> bool {
    random_id(key) || prefixed_id(key) && !real_field_name(key)
}

fn random_id(key: &str) -> bool {
    key.len() >= 16 && key.bytes().all(|c| c.is_ascii_hexdigit() || c == b'-')
        || key.bytes().filter(u8::is_ascii_digit).count() >= 3 && !key.contains('\n')
}

fn prefixed_id(key: &str) -> bool {
    key.split_once('_').is_some_and(|(prefix, random)| {
        (2..=6).contains(&prefix.len())
            && prefix.bytes().all(|c| c.is_ascii_lowercase())
            && random.len() >= 8
            && random.bytes().all(|c| c.is_ascii_alphanumeric())
    })
}

/// A documented field in snake case: lower case, an underscore, no long run of digits and no long part.
fn real_field_name(key: &str) -> bool {
    key.contains('_')
        && key.starts_with(|c: char| c.is_ascii_lowercase())
        && key.split('_').all(|part| {
            (1..=20).contains(&part.len())
                && part.bytes().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
                && !part.as_bytes().windows(4).any(|run| run.iter().all(u8::is_ascii_digit))
        })
}

/// The path that an older version learned for `path`: it took real field names for generated ids. `None` when the
/// two rules agree.
pub fn legacy_path(path: &str) -> Option<String> {
    let mut changed = false;
    let old = path.split('.').map(|segment| {
        let base = segment.trim_end_matches(['[', ']']);
        if prefixed_id(base) && !random_id(base) && real_field_name(base) {
            changed = true;
            return format!("{{*}}{}", &segment[base.len()..]);
        }
        segment.to_owned()
    });
    let old = old.collect::<Vec<_>>().join(".");
    changed.then_some(old)
}

/// The types seen at a path. No type but null has the value 0.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Types(u8);

/// The name of each bit, in the order in which a set prints them.
const TYPES: [&str; 5] = ["array", "boolean", "number", "object", "string"];

impl Types {
    fn of(v: &Json<'_>) -> Self {
        Self(match v {
            Json::Null => 0,
            Json::Array(_) => 1,
            Json::Bool => 2,
            Json::Number => 4,
            Json::Object(_) => 8,
            Json::Text(_) => 16,
        })
    }

    /// Reads "number|string".
    pub fn parse(text: &str) -> Self {
        Self(text.split('|').filter_map(|name| TYPES.iter().position(|t| *t == name)).fold(0, |set, bit| set | 1 << bit))
    }

    pub fn is_null(self) -> bool {
        self.0 == 0
    }

    /// Whether each type of the set but null is in `other`.
    pub fn subset_of(self, other: Self) -> bool {
        self.0 & !other.0 == 0
    }
}

impl BitOrAssign for Types {
    fn bitor_assign(&mut self, other: Self) {
        self.0 |= other.0;
    }
}

impl fmt::Display for Types {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.is_null() {
            return f.write_str("null");
        }
        let names = TYPES.iter().enumerate().filter(|(bit, _)| self.0 & 1 << bit != 0).map(|(_, name)| *name);
        f.write_str(&names.collect::<Vec<_>>().join("|"))
    }
}

/// The field paths of a document with the types at each: "messages[].content[].type" → "string". A key that is a
/// name and not a field collapses to "{*}".
pub fn paths(doc: &Json<'_>) -> BTreeMap<String, Types> {
    let mut out = BTreeMap::new();
    walk(doc, &mut String::new(), "", 0, &mut out);
    out
}

fn walk(v: &Json<'_>, path: &mut String, parent: &str, depth: usize, out: &mut BTreeMap<String, Types>) {
    if out.len() >= MAX_PATHS || depth > MAX_DEPTH {
        return;
    }
    if !path.is_empty() {
        see(path, v, out);
    }
    let len = path.len();
    match v {
        Json::Object(all) => {
            let data = data_parent(parent);
            let names = data || dynamic_parent(parent) || wide_object(all.len());
            for (key, child) in all {
                join(path, if names || generated_id(key) { "{*}" } else { key });
                if data {
                    see(path, child, out)
                } else {
                    walk(child, path, key, depth + 1, out)
                }
                path.truncate(len);
            }
        }
        Json::Array(all) => {
            path.push_str("[]");
            all.iter().for_each(|child| walk(child, path, parent, depth + 1, out));
            path.truncate(len);
        }
        _ => {}
    }
}

fn see(path: &str, v: &Json<'_>, out: &mut BTreeMap<String, Types>) {
    match out.get_mut(path) {
        Some(types) => *types |= Types::of(v),
        None => _ = out.insert(path.to_owned(), Types::of(v)),
    }
}

/// Puts a segment at the end of a path.
pub fn join(path: &mut String, segment: &str) {
    if !path.is_empty() {
        path.push('.');
    }
    path.push_str(segment);
}

/// One JSON object of a stream of server-sent events. The name is its "type" field or its "event:" line, and the
/// document is `None` when the JSON is broken.
pub struct Event<'a> {
    pub name: &'a str,
    pub body: &'a [u8],
    pub doc: Option<Doc<'a>>,
}

/// Calls `each` for the events in turn, so only one document is in memory. Data that is no object, such as [DONE],
/// is skipped.
pub fn split_sse(stream: &[u8], mut each: impl FnMut(Event<'_>) -> ControlFlow<()>) {
    let mut name = Cow::Borrowed("");
    let mut data: Vec<&[u8]> = Vec::new();
    // The end of the stream closes its last event.
    for line in stream.split(|c| *c == b'\n').chain([&b""[..]]) {
        let line = &line[..line.iter().rposition(|c| *c != b'\r').map_or(0, |last| last + 1)];
        if let Some(text) = line.strip_prefix(b"event:") {
            name = util::utf8(text);
        } else if let Some(text) = line.strip_prefix(b"data:") {
            data.push(text.strip_prefix(b" ").unwrap_or(text));
        } else if line.is_empty() {
            let body = if let [one] = data[..] { Cow::Borrowed(one) } else { Cow::Owned(data.join(&b'\n')) };
            if body.starts_with(b"{") {
                let mut doc = json::first(&body);
                let kind = doc.as_mut().filter(|doc| doc.whole).and_then(|doc| doc.kind.take());
                let event = Event { name: kind.as_deref().unwrap_or(name.trim()), body: &body, doc };
                if each(event).is_break() {
                    return;
                }
            }
            name = Cow::Borrowed("");
            data.clear();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shown(doc: &str) -> String {
        let doc = json::first(doc.as_bytes()).unwrap();
        paths(&doc.value).iter().map(|(path, types)| format!("{path}={types}")).collect::<Vec<_>>().join(" ")
    }

    #[test]
    fn names_collapse_and_fields_stay() {
        for (doc, want) in [
            (
                r#"{"n":1,"stop":null,"usage":{"items":{"msg_01a0c758abcdef":{"in":1}}}}"#,
                "n=number stop=null usage=object usage.items=object usage.items.{*}=object usage.items.{*}.in=number",
            ),
            (r#"{"properties":{"city":{"type":"string"}}}"#, "properties=object properties.{*}=object properties.{*}.type=string"),
            (r#"{"metadata":{"a":1,"b":{"c":2},"d":null}}"#, "metadata=object metadata.{*}=number|object"),
            (r#"{"a":[null,1,"x",[true]]}"#, "a=array a[]=array|number|string a[][]=boolean"),
            (r#"{"top_logprobs":2,"safety_identifier":"u"}"#, "safety_identifier=string top_logprobs=number"),
            (r#"{"call_abc12345":1}"#, "{*}=number"),
        ] {
            assert_eq!(shown(doc), want);
        }
    }

    #[test]
    fn a_document_is_cut_by_depth_and_by_count() {
        let deep = "{\"a\":".repeat(20) + "1" + &"}".repeat(20);
        assert_eq!(paths(&json::first(deep.as_bytes()).unwrap().value).len(), MAX_DEPTH);
        let objects: Vec<_> = (0..40)
            .map(|i| format!("\"{}\":{{{}}}", letters(i), (0..60).map(|k| format!("\"{}\":1", letters(k))).collect::<Vec<_>>().join(",")))
            .collect();
        assert_eq!(paths(&json::first(format!("{{{}}}", objects.join(",")).as_bytes()).unwrap().value).len(), MAX_PATHS);
    }

    fn letters(n: u8) -> String {
        [b'a' + n / 26, b'a' + n % 26].map(char::from).iter().collect()
    }

    #[test]
    fn a_stream_is_split_into_its_objects() {
        let stream = b"event: response.created\r\ndata: {\"type\":\"response.created\",\"a\":1}\r\n\r\ndata: {\"choices\":[]}\n\n\
                       : comment\nevent: x \ndata:{\"a\":\ndata: 1}\n\ndata: [DONE]\n\n\
                       event: y\ndata: {broken\n\nevent: z\n\nevent: v\ndata: {\"type\":1,\"type\":\"a\"}\n\n\
                       data: {\"type\":\"a\",\"Type\":\"b\"}\n\ndata: {\"TYPE\":\"last\"}";
        let mut seen = Vec::new();
        split_sse(stream, |e| {
            seen.push((e.name.to_owned(), String::from_utf8_lossy(e.body).into_owned(), e.doc.is_some()));
            ControlFlow::Continue(())
        });
        let want = [
            ("response.created", "{\"type\":\"response.created\",\"a\":1}", true),
            ("", "{\"choices\":[]}", true),
            ("x", "{\"a\":\n1}", true),
            ("y", "{broken", false),
            ("v", "{\"type\":1,\"type\":\"a\"}", true),
            ("b", "{\"type\":\"a\",\"Type\":\"b\"}", true),
            ("last", "{\"TYPE\":\"last\"}", true),
        ];
        assert_eq!(seen, want.map(|(name, body, ok)| (name.to_owned(), body.to_owned(), ok)));
    }
}
