//! One JSON line per answered request, so the cache ratio can be split by client, tool version, key and session
//! source. The daily usage keeps only a sum per key and model, which cannot say which client missed.
//!
//! Off unless INTACT_CACHE_TRACE names a file. It only reads what the proxy already holds.

use std::fs::File;
use std::io::Write;
use std::sync::OnceLock;

use hyper::header::HeaderMap;
use serde_json::json;

use super::proxy::Relay;
use intact_core::util::{Mutex, head};
use intact_core::{gojson, net};
use intact_parts::usage::Counts;

fn file() -> Option<&'static Mutex<File>> {
    static FILE: OnceLock<Option<Mutex<File>>> = OnceLock::new();
    FILE.get_or_init(|| {
        let path = std::env::var("INTACT_CACHE_TRACE").ok().filter(|p| !p.is_empty())?;
        let mut options = File::options();
        options.append(true).create(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        options.open(path).ok().map(Mutex::new)
    })
    .as_ref()
}

/// What the provider was sent. It is kept only while the trace is on.
#[derive(Clone)]
pub struct Sent {
    path: String,
    headers: HeaderMap,
    length: usize,
}

impl Sent {
    pub fn of(call: &net::Call) -> Option<Self> {
        file()?;
        let path = url::Url::parse(&call.url).map_or_else(|_| String::new(), |u| u.path().to_owned());
        Some(Self { path, headers: call.headers.clone(), length: call.body.len() })
    }
}

/// Records one answered request with the counts of its answer.
pub fn trace(relay: &Relay<'_>, answer: &net::Answer, counts: &Counts) {
    let (Some(file), Some(sent)) = (file(), answer.extensions.get::<Sent>()) else { return };
    let header = |name: &str| net::header(&sent.headers, name);
    let short = |name: &str| head(&header(name), 8).to_owned();
    let line = json!({
        "t": jiff::ZonedDateTime::now().strftime("%Y-%m-%dT%H:%M:%S%:z").to_string(),
        "key": relay.ctx.principal.client(),
        "conn": head(relay.connection, 8),
        "model": if relay.served.is_empty() { &counts.model } else { relay.served },
        "path": sent.path,
        "status": answer.status,
        "in": counts.input_tokens,
        "cached": counts.cached_tokens,
        "out": counts.output_tokens,
        "ua": header("User-Agent"),
        "sent_len": sent.length,
        // "s:" a named session, "c:" the head of the conversation only, "" none.
        "affinity": head(&relay.ctx.session_key, 2),
        "h_cc_sess": short("X-Claude-Code-Session-Id"),
        "h_sess": short("Session-Id"),
        "h_thread": short("Thread-Id"),
        "h_x_sess": short("X-Session-Id"),
        "h_opencode": short("X-Opencode-Session"),
        "retry_hdr": answer.headers.contains_key("retry-after"),
    });
    let mut line = gojson::marshal(&line);
    line.push(b'\n');
    let _ = file.lock().write_all(&line);
}
