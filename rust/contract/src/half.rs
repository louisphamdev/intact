//! The half of a trace that llm-switcher uploads, and the checks of what a caller sends.

use std::fmt;
use std::io::{self, Read};

use bytes::Bytes;
use intact_core::gojson;
use jiff::{SignedDuration, Timestamp, civil, tz::TimeZone};
use serde::Deserialize;

use crate::reduce::made_of;

/// The most bytes of a request or a response that a capture keeps.
pub const MAX_HALF_BYTES: usize = 4 * 1024 * 1024;

pub fn is_valid_trace_id(id: &str) -> bool {
    id.len() >= 16 && made_of(id, 64, b"_-")
}

pub fn is_valid_model_id(model: &str) -> bool {
    made_of(model, 128, b"._:/@+-")
}

pub fn is_valid_format(format: &str) -> bool {
    matches!(format, "openai" | "openai-chat" | "anthropic" | "responses" | "responses-ws" | "vertex" | "auto" | "antigravity" | "gemini")
}

/// The formats between which the switcher converted.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ConverterFormat {
    #[serde(deserialize_with = "gojson::null_is_zero")]
    pub in_format: String,
    #[serde(deserialize_with = "gojson::null_is_zero")]
    pub out_format: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct HalfPayload {
    #[serde(deserialize_with = "gojson::null_is_zero")]
    pub tool_request: String,
    #[serde(deserialize_with = "gojson::null_is_zero")]
    pub tool_response: String,
    #[serde(deserialize_with = "gojson::null_is_zero")]
    pub tool_version: String,
    #[serde(deserialize_with = "gojson::null_is_zero")]
    pub switcher_version: String,
    #[serde(deserialize_with = "gojson::null_is_zero")]
    pub converter: ConverterFormat,
}

#[derive(Debug, PartialEq)]
pub enum HalfError {
    TooLarge,
    Broken(String),
}

impl fmt::Display for HalfError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::TooLarge => "payload too large (exceeds 4 MiB)",
            Self::Broken(reason) => reason,
        })
    }
}

/// The upload without its gzip. An archive that would grow over the limit is not read further.
pub fn decompress_half(data: Bytes, gzip: bool) -> Result<Bytes, HalfError> {
    let plain = if gzip || data.starts_with(&[0x1f, 0x8b]) {
        if data.is_empty() {
            return Err(HalfError::Broken("EOF".into()));
        }
        let mut plain = Vec::new();
        let limit = MAX_HALF_BYTES as u64 + 1;
        let mut archive = flate2::bufread::MultiGzDecoder::new(&data[..]);
        // The last read finds an archive that is broken right at the limit: Go calls that one broken, not too large.
        let read = archive.by_ref().take(limit).read_to_end(&mut plain).and_then(|_| archive.read(&mut [0]));
        read.map_err(|e| HalfError::Broken(gzip_error(&e).into()))?;
        plain.into()
    } else {
        data
    };
    if plain.len() > MAX_HALF_BYTES { Err(HalfError::TooLarge) } else { Ok(plain) }
}

/// The text that Go has for the error.
fn gzip_error(err: &io::Error) -> &'static str {
    let text = err.to_string();
    match err.kind() {
        io::ErrorKind::UnexpectedEof => "unexpected EOF",
        _ if text.contains("header") => "gzip: invalid header",
        _ if text.contains("checksum") => "gzip: invalid checksum",
        _ => "flate: corrupt input",
    }
}

/// Three numbers of one to five digits.
fn is_version(text: &str) -> bool {
    let numbers: Vec<&str> = text.split('.').collect();
    numbers.len() == 3 && numbers.iter().all(|n| (1..=5).contains(&n.len()) && n.bytes().all(|c| c.is_ascii_digit()))
}

pub(crate) fn is_tool_version(text: &str) -> bool {
    match text.split_once(['-', '+']) {
        Some((version, build)) => is_version(version) && made_of(build, 32, b"."),
        None => is_version(text),
    }
}

/// An upload may have no version of the tool.
pub fn validate_tool_version(version: &str) -> Result<(), String> {
    if version.is_empty() || is_tool_version(version) { Ok(()) } else { Err("invalid toolVersion format".into()) }
}

/// "1.2.3+20260923T120000Z". The time is at most one day in the future.
pub fn validate_switcher_version(version: &str, now: Timestamp) -> Result<(), String> {
    let time = version.split_once('+').filter(|(numbers, _)| is_version(numbers)).map(|(_, time)| time).filter(|time| {
        time.len() == 16
            && time.bytes().enumerate().all(|(i, c)| {
                if i == 8 {
                    c == b'T'
                } else if i == 15 {
                    c == b'Z'
                } else {
                    c.is_ascii_digit()
                }
            })
    });
    let time = time.ok_or("invalid switcherVersion format")?;
    let built = utc(time).map_err(|field| format!("invalid time in switcherVersion: parsing time {time:?}: {field} out of range"))?;
    if built > TimeZone::UTC.to_datetime(now + SignedDuration::from_hours(24)) {
        return Err("switcherVersion time is more than 1 day in the future".into());
    }
    Ok(())
}

/// Reads "20060102T150405Z". The error is the field that Go finds out of range.
fn utc(time: &str) -> Result<civil::DateTime, &'static str> {
    let number =
        |from: usize, to: usize, name, min: i16, max: i16| time[from..to].parse().ok().filter(|n| (min..=max).contains(n)).ok_or(name);
    let month = number(4, 6, "month", 1, 12)? as i8;
    let hour = number(9, 11, "hour", 0, 23)? as i8;
    let minute = number(11, 13, "minute", 0, 59)? as i8;
    let second = number(13, 15, "second", 0, 59)? as i8;
    let day = number(6, 8, "day", 1, 31)? as i8;
    civil::DateTime::new(number(0, 4, "year", 0, 9999)?, month, day, hour, minute, second, 0).map_err(|_| "day")
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{Compression, write::GzEncoder};
    use std::io::Write;

    #[test]
    fn a_bomb_is_refused_and_a_broken_archive_is_named() {
        let gzip = |data: &[u8]| {
            let mut to = GzEncoder::new(Vec::new(), Compression::fast());
            to.write_all(data).unwrap();
            to.finish().unwrap()
        };
        let small = gzip(b"{}");
        let read = |data: &[u8]| decompress_half(Bytes::copy_from_slice(data), true).map_err(|e| e.to_string());
        let too_large = Err("payload too large (exceeds 4 MiB)".to_owned());
        let over = gzip(&vec![0; MAX_HALF_BYTES + 1]);
        assert_eq!(read(&over), too_large);
        assert_eq!(read(&over[..over.len() - 1]), Err("unexpected EOF".to_owned()));
        assert_eq!(read(&gzip(&vec![0; MAX_HALF_BYTES])).unwrap().len(), MAX_HALF_BYTES);
        assert_eq!(decompress_half(vec![b' '; MAX_HALF_BYTES + 1].into(), false), Err(HalfError::TooLarge));
        assert_eq!(decompress_half(small.clone().into(), false).unwrap(), "{}");
        assert_eq!(read(&[&small[..], &small].concat()).unwrap(), "{}{}");
        let mut checksum = small.clone();
        checksum[small.len() - 6] ^= 1;
        for (data, want) in [
            (&b""[..], "EOF"),
            (b"{\"a\":123456789}", "gzip: invalid header"),
            (&small[..5], "unexpected EOF"),
            (&small[..small.len() - 9], "unexpected EOF"),
            (&small[..small.len() - 1], "unexpected EOF"),
            (&checksum, "gzip: invalid checksum"),
            (&[&small[..], b"0123456789ab"].concat(), "gzip: invalid header"),
        ] {
            assert_eq!(read(data), Err(want.to_owned()));
        }
    }
}
