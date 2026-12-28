//! Small things that several modules need.

use std::borrow::Cow;
use std::sync::{MutexGuard, PoisonError};

use aws_lc_rs::{digest, rand};

/// A mutex that stays usable after a panic of its holder, as in Go. Never hold the guard over an `await`.
#[derive(Default)]
pub struct Mutex<T>(std::sync::Mutex<T>);

impl<T> Mutex<T> {
    pub const fn new(value: T) -> Self {
        Self(std::sync::Mutex::new(value))
    }

    pub fn lock(&self) -> MutexGuard<'_, T> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

pub fn random_bytes<const N: usize>() -> [u8; N] {
    let mut bytes = [0; N];
    rand::fill(&mut bytes).expect("the system random source works");
    bytes
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn random_hex<const N: usize>() -> String {
    hex(&random_bytes::<N>())
}

pub fn sha256(data: &[u8]) -> [u8; 32] {
    digest::digest(&digest::SHA256, data).as_ref().try_into().expect("SHA-256 has 32 bytes")
}

pub fn sha256_hex(data: &[u8]) -> String {
    hex(&sha256(data))
}

/// The 16 bytes as a version 4 UUID.
pub fn uuid_of(mut b: [u8; 16]) -> String {
    b[6] = b[6] & 0x0f | 0x40;
    b[8] = b[8] & 0x3f | 0x80;
    [&b[0..4], &b[4..6], &b[6..8], &b[8..10], &b[10..]].map(hex).join("-")
}

pub fn uuid() -> String {
    uuid_of(random_bytes())
}

/// The bytes as Go prints a text: one U+FFFD for each broken byte. `from_utf8_lossy` writes one for a whole broken
/// character.
pub fn utf8(bytes: &[u8]) -> Cow<'_, str> {
    if let Ok(text) = std::str::from_utf8(bytes) {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(bytes.len() + 8);
    for chunk in bytes.utf8_chunks() {
        out.push_str(chunk.valid());
        out.extend(chunk.invalid().iter().map(|_| char::REPLACEMENT_CHARACTER));
    }
    Cow::Owned(out)
}

/// The start of the text, at most `max` bytes and never half a character.
pub fn head(text: &str, max: usize) -> &str {
    &text[..text.floor_char_boundary(max)]
}

pub fn first_non_empty<'a>(all: &[&'a str]) -> &'a str {
    all.iter().find(|s| !s.is_empty()).copied().unwrap_or("")
}

/// `strconv.Quote`, the `%q` of a format.
pub fn quote(text: &str) -> String {
    let mut out = String::from("\"");
    for c in text.chars() {
        match c {
            '"' | '\\' => out.extend(['\\', c]),
            ' '..='~' => out.push(c),
            '\x07' => out.push_str("\\a"),
            '\x08' => out.push_str("\\b"),
            '\x0b' => out.push_str("\\v"),
            '\x0c' => out.push_str("\\f"),
            '\t' | '\n' | '\r' => out.extend(c.escape_default()),
            '\0'..='\x1f' | '\x7f' => out.push_str(&format!("\\x{:02x}", u32::from(c))),
            // This knows which characters print, except that it takes a combining mark for one that does not.
            _ if c.escape_debug().len() == 1 => out.push(c),
            '\u{80}'..='\u{ffff}' => out.push_str(&format!("\\u{:04x}", u32::from(c))),
            _ => out.push_str(&format!("\\U{:08x}", u32::from(c))),
        }
    }
    out.push('"');
    out
}

/// `t.UTC().Format(time.RFC3339)`.
pub fn rfc3339(t: jiff::Timestamp) -> String {
    t.strftime("%Y-%m-%dT%H:%M:%SZ").to_string()
}

/// `t.UTC().Format(time.RFC3339Nano)`: the fraction without its last zeros.
pub fn rfc3339_nano(t: jiff::Timestamp) -> String {
    let text = t.strftime("%Y-%m-%dT%H:%M:%S.%9f").to_string();
    format!("{}Z", text.trim_end_matches('0').trim_end_matches('.'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_print_as_go_prints_them() {
        let t = |s: &str| s.parse::<jiff::Timestamp>().unwrap();
        assert_eq!(rfc3339(t("2026-12-28T01:02:03.4Z")), "2026-12-28T01:02:03Z");
        assert_eq!(rfc3339_nano(t("2026-12-28T01:02:03.4Z")), "2026-12-28T01:02:03.4Z");
        assert_eq!(rfc3339_nano(t("2026-12-28T01:02:30Z")), "2026-12-28T01:02:30Z");
        assert_eq!(uuid().len(), 36);
        assert_eq!(head("aé", 2), "a");
        assert_eq!((utf8("é".as_bytes()), utf8(b"a\xe2\x82b")), ("é".into(), "a\u{fffd}\u{fffd}b".into()));
    }

    #[test]
    fn a_quoted_text_is_the_one_of_go() {
        assert_eq!(quote("a\"\\'\t\u{1}\u{7f}é😀\u{200b}\u{e0001}\u{a0}"), "\"a\\\"\\\\'\\t\\x01\\x7fé😀\\u200b\\U000e0001\\u00a0\"");
    }
}
