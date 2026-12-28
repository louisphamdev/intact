//! The rate-limit and quota headers of the last answer that each account got. A provider without a quota
//! endpoint (Groq, OpenRouter, NVIDIA…) still shows where it stands; Codex and Copilot report their windows
//! this way too.

use std::collections::{BTreeMap, HashMap};

use hyper::header::HeaderMap;
use serde::Serialize;

use intact_core::util::{Mutex, rfc3339_nano};

#[derive(Default)]
pub struct RateHeaders(Mutex<HashMap<String, RateSnapshot>>);

#[derive(Clone, Serialize)]
pub struct RateSnapshot {
    #[serde(serialize_with = "nano")]
    pub at: jiff::Timestamp,
    pub headers: BTreeMap<String, String>,
}

fn nano<S: serde::Serializer>(at: &jiff::Timestamp, s: S) -> Result<S::Ok, S::Error> {
    s.serialize_str(&rfc3339_nano(*at))
}

const PREFIXES: [&str; 6] = ["x-ratelimit-", "ratelimit-", "anthropic-ratelimit-", "x-codex-", "x-quota-snapshot-", "retry-after"];

impl RateHeaders {
    /// Keeps the quota headers of one answer, if it has any.
    pub fn capture(&self, connection: &str, headers: &HeaderMap) {
        let kept = headers.keys().filter(|k| PREFIXES.iter().any(|p| k.as_str().starts_with(p)));
        let headers: BTreeMap<_, _> = kept.map(|k| (k.as_str().to_owned(), intact_core::net::header(headers, k.as_str()))).collect();
        if !headers.is_empty() {
            self.0.lock().insert(connection.to_owned(), RateSnapshot { at: jiff::Timestamp::now(), headers });
        }
    }

    pub fn get(&self, connection: &str) -> Option<RateSnapshot> {
        self.0.lock().get(connection).cloned()
    }
}
