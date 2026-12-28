//! Times, stored JSON values and lists as the Go build reads and writes them.

use std::collections::BTreeMap;

use intact_core::{gojson, util};
use jiff::Timestamp;
use serde::{Serialize, Serializer};
use serde_json::Value;

pub(crate) fn now() -> String {
    util::rfc3339(Timestamp::now())
}

pub(crate) fn now_ms() -> i64 {
    Timestamp::now().as_millisecond()
}

/// `time.Parse(time.RFC3339, text)`: stricter than the parser of jiff, which takes a space for the "T".
pub fn parse_rfc3339(text: &str) -> Option<Timestamp> {
    let bytes = text.as_bytes();
    let digits = |from: usize, to: usize| bytes.get(from..to).is_some_and(|b| b.iter().all(u8::is_ascii_digit));
    let is = |i: usize, c: u8| bytes.get(i) == Some(&c);
    if !(digits(0, 4) && is(4, b'-') && digits(5, 7) && is(7, b'-') && digits(8, 10) && is(10, b'T')) {
        return None;
    }
    // The hour may have one digit.
    let colon = if is(12, b':') { 12 } else { 13 };
    if !(digits(11, colon) && is(colon, b':') && digits(colon + 1, colon + 3) && is(colon + 3, b':') && digits(colon + 4, colon + 6)) {
        return None;
    }
    let mut at = colon + 6;
    if (is(at, b'.') || is(at, b',')) && digits(at + 1, at + 2) {
        at += 2;
        while digits(at, at + 1) {
            at += 1;
        }
    }
    let zone_ok = match bytes.get(at) {
        Some(b'Z') => at + 1 == bytes.len(),
        Some(b'+' | b'-') => at + 6 == bytes.len() && digits(at + 1, at + 3) && is(at + 3, b':') && digits(at + 4, at + 6),
        _ => false,
    };
    // Go has no leap second, and jiff would take one.
    if !zone_ok || &text[colon + 4..colon + 6] > "59" {
        return None;
    }
    text.parse().ok()
}

/// A stored `[]string`. `None` is a nil slice; an element that is no string reads as "".
pub(crate) fn string_list(stored: &str) -> Option<Vec<String>> {
    match gojson::parse_exact(stored.as_bytes()).ok()? {
        Value::Array(all) => Some(all.iter().map(|v| gojson::text(v).to_owned()).collect()),
        _ => None,
    }
}

/// A stored `map[string]string`, with the same rules.
pub(crate) fn string_map(stored: &str) -> Option<BTreeMap<String, String>> {
    match gojson::parse_exact(stored.as_bytes()).ok()? {
        Value::Object(all) => Some(all.iter().map(|(k, v)| (k.clone(), gojson::text(v).to_owned())).collect()),
        _ => None,
    }
}

/// A list that the Go build leaves nil when it is empty, so that it prints as `null`.
#[derive(Debug, Clone, PartialEq)]
pub struct NilVec<T>(pub Vec<T>);

impl<T> Default for NilVec<T> {
    fn default() -> Self {
        Self(Vec::new())
    }
}

impl<T> std::ops::Deref for NilVec<T> {
    type Target = Vec<T>;

    fn deref(&self) -> &Vec<T> {
        &self.0
    }
}

impl<T> std::ops::DerefMut for NilVec<T> {
    fn deref_mut(&mut self) -> &mut Vec<T> {
        &mut self.0
    }
}

impl<T> FromIterator<T> for NilVec<T> {
    fn from_iter<I: IntoIterator<Item = T>>(all: I) -> Self {
        Self(all.into_iter().collect())
    }
}

impl<T> IntoIterator for NilVec<T> {
    type Item = T;
    type IntoIter = std::vec::IntoIter<T>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.into_iter()
    }
}

impl<'a, T> IntoIterator for &'a NilVec<T> {
    type Item = &'a T;
    type IntoIter = std::slice::Iter<'a, T>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.iter()
    }
}

impl<T: Serialize> Serialize for NilVec<T> {
    fn serialize<S: Serializer>(&self, to: S) -> Result<S::Ok, S::Error> {
        (!self.0.is_empty()).then_some(&self.0).serialize(to)
    }
}
