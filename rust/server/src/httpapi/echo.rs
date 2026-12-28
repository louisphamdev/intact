//! Edits an answer on its way to the caller: the model id, the shortened tool names and the usage that intact
//! asked for.

use std::sync::LazyLock;

use hyper::header::{CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_TYPE, HeaderMap};
use regex::bytes::Regex;
use serde_json::{Map, Value};

use intact_core::{gojson, net};

/// It puts back the model id the caller sent, because intact removed its provider prefix on the way in, and it
/// takes out usage that intact asked for on the caller's behalf. The usage tap reads the upstream bytes before
/// this editor, so the counter still sees everything.
pub struct ReplyEditor {
    /// The caller's model id as a JSON string.
    model: Option<Vec<u8>>,
    drop_usage: bool,
    /// A tool name that intact shortened and the caller's own, as JSON strings.
    names: Vec<(Vec<u8>, Vec<u8>)>,
    stream: bool,
    /// An encoded body passes through as it came.
    off: bool,
    pending: Vec<u8>,
}

static MODEL_FIELD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"(?-u)"model"\s*:\s*"(?:[^"\\]|\\.)*""#).expect("a constant"));
static NULL_USAGE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?-u),\s*"usage"\s*:\s*null|"usage"\s*:\s*null\s*,?"#).expect("a constant"));

/// The bounds of the first blank line of an SSE frame: from the first line break of the pair to the end of the
/// second. CR, LF and CRLF are line breaks, and a CRLF counts as one. A trailing lone CR is not a break until
/// `last`, so a CRLF split across writes is never read as two.
pub fn frame_end(b: &[u8], last: bool) -> Option<(usize, usize)> {
    let (mut line, mut previous) = (0, None);
    let mut i = 0;
    while i < b.len() {
        let at = i;
        i += 1;
        match b[at] {
            b'\n' => {}
            b'\r' if i == b.len() && !last => return None,
            b'\r' => i += usize::from(b.get(i) == Some(&b'\n')),
            _ => continue,
        }
        if at == line
            && let Some(start) = previous
        {
            return Some((start, i));
        }
        (previous, line) = (Some(at), i);
    }
    None
}

/// The lines of an SSE fragment, split on CR, LF or CRLF, without a last empty one.
pub fn sse_lines(mut b: &[u8]) -> impl Iterator<Item = &[u8]> {
    std::iter::from_fn(move || {
        if b.is_empty() {
            return None;
        }
        let Some(end) = b.iter().position(|c| matches!(c, b'\r' | b'\n')) else { return Some(std::mem::take(&mut b)) };
        let line = &b[..end];
        b = &b[end + 1 + usize::from(b[end..].starts_with(b"\r\n"))..];
        Some(line)
    })
}

impl ReplyEditor {
    /// `None` when there is nothing to edit.
    pub fn new(
        caller_model: &str,
        upstream_model: &str,
        drop_usage: bool,
        names: impl IntoIterator<Item = (String, String)>,
    ) -> Option<Self> {
        let model = (!caller_model.is_empty() && caller_model != upstream_model).then(|| gojson::marshal(caller_model));
        let names: Vec<_> = names.into_iter().map(|(short, long)| (gojson::marshal(&short), gojson::marshal(&long))).collect();
        (model.is_some() || drop_usage || !names.is_empty()).then_some(Self {
            model,
            drop_usage,
            names,
            stream: false,
            off: false,
            pending: Vec::new(),
        })
    }

    /// Reads the head of the answer before it goes out.
    pub fn head(&mut self, headers: &mut HeaderMap) {
        if !net::header(headers, CONTENT_ENCODING.as_str()).is_empty() {
            self.off = true;
        } else {
            self.stream = net::header(headers, CONTENT_TYPE.as_str()).contains("event-stream");
            headers.remove(CONTENT_LENGTH);
        }
    }

    /// Whole frames only: a half frame waits for the rest of itself, and a whole body for its end.
    pub fn write(&mut self, bytes: &[u8]) -> Vec<u8> {
        if self.off {
            return bytes.to_vec();
        }
        self.pending.extend_from_slice(bytes);
        let mut out = Vec::new();
        if !self.stream {
            return out;
        }
        let mut done = 0;
        while let Some((_, end)) = frame_end(&self.pending[done..], false) {
            out.extend(self.frame(self.pending[done..done + end].to_vec()));
            done += end;
        }
        self.pending.drain(..done);
        out
    }

    /// Closes a partial frame, so a frame written after it starts at its own delimiter. The tail is malformed by
    /// definition; it is rewritten and closed rather than swallowing the next frame.
    pub fn end_pending(&mut self) -> Vec<u8> {
        let rest = std::mem::take(&mut self.pending);
        if rest.is_empty() || !self.stream {
            return rest;
        }
        let mut out = self.frame(rest);
        if !out.is_empty() {
            out.extend_from_slice(b"\n\n");
        }
        out
    }

    pub fn finish(&mut self) -> Vec<u8> {
        let mut rest = std::mem::take(&mut self.pending);
        if !self.stream {
            return self.set_model(rest);
        }
        let mut out = Vec::new();
        while !rest.is_empty() {
            let end = frame_end(&rest, true).map_or(rest.len(), |(_, end)| end);
            let next = rest.split_off(end);
            out.extend(self.frame(rest));
            rest = next;
        }
        out
    }

    /// Edits one SSE frame. An empty result drops it.
    fn frame(&self, frame: Vec<u8>) -> Vec<u8> {
        if !self.drop_usage || !contains(&frame, br#""usage""#) {
            return self.set_model(frame);
        }
        if usage_only(&frame) {
            return Vec::new();
        }
        self.set_model(NULL_USAGE.replace_all(&frame, &b""[..]).into_owned())
    }

    /// Replaces the first model value, the top-level one in every shape that intact relays. A "model" inside a
    /// string is escaped and never matches.
    fn set_model(&self, mut b: Vec<u8>) -> Vec<u8> {
        for (short, long) in &self.names {
            b = replace_all(b, short, long);
        }
        if let Some(model) = &self.model
            && let Some(found) = MODEL_FIELD.find(&b)
        {
            let range = found.range();
            b.splice(range, br#""model":"#.iter().chain(model).copied());
        }
        b
    }
}

pub fn contains(b: &[u8], needle: &[u8]) -> bool {
    b.windows(needle.len()).any(|w| w == needle)
}

fn replace_all(b: Vec<u8>, from: &[u8], to: &[u8]) -> Vec<u8> {
    if !contains(&b, from) {
        return b;
    }
    let mut out = Vec::with_capacity(b.len());
    let mut rest = &b[..];
    while let Some(at) = rest.windows(from.len()).position(|w| w == from) {
        out.extend_from_slice(&rest[..at]);
        out.extend_from_slice(to);
        rest = &rest[at + from.len()..];
    }
    out.extend_from_slice(rest);
    out
}

/// The chunk that carries usage and no choice.
fn usage_only(frame: &[u8]) -> bool {
    let Some(data) = sse_lines(frame).find_map(|line| line.trim_ascii().strip_prefix(b"data:")) else { return false };
    let Ok(Value::Object(chunk)) = gojson::parse_exact(data) else { return false };
    let no_choices = match chunk.get("choices") {
        None | Some(Value::Null) => true,
        Some(Value::Array(all)) => all.is_empty(),
        Some(_) => return false,
    };
    no_choices && chunk.get("usage").is_some_and(|u| !u.is_null())
}

/// Asks a Chat Completions stream for its usage, so intact can count it. `None` when the body asks for it
/// already or is no stream. Only the stream_options value is rewritten, every other byte stays as sent.
pub fn with_usage(body: &[u8]) -> Option<Vec<u8>> {
    let Ok(Value::Object(top)) = gojson::parse_exact(body) else { return None };
    let options = match top.get("stream_options") {
        None | Some(Value::Null) => &Map::new(),
        Some(Value::Object(options)) => options,
        Some(_) => return None,
    };
    if top.get("stream") != Some(&Value::Bool(true)) {
        return None;
    }
    match options.get("include_usage") {
        None | Some(Value::Null | Value::Bool(false)) => {}
        Some(_) => return None,
    }
    let Some(range) = gojson::top_level_value(body, "stream_options") else {
        let brace = body.iter().position(|c| *c == b'{')? + 1;
        let comma: &[u8] = if body[brace..].trim_ascii_start().first().is_some_and(|c| *c != b'}') { b"," } else { b"" };
        return Some([&body[..brace], br#""stream_options":{"include_usage":true}"#, comma, &body[brace..]].concat());
    };
    let mut options = options.clone();
    options.insert("include_usage".into(), Value::Bool(true));
    Some(gojson::splice(body, range, &gojson::marshal(&options)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edited(editor: &mut ReplyEditor, text: &str, piece: usize) -> String {
        let mut out = Vec::new();
        for bytes in text.as_bytes().chunks(piece) {
            out.extend(editor.write(bytes));
        }
        out.extend(editor.finish());
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn a_stream_gets_the_callers_names_wherever_it_is_cut() {
        let text = "data: {\"model\":\"m\",\"choices\":[{\"n\":\"sh\"}],\"usage\":null}\r\n\r\ndata: {\"choices\":[],\"usage\":{\"a\":1}}\n\ndata: [DONE]\n\ndata: tail";
        let want = "data: {\"model\":\"p/m\",\"choices\":[{\"n\":\"a_long_name\"}]}\r\n\r\ndata: [DONE]\n\ndata: tail";
        for piece in 1..text.len() {
            let mut editor = ReplyEditor::new("p/m", "m", true, [("sh".to_owned(), "a_long_name".to_owned())]).unwrap();
            let mut headers = HeaderMap::new();
            net::set_header(&mut headers, "Content-Type", "text/event-stream");
            net::set_header(&mut headers, "Content-Length", "9");
            editor.head(&mut headers);
            assert!(headers.get(CONTENT_LENGTH).is_none());
            assert_eq!(edited(&mut editor, text, piece), want, "{piece}");
        }
    }

    #[test]
    fn a_half_frame_is_closed_before_an_error_event() {
        let mut editor = ReplyEditor::new("p/m", "m", false, []).unwrap();
        editor.stream = true;
        assert!(editor.write(b"data: {\"model\":\"m\"").is_empty());
        assert_eq!(editor.end_pending(), b"data: {\"model\":\"p/m\"\n\n");
        assert!(editor.end_pending().is_empty());
    }

    #[test]
    fn a_whole_body_waits_for_its_end_and_an_encoded_one_passes() {
        let mut editor = ReplyEditor::new("p/m", "m", false, []).unwrap();
        assert_eq!(
            edited(&mut editor, r#"{"text":"\"model\":\"m\"", "model" : "m","x":{"model":"m"}}"#, 3),
            r#"{"text":"\"model\":\"m\"", "model":"p/m","x":{"model":"m"}}"#
        );
        let mut headers = HeaderMap::new();
        net::set_header(&mut headers, "Content-Encoding", "gzip");
        editor.head(&mut headers);
        assert_eq!(editor.write(br#""model":"m""#), br#""model":"m""#);
        assert!(ReplyEditor::new("m", "m", false, []).is_none());
    }

    #[test]
    fn usage_is_asked_for_once() {
        for (body, want) in [
            (r#"{"stream":true,"a":1.0}"#, Some(r#"{"stream_options":{"include_usage":true},"stream":true,"a":1.0}"#)),
            (
                r#"{ "stream":true,"stream_options": {"x":1.0} }"#,
                Some(r#"{ "stream":true,"stream_options": {"include_usage":true,"x":1.0} }"#),
            ),
            (r#"{"stream":true,"stream_options":null}"#, Some(r#"{"stream":true,"stream_options":{"include_usage":true}}"#)),
            (r#"{"stream":true,"stream_options":{"include_usage":true}}"#, None),
            (r#"{"stream":false}"#, None),
            ("[]", None),
        ] {
            assert_eq!(with_usage(body.as_bytes()).map(|b| String::from_utf8(b).unwrap()).as_deref(), want, "{body}");
        }
    }
}
