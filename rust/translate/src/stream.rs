//! Server-sent events, and the chunks of a Chat Completions stream.

use intact_core::gojson;
use serde::{Serialize, Serializer};
use serde_json::Value;

use crate::common::{Stream, new_id, now};

/// The longest line with its end that a stream may have.
const MAX_LINE: usize = 16 << 20;
const TOO_LONG: &str = "bufio.Scanner: token too long";

/// Takes the events of a stream apart. A piece can end anywhere, so only a line without an end is kept.
#[derive(Default)]
struct Events {
    line: Vec<u8>,
    event: String,
    /// The `data` lines of the open event, with a line feed between two.
    data: Vec<u8>,
    has_data: bool,
}

enum Read {
    More,
    /// The reader of the events wants no more.
    Stopped,
    TooLong,
}

/// Where the first line ends, where the next one starts, and how many bytes it took to know that. CR, LF and
/// CRLF are all line breaks. A CR at the end waits for the next byte, so a CRLF in two pieces is one break.
fn line_end(bytes: &[u8]) -> Option<(usize, usize, usize)> {
    let end = bytes.iter().position(|&b| b == b'\n' || b == b'\r')?;
    if bytes[end] == b'\n' {
        return Some((end, end + 1, end + 1));
    }
    bytes.get(end + 1).map(|&b| (end, end + 1 + usize::from(b == b'\n'), end + 2))
}

impl Events {
    fn push(&mut self, mut bytes: &[u8], each: &mut impl FnMut(&str, &[u8]) -> bool) -> Read {
        if bytes.is_empty() {
            return Read::More;
        }
        if !self.line.is_empty() {
            let held_cr = self.line.last() == Some(&b'\r');
            let (end, next, need) = if held_cr {
                (0, usize::from(bytes[0] == b'\n'), 1)
            } else if let Some(found) = line_end(bytes) {
                found
            } else {
                self.line.extend_from_slice(bytes);
                return if self.line.len() >= MAX_LINE { Read::TooLong } else { Read::More };
            };
            if self.line.len() + need > MAX_LINE {
                return Read::TooLong;
            }
            self.line.extend_from_slice(&bytes[..end]);
            self.line.truncate(self.line.len() - usize::from(held_cr));
            bytes = &bytes[next..];
            let mut line = std::mem::take(&mut self.line);
            let more = self.take(&line, each);
            line.clear();
            self.line = line;
            if !more {
                return Read::Stopped;
            }
        }
        while let Some((end, next, need)) = line_end(bytes) {
            if need > MAX_LINE {
                return Read::TooLong;
            }
            if !self.take(&bytes[..end], each) {
                return Read::Stopped;
            }
            bytes = &bytes[next..];
        }
        self.line.extend_from_slice(bytes);
        if bytes.len() >= MAX_LINE { Read::TooLong } else { Read::More }
    }

    /// The last line needs no end, and the last event no empty line. False when the reader stopped at a complete event.
    fn finish(&mut self, each: &mut impl FnMut(&str, &[u8]) -> bool) -> bool {
        let line = std::mem::take(&mut self.line);
        if !line.is_empty() && !self.take(line.strip_suffix(b"\r").unwrap_or(&line), each) {
            return false;
        }
        self.end(each);
        true
    }

    fn end(&mut self, each: &mut impl FnMut(&str, &[u8]) -> bool) {
        if self.has_data {
            each(&self.event, &self.data);
        }
    }

    fn take(&mut self, line: &[u8], each: &mut impl FnMut(&str, &[u8]) -> bool) -> bool {
        if line.is_empty() {
            let more = !self.has_data || each(&self.event, &self.data);
            self.event.clear();
            self.data.clear();
            self.has_data = false;
            return more;
        }
        if let Some(name) = line.strip_prefix(b"event:") {
            self.event.clear();
            self.event.push_str(String::from_utf8_lossy(name).trim());
        } else if let Some(data) = line.strip_prefix(b"data:") {
            if self.has_data {
                self.data.push(b'\n');
            }
            self.data.extend_from_slice(data.strip_prefix(b" ").unwrap_or(data));
            self.has_data = true;
        }
        true
    }
}

/// What a converter does with the events of a stream.
pub(crate) trait Handler {
    /// Takes one event. False stops the reading.
    fn event(&mut self, event: &str, data: &[u8], out: &mut Vec<u8>) -> bool;
    /// Runs once after the last event. With an error the stream was cut, so it must not close as a complete answer.
    fn end(&mut self, error: Option<&str>, out: &mut Vec<u8>);
}

pub(crate) struct Converter<H> {
    events: Events,
    pub handler: H,
    over: bool,
}

impl<H: Handler> Converter<H> {
    pub fn new(handler: H) -> Self {
        Self { events: Events::default(), handler, over: false }
    }

    fn end(&mut self, error: Option<&str>, out: &mut Vec<u8>) {
        self.over = true;
        self.events = Events::default();
        self.handler.end(error, out);
    }
}

impl<H: Handler> Stream for Converter<H> {
    fn push(&mut self, bytes: &[u8], out: &mut Vec<u8>) {
        if self.over {
            return;
        }
        match self.events.push(bytes, &mut |event, data| self.handler.event(event, data, out)) {
            Read::More => {}
            Read::Stopped => self.end(None, out),
            Read::TooLong => {
                self.events.end(&mut |event, data| self.handler.event(event, data, out));
                self.end(Some(TOO_LONG), out);
            }
        }
    }

    fn finish(&mut self, error: Option<&str>, out: &mut Vec<u8>) {
        if self.over {
            return;
        }
        let cut = self.events.finish(&mut |event, data| self.handler.event(event, data, out));
        self.end(error.filter(|_| cut), out);
    }

    fn over(&self) -> bool {
        self.over
    }
}

/// The payload that ends a Chat Completions stream.
pub(crate) fn is_done(data: &[u8]) -> bool {
    !data.starts_with(b"{") && std::str::from_utf8(data).is_ok_and(|text| text.trim() == "[DONE]")
}

// ---------- writing ----------

/// An object with these keys. Give them in byte order, as Go writes a map.
pub(crate) struct Pairs<'a, V, const N: usize>(pub [(&'a str, V); N]);

impl<V: Serialize, const N: usize> Serialize for Pairs<'_, V, N> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_map(self.0.iter().map(|(key, value)| (key, value)))
    }
}

pub(crate) fn write_data(out: &mut Vec<u8>, v: &impl Serialize) {
    out.extend_from_slice(b"data: ");
    gojson::marshal_to(out, v);
    out.extend_from_slice(b"\n\n");
}

pub(crate) fn write_event(out: &mut Vec<u8>, event: &str, v: &impl Serialize) {
    out.extend_from_slice(b"event: ");
    out.extend_from_slice(event.as_bytes());
    out.push(b'\n');
    write_data(out, v);
}

/// Writes the chunks of one Chat Completions answer.
pub(crate) struct Chunks {
    pub id: String,
    pub model: String,
    created: i64,
}

#[derive(Serialize)]
struct Chunk<'a, D> {
    choices: [Choice<'a, D>; 1],
    created: i64,
    id: &'a str,
    model: &'a str,
    object: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    usage: Option<&'a Value>,
}

#[derive(Serialize)]
struct Choice<'a, D> {
    delta: D,
    finish_reason: Option<&'a str>,
    index: u8,
}

#[derive(Serialize)]
struct ArgumentsDelta<'a, A> {
    function: Pairs<'a, &'a A, 1>,
    index: usize,
}

impl Chunks {
    pub fn new() -> Self {
        Self { id: new_id("chatcmpl-"), model: String::new(), created: now() }
    }

    /// The delta with one key: `content`, `reasoning_content` or `tool_calls`.
    pub fn delta(&self, out: &mut Vec<u8>, key: &str, value: &impl Serialize) {
        self.emit(out, Pairs([(key, value)]), None, None);
    }

    /// More arguments of a tool call.
    pub fn arguments(&self, out: &mut Vec<u8>, index: usize, arguments: &impl Serialize) {
        self.delta(out, "tool_calls", &[ArgumentsDelta { function: Pairs([("arguments", arguments)]), index }]);
    }

    /// The chunk that opens the answer.
    pub fn start(&self, out: &mut Vec<u8>) {
        self.emit(out, Pairs([("content", ""), ("role", "assistant")]), None, None);
    }

    pub fn emit(&self, out: &mut Vec<u8>, delta: impl Serialize, finish_reason: Option<&str>, usage: Option<&Value>) {
        let choices = [Choice { delta, finish_reason, index: 0 }];
        let (id, model) = (self.id.as_str(), self.model.as_str());
        write_data(out, &Chunk { choices, created: self.created, id, model, object: "chat.completion.chunk", usage });
    }

    /// The chunk with the finish reason, and the end of the stream.
    pub fn finish(&self, out: &mut Vec<u8>, reason: &str, usage: Option<&Value>) {
        self.emit(out, Pairs::<&str, 0>([]), Some(reason), usage);
        out.extend_from_slice(b"data: [DONE]\n\n");
    }
}

/// The chunk that ends a stream which failed. No finish reason or `[DONE]` may follow it.
pub(crate) fn write_error(out: &mut Vec<u8>, message: &str) {
    write_data(out, &Pairs([("error", Pairs([("message", message), ("type", "api_error")]))]));
}

#[cfg(test)]
pub(crate) mod testing {
    use super::Stream;

    /// Joins the data of events to a stream. `[DONE]` is an event like the others.
    pub fn sse(events: &[&str]) -> String {
        events.iter().map(|data| format!("data: {data}\n\n")).collect()
    }

    /// What a new converter writes for the text, without the random ids and the time. It must be the same when the text
    /// comes in two pieces, or byte by byte.
    pub fn converted<S: Stream>(new: impl Fn() -> S, text: &str, error: Option<&str>) -> String {
        let random = regex::Regex::new("[0-9a-f]{24}").unwrap();
        let time = regex::Regex::new(r#""(created|created_at)":[0-9]+"#).unwrap();
        let run = |pieces: &[&[u8]]| {
            let (mut stream, mut out) = (new(), Vec::new());
            pieces.iter().for_each(|piece| stream.push(piece, &mut out));
            stream.finish(error, &mut out);
            assert!(stream.over());
            stream.push(b"data: {}\n\n", &mut out);
            stream.finish(None, &mut out);
            time.replace_all(&random.replace_all(std::str::from_utf8(&out).unwrap(), "ID"), "\"$1\":0").into_owned()
        };
        let bytes = text.as_bytes();
        let want = run(&[bytes]);
        for at in 0..bytes.len() {
            assert_eq!(run(&[&bytes[..at], &bytes[at..]]), want, "cut at {at}");
        }
        assert_eq!(run(&bytes.chunks(1).collect::<Vec<_>>()), want, "in bytes");
        want
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Writes each event as `name|data;` and stops at the data `stop`.
    struct Log;
    impl Handler for Log {
        fn event(&mut self, event: &str, data: &[u8], out: &mut Vec<u8>) -> bool {
            out.extend_from_slice(&[event.as_bytes(), b"|", data, b";"].concat());
            data != b"stop"
        }
        fn end(&mut self, error: Option<&str>, out: &mut Vec<u8>) {
            out.extend_from_slice(format!("end {}", error.unwrap_or("-")).as_bytes());
        }
    }

    fn read(pieces: &[&[u8]], error: Option<&str>) -> String {
        let (mut events, mut out) = (Converter::new(Log), Vec::new());
        pieces.iter().for_each(|piece| events.push(piece, &mut out));
        events.finish(error, &mut out);
        assert!(events.over());
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn events_are_the_same_wherever_a_piece_ends() {
        for (text, error, want) in [
            ("data: 1\r\rdata: 2\r\rdata: 3\r\r", None, "|1;|2;|3;end -"),
            ("event: a \r\ndata:x\r\ndata:  é\r\n\r\ndata: 2\n\n", None, "a|x\n é;|2;end -"),
            (": ping\n\nid: 1\nevent: a\n\ndata\ndata:\n\n", None, "|;end -"),
            ("data: 1\n\ndata: cut", Some("unexpected EOF"), "|1;|cut;end unexpected EOF"),
            ("data: cut\r", None, "|cut;end -"),
            // The empty line completes the event, so the reader has stopped before it sees the error.
            ("data: stop\n\ndata: 2\n\n", Some("reset"), "|stop;end -"),
            ("data: stop\r\n\r", Some("reset"), "|stop;end -"),
            ("data: stop\n", Some("reset"), "|stop;end reset"),
        ] {
            let bytes = text.as_bytes();
            assert_eq!(read(&[bytes], error), want, "{text:?}");
            assert_eq!(read(&bytes.chunks(1).collect::<Vec<_>>(), error), want, "{text:?} in bytes");
            for i in 0..bytes.len() {
                for j in i..bytes.len() {
                    assert_eq!(read(&[&bytes[..i], &bytes[i..j], &bytes[j..]], error), want, "{text:?} cut at {i} and {j}");
                }
            }
        }
    }

    #[test]
    fn a_line_has_a_limit() {
        for (len, end, fits) in
            [(MAX_LINE - 1, "\n", true), (MAX_LINE, "\n", false), (MAX_LINE - 2, "\r\n", true), (MAX_LINE - 1, "\r\n", false)]
        {
            let bytes = [b"data: 1\n", &vec![b'x'; len][..], end.as_bytes(), b"\ndata: 2\n\n"].concat();
            let want = if fits { "|1;|2;end -".to_owned() } else { format!("|1;end {TOO_LONG}") };
            assert_eq!(read(&bytes.chunks(65_521).collect::<Vec<_>>(), None), want, "{len} {end:?}");
        }
        // Without an end, the line is too long before the stream ends.
        assert_eq!(read(&[&vec![b'x'; MAX_LINE]], None), format!("end {TOO_LONG}"));
    }
}
