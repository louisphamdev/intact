//! The packages of the Go build that depend on no other one: accounts, filters, search and server tools.

pub mod agsecret;
pub mod auth;
pub mod filter;
pub mod oauth;
pub mod provider;
pub mod servertools;
pub mod usage;
pub mod websearch;

#[cfg(test)]
mod test_server;

/// Runs a future to its end, for the parity check, which has no runtime of its own.
#[doc(hidden)]
pub fn block_on<F: std::future::Future>(future: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread().enable_all().build().expect("a runtime").block_on(future)
}

/// `strconv.Quote`, for the messages that write `%q`. The set of printable characters is close to Go's.
pub(crate) fn go_quote(text: &str) -> String {
    let mut out = String::from("\"");
    for c in text.chars() {
        match c {
            '"' | '\\' => out.extend(['\\', c]),
            '\x07' => out.push_str("\\a"),
            '\x08' => out.push_str("\\b"),
            '\x0c' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\x0b' => out.push_str("\\v"),
            ' ' => out.push(c),
            c if c < ' ' || c == '\x7f' => out.push_str(&format!("\\x{:02x}", c as u32)),
            c if c.is_control()
                || c.is_whitespace()
                || matches!(c, '\u{ad}' | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{feff}')
                || matches!(c, '\u{2060}'..='\u{206f}' | '\u{e000}'..='\u{f8ff}') =>
            {
                let n = c as u32;
                out.push_str(&if n < 0x10000 { format!("\\u{n:04x}") } else { format!("\\U{n:08x}") });
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// The object that a Go decoder with `UseNumber()` reads: the first value of the body, and nothing of what
/// follows it.
pub(crate) fn first_object(body: &[u8]) -> Result<serde_json::Map<String, serde_json::Value>, String> {
    match intact_core::gojson::parse_first(body) {
        Ok(serde_json::Value::Object(object)) => Ok(object),
        Ok(_) => Err("not a JSON object".to_owned()),
        Err(_) if body.trim_ascii().is_empty() => Err("EOF".to_owned()),
        Err(err) => Err(err),
    }
}

/// `url.QueryEscape`.
pub(crate) fn query_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for b in text.bytes() {
        match b {
            b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            b' ' => out.push('+'),
            b if b.is_ascii_alphanumeric() => out.push(b as char),
            b => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// The error of a failed call as `http.Client` words it.
pub(crate) fn call_error(method: &str, url: &str, err: &str) -> String {
    format!("{method} {}: {err}", go_quote(url))
}
