//! A JSON document that does not copy its body: a shape needs the keys, the strings and the types, so a string
//! points into the body when it has no escape, and a number is not kept at all.

use std::borrow::Cow;

use intact_core::util;

#[derive(Debug)]
pub enum Json<'a> {
    Null,
    Bool,
    Number,
    Text(Cow<'a, str>),
    Array(Vec<Json<'a>>),
    /// In the order of the keys. A repeated key has its last value.
    Object(Vec<(Cow<'a, str>, Json<'a>)>),
}

pub struct Doc<'a> {
    pub value: Json<'a>,
    /// Only white space follows the value.
    pub whole: bool,
    /// A number is out of the range of a float64.
    pub huge: bool,
    /// The text of the field "type" of the document.
    pub kind: Option<String>,
}

impl Doc<'_> {
    /// `json.Unmarshal` into an `any` takes the text too. `json.Decoder` is content with less.
    pub fn strict(&self) -> bool {
        self.whole && !self.huge
    }
}

/// The limit of serde_json. It protects the stack.
const MAX_NESTING: usize = 127;

/// The first value of the text, as a `json.Decoder` with `UseNumber()` reads it: what follows is not looked at, and
/// a broken byte or half of a surrogate pair is U+FFFD.
pub fn first(data: &[u8]) -> Option<Doc<'_>> {
    let mut parser = Parser { data, at: 0, huge: false, kind: None };
    let value = parser.value(0)?;
    Some(Doc { value, whole: parser.token().is_none(), huge: parser.huge, kind: parser.kind })
}

struct Parser<'a> {
    data: &'a [u8],
    at: usize,
    huge: bool,
    kind: Option<String>,
}

/// `json.Unmarshal` of a struct takes the key in any case and the last of them, and fails on one with a value of
/// another type.
fn kind(fields: &[(Cow<'_, str>, Json<'_>)]) -> Option<String> {
    let mut kind = "";
    for (_, value) in fields.iter().filter(|(key, _)| key.eq_ignore_ascii_case("type")) {
        match value {
            Json::Text(text) => kind = text,
            Json::Null => {}
            _ => return None,
        }
    }
    Some(kind.to_owned()).filter(|kind| !kind.is_empty())
}

impl<'a> Parser<'a> {
    fn peek(&self) -> Option<u8> {
        self.data.get(self.at).copied()
    }

    /// The first byte after the white space.
    fn token(&mut self) -> Option<u8> {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.at += 1;
        }
        self.peek()
    }

    fn eat(&mut self, c: u8) -> bool {
        let found = self.peek() == Some(c);
        self.at += usize::from(found);
        found
    }

    fn value(&mut self, depth: usize) -> Option<Json<'a>> {
        match self.token()? {
            b'{' | b'[' if depth == MAX_NESTING => None,
            b'{' => self.object(depth + 1),
            b'[' => self.array(depth + 1),
            b'"' => self.text().map(Json::Text),
            b't' => self.word(b"true", Json::Bool),
            b'f' => self.word(b"false", Json::Bool),
            b'n' => self.word(b"null", Json::Null),
            _ => self.number(),
        }
    }

    fn word(&mut self, word: &[u8], value: Json<'a>) -> Option<Json<'a>> {
        self.data[self.at..].starts_with(word).then(|| {
            self.at += word.len();
            value
        })
    }

    fn digits(&mut self) -> Option<()> {
        let from = self.at;
        while matches!(self.peek(), Some(b'0'..=b'9')) {
            self.at += 1;
        }
        (self.at > from).then_some(())
    }

    fn number(&mut self) -> Option<Json<'a>> {
        let from = self.at;
        self.eat(b'-');
        if !self.eat(b'0') {
            self.digits()?;
        }
        if self.eat(b'.') {
            self.digits()?;
        }
        if self.eat(b'e') || self.eat(b'E') {
            let _ = self.eat(b'+') || self.eat(b'-');
            self.digits()?;
        }
        let text = std::str::from_utf8(&self.data[from..self.at]).ok()?;
        self.huge |= text.parse::<f64>().is_ok_and(f64::is_infinite);
        Some(Json::Number)
    }

    fn array(&mut self, depth: usize) -> Option<Json<'a>> {
        self.at += 1;
        let mut all = Vec::new();
        if self.token()? == b']' {
            self.at += 1;
            return Some(Json::Array(all));
        }
        loop {
            all.push(self.value(depth)?);
            match self.token()? {
                b',' => self.at += 1,
                b']' => break,
                _ => return None,
            }
        }
        self.at += 1;
        all.shrink_to_fit();
        Some(Json::Array(all))
    }

    fn object(&mut self, depth: usize) -> Option<Json<'a>> {
        self.at += 1;
        let mut all = Vec::new();
        if self.token()? == b'}' {
            self.at += 1;
            return Some(Json::Object(all));
        }
        loop {
            if self.token()? != b'"' {
                return None;
            }
            let key = self.text()?;
            self.token()?;
            if !self.eat(b':') {
                return None;
            }
            all.push((key, self.value(depth)?));
            match self.token()? {
                b',' => self.at += 1,
                b'}' => break,
                _ => return None,
            }
        }
        self.at += 1;
        if depth == 1 {
            self.kind = kind(&all);
        }
        all.sort_by(|a, b| a.0.cmp(&b.0));
        all.dedup_by(|later, kept| {
            let repeated = later.0 == kept.0;
            if repeated {
                std::mem::swap(later, kept);
            }
            repeated
        });
        all.shrink_to_fit();
        Some(Json::Object(all))
    }

    fn text(&mut self) -> Option<Cow<'a, str>> {
        self.at += 1;
        let mut out = String::new();
        loop {
            let from = self.at;
            let end = from + self.data[from..].iter().position(|c| matches!(c, b'"' | b'\\' | 0..0x20))?;
            let piece = &self.data[from..end];
            self.at = end + 1;
            match self.data[end] {
                b'"' => {
                    let piece = util::utf8(piece);
                    return Some(if out.is_empty() { piece } else { Cow::Owned(out + &piece) });
                }
                b'\\' => {
                    out.push_str(&util::utf8(piece));
                    out.push(self.escape()?);
                }
                _ => return None,
            }
        }
    }

    fn escape(&mut self) -> Option<char> {
        let c = self.peek()?;
        self.at += 1;
        Some(match c {
            b'"' | b'\\' | b'/' => char::from(c),
            b'b' => '\u{8}',
            b'f' => '\u{c}',
            b'n' => '\n',
            b'r' => '\r',
            b't' => '\t',
            b'u' => {
                let high = self.unit()?;
                let after = self.at;
                if (0xd800..0xdc00).contains(&high) && self.eat(b'\\') && self.eat(b'u') {
                    let low = self.unit()?;
                    if (0xdc00..0xe000).contains(&low) {
                        return char::from_u32(0x10000 + ((high - 0xd800) << 10) + (low - 0xdc00));
                    }
                }
                self.at = after;
                char::from_u32(high).unwrap_or(char::REPLACEMENT_CHARACTER)
            }
            _ => return None,
        })
    }

    fn unit(&mut self) -> Option<u32> {
        let digits = self.data.get(self.at..self.at + 4)?;
        self.at += 4;
        digits.iter().try_fold(0, |n, c| Some(n << 4 | char::from(*c).to_digit(16)?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn show(v: &Json<'_>) -> String {
        match v {
            Json::Null => "null".into(),
            Json::Bool => "bool".into(),
            Json::Number => "num".into(),
            Json::Text(t) => format!("{t:?}"),
            Json::Array(all) => format!("[{}]", all.iter().map(show).collect::<Vec<_>>().join(",")),
            Json::Object(all) => format!("{{{}}}", all.iter().map(|(k, v)| format!("{k}:{}", show(v))).collect::<Vec<_>>().join(",")),
        }
    }

    #[test]
    fn a_document_is_read_as_go_reads_it() {
        for (text, want) in [
            (&br#" {"b":[1,-0.5e+3,true],"a":null,"b":[ ] , "" : {} } "#[..], "{:{},a:null,b:[]} whole"),
            (br#""\"\\\/\b\f\n\r\t\u00e9\ud83d\ude00""#, r#""\"\\/\u{8}\u{c}\n\r\té😀" whole"#),
            (br#"["\ud83dx","\ud83d\u0041","\ude00"]"#, r#"["�x","�A","�"] whole"#),
            (b"\"a\xe4\xb8z\xff\"", r#""a��z�" whole"#),
            (br#"{"a":1}{"b":2}"#, "{a:num}"),
            (b"502<html>", "num"),
            (b"012", "num"),
            (b"nullable", "null"),
            (b"[1e999]", "[num] whole huge"),
        ] {
            let doc = first(text).unwrap();
            let flags = format!("{}{}", if doc.whole { " whole" } else { "" }, if doc.huge { " huge" } else { "" });
            assert_eq!(show(&doc.value) + &flags, want);
        }
    }

    #[test]
    fn a_broken_document_is_refused() {
        for text in [
            "",
            "  ",
            "{",
            "{\"a\"}",
            "{\"a\":1,}",
            "[1,]",
            "[1 2]",
            "{a:1}",
            "\"\n\"",
            "\"\\x\"",
            "\"\\u12\"",
            "\"\\ud83d\\u12\"",
            "-",
            "1.",
            "1e",
            "[01]",
            "tru",
            "<html>",
            "\"abc",
        ] {
            assert!(first(text.as_bytes()).is_none(), "{text}");
        }
        let nested = |n| "[".repeat(n) + &"]".repeat(n);
        assert!(first(nested(MAX_NESTING).as_bytes()).is_some() && first(nested(MAX_NESTING + 1).as_bytes()).is_none());
    }
}
