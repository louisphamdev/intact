//! Go's `html.UnescapeString`.

use super::entities::ENTITIES;

/// The characters that Windows-1252 has for 0x80 to 0x9F.
const WINDOWS_1252: [char; 32] = [
    '\u{20ac}', '\u{81}', '\u{201a}', '\u{192}', '\u{201e}', '\u{2026}', '\u{2020}', '\u{2021}', '\u{2c6}', '\u{2030}', '\u{160}',
    '\u{2039}', '\u{152}', '\u{8d}', '\u{17d}', '\u{8f}', '\u{90}', '\u{2018}', '\u{2019}', '\u{201c}', '\u{201d}', '\u{2022}', '\u{2013}',
    '\u{2014}', '\u{2dc}', '\u{2122}', '\u{161}', '\u{203a}', '\u{153}', '\u{9d}', '\u{17e}', '\u{178}',
];

/// The longest name that HTML reads without its ";".
const LONGEST_BARE: usize = 6;

fn named(name: &[u8]) -> Option<&'static str> {
    ENTITIES.binary_search_by_key(&name, |&(n, _)| n).ok().map(|i| ENTITIES[i].1)
}

/// Writes what the reference at the start of `text` stands for, and returns how many bytes of it are used.
fn reference(text: &str, out: &mut String) -> usize {
    let s = text.as_bytes();
    if s.len() <= 1 {
        out.push('&');
        return 1;
    }
    if s[1] == b'#' {
        if s.len() <= 3 {
            out.push('&');
            return 1;
        }
        let mut i = 2;
        let radix = if matches!(s[2], b'x' | b'X') { 16 } else { 10 };
        if radix == 16 {
            i += 1;
        }
        // Go adds the digits in 32 bits, which wrap.
        let mut value: i32 = 0;
        while i < s.len() {
            let c = s[i];
            i += 1;
            if let Some(digit) = char::from(c).to_digit(radix) {
                value = value.wrapping_mul(radix as i32).wrapping_add(digit as i32);
                continue;
            }
            if c != b';' {
                i -= 1;
            }
            break;
        }
        if i <= 3 {
            out.push('&');
            return 1;
        }
        out.push(match value {
            0x80..=0x9f => WINDOWS_1252[(value - 0x80) as usize],
            0 => '\u{fffd}',
            v => u32::try_from(v).ok().and_then(char::from_u32).unwrap_or('\u{fffd}'),
        });
        return i;
    }
    let mut i = 1;
    while i < s.len() {
        let c = s[i];
        i += 1;
        if c.is_ascii_alphanumeric() {
            continue;
        }
        if c != b';' {
            i -= 1;
        }
        break;
    }
    let name = &s[1..i];
    if !name.is_empty() {
        if let Some(value) = named(name) {
            out.push_str(value);
            return i;
        }
        for j in (2..=(name.len() - 1).min(LONGEST_BARE)).rev() {
            if let Some(value) = named(&name[..j]) {
                out.push_str(value);
                return j + 1;
            }
        }
    }
    out.push_str(&text[..i]);
    i
}

pub(super) fn unescape(mut text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    while let Some(at) = text.find('&') {
        out.push_str(&text[..at]);
        text = &text[at..];
        let used = reference(text, &mut out);
        text = &text[used..];
    }
    out.push_str(text);
    out
}
