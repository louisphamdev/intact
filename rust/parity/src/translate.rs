//! The functions of the crate `translate` that cmd/parity/translate_*.go call too, and what both halves of them use.

use intact_translate::Stream;
use serde_json::{Value, json};

pub mod request;
pub mod response;

/// Replaces what differs between two runs, the random ids and the times, as `trFixed` of cmd/parity does.
pub fn fixed(text: &[u8]) -> String {
    let text = String::from_utf8_lossy(text);
    let mut out = String::with_capacity(text.len());
    let mut rest = text.as_ref();
    while !rest.is_empty() {
        let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
        let hex = rest.bytes().take(24).take_while(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')).count();
        let (put, len) = if hex == 24 {
            ("ID", 24)
        } else if digits > 0 && (out.ends_with("\"created\":") || out.ends_with("\"created_at\":")) {
            ("0", digits)
        } else {
            let len = rest.chars().next().map_or(0, char::len_utf8);
            (&rest[..len], len)
        };
        out.push_str(put);
        rest = &rest[len..];
    }
    out
}

/// The body or the error of a translator, as `trResult` of cmd/parity prints it. The two JSON readers word a broken
/// text differently.
pub fn result(result: Result<Vec<u8>, String>) -> Value {
    match result {
        Ok(body) => json!({"ok": fixed(&body)}),
        Err(err) if err.contains(" at line ") => json!({"error": "syntax error"}),
        Err(err) => json!({"error": err}),
    }
}

/// The text in the pieces that `cuts` gives.
pub fn pieces<'a>(text: &'a str, cuts: &'a Value) -> impl Iterator<Item = &'a [u8]> {
    let ends = cuts.as_array().into_iter().flatten().filter_map(Value::as_u64).map(|n| n as usize);
    let mut from = 0;
    ends.chain([text.len()]).map(move |end| &text.as_bytes()[std::mem::replace(&mut from, end)..end])
}

/// What a converter writes for a text that comes in pieces. An empty `error` is a clean end.
pub fn run(stream: &mut dyn Stream, text: &str, cuts: &Value, error: &str) -> String {
    let mut out = Vec::new();
    pieces(text, cuts).for_each(|piece| stream.push(piece, &mut out));
    stream.finish((!error.is_empty()).then_some(error), &mut out);
    fixed(&out)
}
