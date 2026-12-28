//! JSON with the rules of Go's encoding/json, which the wire formats and the stored rows depend on.

use std::io;

use serde::Serialize;
use serde::de::{DeserializeSeed, IgnoredAny, MapAccess, Visitor};
use serde_json::ser::Formatter;
use serde_json::{Serializer, Value};

/// The string, or "" for any other value, as `s, _ := v.(string)`.
pub fn text(v: &Value) -> &str {
    v.as_str().unwrap_or("")
}

/// The number, or 0 for any other value, as `f, _ := v.(float64)`.
pub fn num(v: &Value) -> f64 {
    v.as_f64().unwrap_or(0.0)
}

/// With `html` it escapes `<`, `>` and `&` too. The two line separators are escaped always.
struct GoFormat {
    html: bool,
}

impl GoFormat {
    fn escaped<W: ?Sized + io::Write>(&self, w: &mut W, text: &str) -> io::Result<()> {
        let mut from = 0;
        for (i, c) in text.char_indices() {
            let escape: &[u8] = match c {
                '<' if self.html => b"\\u003c",
                '>' if self.html => b"\\u003e",
                '&' if self.html => b"\\u0026",
                '\u{2028}' => b"\\u2028",
                '\u{2029}' => b"\\u2029",
                _ => continue,
            };
            w.write_all(&text.as_bytes()[from..i])?;
            w.write_all(escape)?;
            from = i + c.len_utf8();
        }
        w.write_all(&text.as_bytes()[from..])
    }
}

impl Formatter for GoFormat {
    fn write_string_fragment<W: ?Sized + io::Write>(&mut self, w: &mut W, fragment: &str) -> io::Result<()> {
        self.escaped(w, fragment)
    }

    fn write_f64<W: ?Sized + io::Write>(&mut self, w: &mut W, n: f64) -> io::Result<()> {
        let size = n.abs();
        if n == 0.0 {
            w.write_all(if n.is_sign_negative() { b"-0" } else { b"0" })
        } else if (1e-6..1e21).contains(&size) {
            write!(w, "{n}")
        } else {
            let text = format!("{n:e}");
            w.write_all(if size >= 1.0 { text.replace('e', "e+") } else { text }.as_bytes())
        }
    }

    /// `json.Marshal` compacts a RawMessage and escapes the HTML characters in it.
    fn write_raw_fragment<W: ?Sized + io::Write>(&mut self, w: &mut W, fragment: &str) -> io::Result<()> {
        self.escaped(w, &compact(fragment))
    }
}

/// The JSON text without the white space between its tokens.
pub fn compact(json: &str) -> String {
    let mut out = String::with_capacity(json.len());
    let (mut quoted, mut escape) = (false, false);
    for c in json.chars() {
        if quoted {
            quoted = escape || c != '"';
            escape = !escape && c == '\\';
        } else if c.is_ascii_whitespace() {
            continue;
        } else {
            quoted = c == '"';
        }
        out.push(c);
    }
    out
}

/// `json.Marshal(v)`. The keys of a `Value` object are in byte order, as Go writes a map.
pub fn marshal<T: Serialize + ?Sized>(v: &T) -> Vec<u8> {
    let mut out = Vec::with_capacity(128);
    marshal_to(&mut out, v);
    out
}

/// The same at the end of `out`, for a stream that writes many small values.
pub fn marshal_to<T: Serialize + ?Sized>(out: &mut Vec<u8>, v: &T) {
    write(out, v, true);
}

/// An encoder with `SetEscapeHTML(false)`, without the line break that it adds.
pub fn marshal_plain<T: Serialize + ?Sized>(v: &T) -> Vec<u8> {
    let mut out = Vec::with_capacity(128);
    write(&mut out, v, false);
    out
}

fn write<T: Serialize + ?Sized>(out: &mut Vec<u8>, v: &T, html: bool) {
    v.serialize(&mut Serializer::with_formatter(out, GoFormat { html })).expect("a JSON value always serializes");
}

pub fn marshal_string<T: Serialize + ?Sized>(v: &T) -> String {
    String::from_utf8(marshal(v)).expect("serde_json writes UTF-8")
}

/// `json.Unmarshal(data, &v)` with `var v any`: each number is a float64, so `1.0` prints as `1` after it.
/// Go reads a broken byte and half of a surrogate pair as U+FFFD.
pub fn parse(data: &[u8]) -> Result<Value, String> {
    let mut value = parse_exact(data)?;
    floats(&mut value)?;
    Ok(value)
}

/// The same with `UseNumber()`: a number keeps its text, so a body that is read and written again has the
/// same numbers. `as_i64` is `Number.Int64()` and `as_f64` is `Number.Float64()`.
pub fn parse_exact(data: &[u8]) -> Result<Value, String> {
    parse_as(data)
}

/// A float64 as a value. `json!(1.0)` prints `1.0`, and Go prints `1`.
pub fn float(n: f64) -> Value {
    let mut text = Vec::new();
    let _ = GoFormat { html: true }.write_f64(&mut text, n);
    serde_json::from_slice(&text).unwrap_or(Value::Null)
}

fn floats(value: &mut Value) -> Result<(), String> {
    match value {
        Value::Number(n) => {
            // The text of a short integer is already the one that a float64 has.
            let text = n.as_str();
            if text.len() > 15 || text.contains(['.', 'e', 'E']) || text == "-0" {
                let number = n.as_f64().filter(|f| f.is_finite());
                *value = float(number.ok_or_else(|| format!("json: cannot unmarshal number {text} into Go value of type float64"))?);
            }
            Ok(())
        }
        Value::Array(all) => all.iter_mut().try_for_each(floats),
        Value::Object(all) => all.values_mut().try_for_each(floats),
        _ => Ok(()),
    }
}

/// The same for a typed value. A field of another type is an error, and so is a null for a plain string:
/// Go keeps the zero value for a null, so give such a field `#[serde(default, deserialize_with = "null_is_zero")]`.
pub fn parse_as<T: serde::de::DeserializeOwned>(data: &[u8]) -> Result<T, String> {
    lenient::<T>(data, |data| serde_json::from_slice(data))
}

/// `json.NewDecoder(r).Decode(&v)` with `UseNumber()`: it reads the first value and ignores what comes after it.
pub fn parse_first<T: serde::de::DeserializeOwned>(data: &[u8]) -> Result<T, String> {
    lenient::<T>(data, |data| T::deserialize(&mut serde_json::Deserializer::from_slice(data)))
}

/// These top-level fields of a JSON object, and nothing of the rest: a body of megabytes is checked but not stored.
/// Any other value and any error is what `parse_exact` gives.
pub fn pick(data: &[u8], keys: &[&str]) -> Result<Value, String> {
    let mut from = serde_json::Deserializer::from_slice(data);
    match Picked(keys).deserialize(&mut from).and_then(|picked| from.end().map(|()| picked)) {
        Ok(picked) => Ok(picked),
        Err(_) => parse_exact(data),
    }
}

/// The same for the first value, as `parse_first`.
pub fn pick_first(data: &[u8], keys: &[&str]) -> Result<Value, String> {
    Picked(keys).deserialize(&mut serde_json::Deserializer::from_slice(data)).or_else(|_| parse_first(data))
}

struct Picked<'k>(&'k [&'k str]);

impl<'de> DeserializeSeed<'de> for Picked<'_> {
    type Value = Value;

    fn deserialize<D: serde::Deserializer<'de>>(self, from: D) -> Result<Value, D::Error> {
        from.deserialize_map(self)
    }
}

impl<'de> Visitor<'de> for Picked<'_> {
    type Value = Value;

    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("an object")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut fields: A) -> Result<Value, A::Error> {
        let mut picked = serde_json::Map::new();
        while let Some(key) = fields.next_key::<String>()? {
            if self.0.contains(&key.as_str()) {
                picked.insert(key, fields.next_value()?);
            } else {
                fields.next_value::<IgnoredAny>()?;
            }
        }
        Ok(Value::Object(picked))
    }
}

/// A deserializer that tells whether a type is a struct: only then its error is `true`.
struct IsStruct;

impl<'de> serde::Deserializer<'de> for IsStruct {
    type Error = serde::de::value::Error;

    fn deserialize_any<V: serde::de::Visitor<'de>>(self, _: V) -> Result<V::Value, Self::Error> {
        Err(serde::de::Error::custom(false))
    }

    fn deserialize_struct<V: serde::de::Visitor<'de>>(
        self,
        _: &'static str,
        _: &'static [&'static str],
        _: V,
    ) -> Result<V::Value, Self::Error> {
        Err(serde::de::Error::custom(true))
    }

    fn deserialize_option<V: serde::de::Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        visitor.visit_some(self)
    }

    fn deserialize_newtype_struct<V: serde::de::Visitor<'de>>(self, _: &'static str, visitor: V) -> Result<V::Value, Self::Error> {
        visitor.visit_newtype_struct(self)
    }

    serde::forward_to_deserialize_any! {
        bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string bytes byte_buf unit unit_struct
        seq tuple tuple_struct map enum identifier ignored_any
    }
}

fn lenient<T: serde::de::DeserializeOwned>(data: &[u8], read: impl Fn(&[u8]) -> serde_json::Result<T>) -> Result<T, String> {
    // serde reads the fields of a struct from an array too. Go does not.
    if data.trim_ascii_start().starts_with(b"[") && T::deserialize(IsStruct).is_err_and(|e| e.to_string() == "true") {
        return Err("cannot unmarshal array into a struct".into());
    }
    read(data).or_else(|err| {
        let text = crate::util::utf8(data);
        let patched = replace_lone_surrogates(text.as_bytes());
        if patched.is_none() && matches!(text, std::borrow::Cow::Borrowed(_)) {
            return Err(err.to_string());
        }
        read(patched.as_deref().unwrap_or(text.as_bytes())).map_err(|e| e.to_string())
    })
}

pub fn null_is_zero<'de, D: serde::Deserializer<'de>, T: Default + serde::Deserialize<'de>>(d: D) -> Result<T, D::Error> {
    Ok(<Option<T> as serde::Deserialize>::deserialize(d)?.unwrap_or_default())
}

/// A `json.RawMessage`: the text of a value as it came.
pub type Raw = Box<serde_json::value::RawValue>;

fn replace_lone_surrogates(data: &[u8]) -> Option<Vec<u8>> {
    let unit = |i: usize| -> Option<u16> {
        let hex = data.get(i..i + 6)?.strip_prefix(b"\\u")?;
        u16::from_str_radix(std::str::from_utf8(hex).ok()?, 16).ok()
    };
    let mut out = Vec::with_capacity(data.len());
    let (mut i, mut changed) = (0, false);
    while i < data.len() {
        if data[i] != b'\\' {
            out.push(data[i]);
            i += 1;
            continue;
        }
        let len = match unit(i) {
            Some(0xd800..=0xdbff) if matches!(unit(i + 6), Some(0xdc00..=0xdfff)) => 12,
            Some(0xd800..=0xdfff) => {
                out.extend_from_slice(b"\\ufffd");
                changed = true;
                i += 6;
                continue;
            }
            Some(_) => 6,
            None => 2,
        };
        let end = (i + len).min(data.len());
        out.extend_from_slice(&data[i..end]);
        i = end;
    }
    changed.then_some(out)
}

// ---------- the bytes of a top-level value ----------

fn space(c: u8) -> bool {
    matches!(c, b' ' | b'\t' | b'\n' | b'\r')
}

fn skip_space(data: &[u8], mut i: usize) -> usize {
    while data.get(i).copied().is_some_and(space) {
        i += 1;
    }
    i
}

/// The end of the JSON value that starts at `i`.
fn value_end(data: &[u8], i: usize) -> Option<usize> {
    let mut values = serde_json::Deserializer::from_slice(&data[i..]).into_iter::<serde::de::IgnoredAny>();
    match values.next() {
        Some(Ok(_)) => Some(i + values.byte_offset()),
        _ => None,
    }
}

/// The key and the byte range of each value at the top level of a JSON object, up to the first broken one.
pub struct TopLevel<'a> {
    data: &'a [u8],
    at: usize,
    broken: bool,
}

/// `None` when the data does not start an object.
pub fn top_level(data: &[u8]) -> Option<TopLevel<'_>> {
    let at = skip_space(data, 0);
    (data.get(at) == Some(&b'{')).then_some(TopLevel { data, at: at + 1, broken: false })
}

impl Iterator for TopLevel<'_> {
    type Item = (String, std::ops::Range<usize>);

    fn next(&mut self) -> Option<Self::Item> {
        if self.broken {
            return None;
        }
        self.broken = true;
        let key_at = skip_space(self.data, self.at);
        if self.data.get(key_at) != Some(&b'"') {
            return None;
        }
        let key_end = value_end(self.data, key_at)?;
        let key = parse(&self.data[key_at..key_end]).ok()?.as_str()?.to_owned();
        let colon = skip_space(self.data, key_end);
        if self.data.get(colon) != Some(&b':') {
            return None;
        }
        let start = skip_space(self.data, colon + 1);
        let end = value_end(self.data, start)?;
        let next = skip_space(self.data, end);
        if self.data.get(next) == Some(&b',') {
            self.at = next + 1;
            self.broken = false;
        }
        Some((key, start..end))
    }
}

/// The byte range of the first top-level value of `key`. A key nested in a message is not it.
pub fn top_level_value(data: &[u8], key: &str) -> Option<std::ops::Range<usize>> {
    top_level(data)?.find(|(k, _)| k == key).map(|(_, range)| range)
}

/// How often `key` is at the top level. JSON allows a repeated key, and readers disagree on which one wins.
pub fn top_level_count(data: &[u8], key: &str) -> usize {
    top_level(data).map_or(0, |all| all.filter(|(k, _)| k == key).count())
}

/// Replaces one top-level value and keeps every other byte: key order, number format and white space.
pub fn splice(data: &[u8], range: std::ops::Range<usize>, value: &[u8]) -> Vec<u8> {
    [&data[..range.start], value, &data[range.end..]].concat()
}

/// `None` when the data is no object or has no such key.
pub fn set_top_level_string(data: &[u8], key: &str, value: &str) -> Option<Vec<u8>> {
    Some(splice(data, top_level_value(data, key)?, &marshal(value)))
}

/// A JSON object as Go writes a map: sorted keys, and each value with the fields in their own order. `json!` sorts the
/// fields of a struct inside it too.
#[macro_export]
macro_rules! object {
    ($($key:literal: $value:expr),+ $(,)?) => { $crate::gojson::object_of(vec![$(($key, $crate::gojson::marshal(&$value))),+]) };
}

pub fn object_of(mut fields: Vec<(&str, Vec<u8>)>) -> Raw {
    fields.sort_unstable_by_key(|(key, _)| *key);
    let mut out = Vec::new();
    for (key, value) in fields {
        out.push(if out.is_empty() { b'{' } else { b',' });
        out.extend(marshal(key));
        out.push(b':');
        out.extend(value);
    }
    out.push(b'}');
    serde_json::from_slice(&out).expect("the parts are JSON")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_few_fields_are_picked_out_of_a_body() {
        let body = r#"{"a":{"b":[1.0,"x"]},"messages":[{"content":"\ud800 \u00e0"},1e999],"stream":true,"a":2}"#.as_bytes();
        assert_eq!(pick(body, &["a", "stream", "none"]).unwrap().to_string(), r#"{"a":2,"stream":true}"#);
        for other in ["null", "[1]", "5", "", "{", r#"{"a":1,"b":}"#, r#"{"a":1} x"#, "{\"b\":\"\u{1}\"}"] {
            assert_eq!(
                pick(other.as_bytes(), &["c"]).map_err(drop),
                parse_exact(other.as_bytes()).map(|v| if v.is_object() { serde_json::json!({}) } else { v }).map_err(drop),
                "{other}"
            );
        }
        assert_eq!(pick_first(br#"{"a":1} x"#, &["a"]).unwrap().to_string(), r#"{"a":1}"#);
    }

    #[test]
    fn an_array_is_no_struct() {
        #[derive(serde::Deserialize, Default)]
        #[serde(default)]
        struct Body {
            n: i64,
        }
        assert_eq!(parse_as::<Body>(b"{\"n\":3}").unwrap().n, 3);
        assert!(parse_as::<Body>(b" []").is_err() && parse_first::<Option<Body>>(b"[3] x").is_err());
        assert_eq!(parse_as::<Vec<i64>>(b"[3]").unwrap(), [3]);
        assert_eq!(parse_as::<(i64, i64)>(b"[3,4]").unwrap(), (3, 4));
    }

    #[test]
    fn values_print_as_json_marshal_prints_them() {
        for (text, want) in [
            ("1.0", "1"),
            ("-0.0", "-0"),
            ("0.1", "0.1"),
            ("1e21", "1e+21"),
            ("1.5e-7", "1.5e-7"),
            ("120000.0", "120000"),
            (r#"{"b":1,"a":"<a&b>\u2028"}"#, r#"{"a":"\u003ca\u0026b\u003e\u2028","b":1}"#),
            (r#""\b\f\n\u0001\u007f/""#, "\"\\b\\f\\n\\u0001\u{7f}/\""),
        ] {
            assert_eq!(marshal_string(&parse(text.as_bytes()).unwrap()), want, "{text}");
        }
    }

    #[test]
    fn a_number_keeps_its_text_when_the_reader_asks_for_it() {
        let text = r#"[1.0,1e+5,1e+2,2.50e-3,12345678901234567890123,-0,-0.0,0.10,7]"#;
        assert_eq!(marshal_string(&parse_exact(text.as_bytes()).unwrap()), text);
        assert_eq!(marshal_string(&parse(text.as_bytes()).unwrap()), "[1,100000,100,0.0025,1.2345678901234568e+22,-0,-0,0.1,7]");
        assert!(parse(b"1e999").is_err());
        assert_eq!(marshal_string(&json!({"a": float(3.0), "b": 4, "c": 2.5})), r#"{"a":3,"b":4,"c":2.5}"#);
        assert_eq!(parse(b"12").unwrap().as_i64(), Some(12));
    }

    #[test]
    fn a_raw_value_is_compacted_and_keeps_its_order() {
        let raw: Vec<Raw> = parse_as(br#"[ { "b" : 1.0, "a" : "x \" < y" } ]"#).unwrap();
        assert_eq!(marshal_string(&raw), r#"[{"b":1.0,"a":"x \" \u003c y"}]"#);
        let raw: Raw = parse_as("{ \"a\": \"<\u{2028}\\u003c\" }".as_bytes()).unwrap();
        assert_eq!(marshal_plain(&(raw, "&\u{2029}")), br#"[{"a":"<\u2028\u003c"},"&\u2029"]"#);
    }

    #[test]
    fn half_an_emoji_does_not_refuse_the_body() {
        assert_eq!(
            parse(br#"{"a":"x\ud83d","b":"\ud83d\ude00","c":"\\ud83d"}"#).unwrap(),
            json!({"a": "x\u{fffd}", "b": "😀", "c": "\\ud83d"})
        );
        assert_eq!(parse(b"\"a\xff\"").unwrap(), json!("a\u{fffd}"));
        assert!(parse(b"{\"a\":").is_err());
        assert_eq!(parse_first::<Value>(br#" {"a":"\ud83d"} x"#).unwrap(), json!({"a": "\u{fffd}"}));
        assert!(parse(br#"{"a":1} x"#).is_err() && parse_first::<Value>(b"{\"a\"").is_err());
    }

    #[test]
    fn a_top_level_value_is_replaced_in_place() {
        let body = br#" { "messages":[{"model":"no"}], "model" : "a/b" ,"n":1.0}"#;
        assert_eq!(set_top_level_string(body, "model", "b").unwrap(), br#" { "messages":[{"model":"no"}], "model" : "b" ,"n":1.0}"#);
        assert_eq!(top_level_count(br#"{"model":1,"model":2,"x":{"model":3}}"#, "model"), 2);
        assert!(top_level_value(b"[1]", "model").is_none() && top_level_value(br#"{"a":1}"#, "model").is_none());
        assert!(top_level_value(br#"{"a":1 "model":2}"#, "model").is_none());
    }

    #[test]
    fn an_object_keeps_the_field_order_of_its_values() {
        #[derive(serde::Serialize)]
        struct Row {
            z: u8,
            a: &'static str,
        }
        let out = object! {"rows": [Row { z: 1, a: "<" }], "at": null_text()};
        assert_eq!(out.get(), "{\"at\":null,\"rows\":[{\"z\":1,\"a\":\"\\u003c\"}]}");
    }

    fn null_text() -> Option<&'static str> {
        None
    }
}
