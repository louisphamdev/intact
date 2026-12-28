//! The log of failed upstream answers: each attempt with its status, latency, headers, answer and the request that
//! was sent, a signature that groups alike errors, and a first class. Kept 14 days, 20000 rows at most.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use bytes::Bytes;
use hyper::header::HeaderMap;
use regex::Regex;
use serde::Serialize;
use serde_json::Value;
use tokio::time::Instant;

use super::Api;
use super::ctx::Ctx;
use super::http::{Req, Writer};
use super::proxy::Outgoing;
use super::quota::{AccountQuota, QuotaWindow};
use super::variants::split_variant;
use super::{SLOW_HEADERS, millis};
use intact_core::gojson::{self, text};
use intact_core::log;
use intact_core::net::{self, Answer};
use intact_core::object;
use intact_core::util::{Mutex, head};
use intact_parts::filter::canonical_header_key;
use intact_store::{Connection, ErrorFilter, UpstreamError};

const KEEP_DAYS: i64 = 14;
const KEEP_ROWS: i64 = 20_000;
const TEXT_LIMIT: usize = 64 << 10;
/// The full request that is kept per group, for the replay.
const BODY_LIMIT: usize = 8 << 20;
const FAKE_FAST_MS: i64 = 800;
const FAKE_QUOTA_LEFT: f64 = 0.10;

/// Classes of an error.
pub const NETWORK: &str = "network";
pub const TIMEOUT: &str = "timeout";
pub const AUTH: &str = "auth";
/// The provider refused the request (4xx).
pub const REJECTED: &str = "rejected";
/// A real limit: the quota is low, or unknown.
pub const RATE_LIMIT: &str = "rate_limit";
/// A 429 in a blink with quota left: refused content.
pub const FAKE_429: &str = "fake_rate_limit";
pub const SERVER: &str = "server";
pub const OTHER: &str = "other";

fn class_of(status: u16) -> &'static str {
    match status {
        0 => NETWORK,
        401 | 403 => AUTH,
        408 | 504 | 524 => TIMEOUT,
        429 => RATE_LIMIT,
        500.. => SERVER,
        400.. => REJECTED,
        _ => OTHER,
    }
}

/// The human message of an error answer.
pub fn err_message(body: &[u8]) -> String {
    let answer = gojson::parse(body).unwrap_or(Value::Null);
    let named = ["message", "detail", "error", "error_description"].map(|key| text(&answer[key]));
    let all = [text(&answer["error"]["message"])].into_iter().chain(named);
    if let Some(message) = all.into_iter().find(|m| !m.is_empty()) {
        return message.to_owned();
    }
    head(String::from_utf8_lossy(body).trim(), 300).to_owned()
}

/// Groups alike errors: the status and the message with ids and numbers replaced.
pub fn err_signature(status: u16, message: &str) -> String {
    static ID: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)(?-u:\b)[0-9a-f]{8,}(-[0-9a-f]{4,})*(?-u:\b)|req_[A-Za-z0-9]+|(?-u:\b)[A-Za-z0-9_-]{24,}(?-u:\b)")
            .expect("a constant")
    });
    static NUMBER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[0-9]+(\.[0-9]+)?").expect("a constant"));
    static SPACE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[\t\n\f\r ]+").expect("a constant"));
    let message = message.to_lowercase();
    let message = ID.replace_all(&message, "#");
    let message = NUMBER.replace_all(&message, "#");
    let message = SPACE.replace_all(message.trim(), " ");
    format!("{status} {}", head(&message, 160))
}

fn err_headers(headers: &HeaderMap) -> String {
    let mut out = BTreeMap::new();
    for name in ["Retry-After", "Content-Type", "X-Request-Id", "Request-Id", "Cf-Ray", "X-Goog-Request-Id"] {
        let value = net::header(headers, name);
        if !value.is_empty() {
            out.insert(name.to_owned(), value);
        }
    }
    for name in headers.keys() {
        if name.as_str().contains("ratelimit") || name.as_str().contains("quota") {
            let all: Vec<_> = headers.get_all(name).iter().map(|v| String::from_utf8_lossy(v.as_bytes())).collect();
            out.insert(canonical_header_key(name.as_str()), all.join(", "));
        }
    }
    if out.is_empty() { String::new() } else { gojson::marshal_string(&out) }
}

fn clip(body: &[u8]) -> String {
    let cut = &body[..body.len().min(TEXT_LIMIT)];
    let text = String::from_utf8_lossy(cut);
    if cut.len() < body.len() { format!("{text}…") } else { text.into_owned() }
}

/// Lets a 429 force one quota read per account and interval, so a burst of 429s (fake ones included) cannot
/// hammer the quota endpoint of a provider.
#[derive(Default)]
pub struct RecheckGate(Mutex<HashMap<String, Instant>>);

const RECHECK_EVERY: Duration = Duration::from_secs(30);

impl RecheckGate {
    fn allow(&self, connection: &str) -> bool {
        let mut last = self.0.lock();
        if last.get(connection).is_some_and(|at| at.elapsed() < RECHECK_EVERY) {
            return false;
        }
        last.insert(connection.to_owned(), Instant::now());
        true
    }
}

impl Api {
    /// Sends like [`Api::send`] and keeps any failure. The body of an error answer is read and put back, so the
    /// caller relays it untouched.
    pub async fn send_logged(self: &Arc<Self>, o: &Outgoing<'_>, secret: &str, body: &Bytes) -> Result<Answer, String> {
        let start = Instant::now();
        let ctx = &o.r.ctx;
        let mut sent = self.send(o, secret, body.clone()).await;
        let ms = millis(start.elapsed());
        let (provider, connection) = (&o.connection.provider, &o.connection.id);
        let client = ctx.principal.client();
        let mut e = UpstreamError {
            provider: provider.clone(),
            connection: connection.clone(),
            model: o.model.to_owned(),
            client: client.to_owned(),
            client_key_id: ctx.principal.key_id.clone(),
            endpoint: o.path.to_owned(),
            latency_ms: ms,
            quota_left: -1.0,
            ..Default::default()
        };
        let mut status = 0;
        match &mut sent {
            Err(error) => {
                let timed_out = ctx.err().is_none() && error.contains("deadline");
                e.class = if timed_out { TIMEOUT } else { NETWORK }.into();
                e.message = error.clone();
            }
            Ok(answer) if answer.status >= 400 => {
                let (text, _) = answer.read_some(TEXT_LIMIT).await;
                status = answer.status;
                e.status = status.into();
                e.class = class_of(status).into();
                e.message = err_message(&text);
                e.headers = err_headers(&answer.headers);
                e.resp_body = clip(&text);
                answer.with_body(text);
            }
            Ok(_) => {
                if start.elapsed() >= SLOW_HEADERS {
                    log!(
                        "v1 upstream: client={client} headers after {ms}ms from {provider}/{} conn={connection} model={}",
                        o.path,
                        o.model
                    );
                }
                return sent;
            }
        }
        // A model test keeps its own result: its prompt caused this error, not a client, so the error review must
        // not act on it.
        if ctx.test.is_some() {
            return sent;
        }
        if status == 0 && ctx.err().is_some() {
            // The client went away. That is no error of the provider, but say how long it waited.
            log!(
                "v1 upstream: client={client} gave up after {ms}ms waiting on {provider}/{} conn={connection} model={}: {}",
                o.path,
                o.model,
                e.message
            );
            return sent;
        }
        e.signature = err_signature(status, &e.message);
        e.req_body = clip(body);
        let full = (status >= 400 && body.len() > TEXT_LIMIT && body.len() <= BODY_LIMIT).then(|| body.clone());
        let id = self.store.run(move |db| {
            let id = db.add_upstream_error(&e).ok()?;
            if let Some(full) = full {
                let _ = db.save_error_body(&e.provider, &e.signature, id, &String::from_utf8_lossy(&full));
            }
            Some(id)
        });
        let id = id.await;
        if let Some(id) = id
            && status == 429
        {
            let (api, connection, model) = (Arc::clone(self), o.connection.clone(), o.model.to_owned());
            tokio::spawn(async move { api.classify_429(id, connection, &model, ms).await });
        }
        static INSERTS: AtomicI64 = AtomicI64::new(0);
        if (INSERTS.fetch_add(1, Ordering::Relaxed) + 1) % 200 == 0 {
            self.store.start_slow(|db| drop(db.prune_upstream_errors(KEEP_DAYS, KEEP_ROWS)));
        }
        sent
    }

    /// The insert counter starts again with the process, so the log is pruned at the start and daily as well.
    pub async fn error_prune_loop(self: Arc<Self>) {
        loop {
            if let Err(err) = self.store.run_slow(|db| db.prune_upstream_errors(KEEP_DAYS, KEEP_ROWS)).await {
                log!("upstream error prune: {err}");
            }
            tokio::time::sleep(Duration::from_secs(24 * 3600)).await;
        }
    }

    /// Reads the quota of an account after a 429. A 429 in a blink while the quota of the model is far from spent
    /// is the provider refusing the content, not a real limit.
    async fn classify_429(self: Arc<Self>, id: i64, connection: Connection, model: &str, ms: i64) {
        let answered = Instant::now();
        let ctx = Ctx::default().within(Duration::from_secs(30));
        let quota = self.quota_for(&ctx, &connection, false).await;
        let mut left = quota_class(&quota, model).0;
        // The cache says that quota is left, but it was read before this 429. Read it now, so a spent account is
        // skipped from the next request on.
        if left > 0.0 && quota.done_at.is_none_or(|at| at < answered) && self.quota_recheck.allow(&connection.id) {
            let fresh = self.quota_for(&ctx, &connection, true).await;
            if fresh.error.is_empty() && !fresh.windows.is_empty() {
                left = quota_class(&fresh, model).0;
            }
        }
        let class = if left > FAKE_QUOTA_LEFT && ms < FAKE_FAST_MS { FAKE_429 } else { RATE_LIMIT };
        let _ = self.store.run(move |db| db.set_error_quota(id, left, class)).await;
    }
}

/// The share of quota that is left for a model, and the windows that say it: the model's own window when the
/// provider has one per model, else the tightest one; -1 when unknown. Windows come in name order, so the longest
/// prefix has to win: the window of gemini-3.8-flash must not answer for gemini-3.8-flash-lite.
pub fn quota_class(quota: &AccountQuota, model: &str) -> (f64, Vec<QuotaWindow>) {
    #[derive(Default)]
    struct Class(Option<f64>, Vec<QuotaWindow>);
    impl Class {
        fn add(&mut self, left: f64, window: &QuotaWindow) {
            self.0 = Some(self.0.map_or(left, |l| l.min(left)));
            self.1.push(window.clone());
        }
    }
    let [mut plain, mut exact, mut base_of, mut prefix] = [const { Class(None, Vec::new()) }; 4];
    let mut prefix_len = 0;
    let (base, _) = split_variant(model);
    for window in quota.windows.iter().filter(|w| w.used_pct >= 0.0) {
        let left = (1.0 - window.used_pct / 100.0).max(0.0); // above 100 % is spent, not unknown
        match window.name.strip_prefix("model ") {
            None => plain.add(left, window),
            Some(name) if name == model => exact.add(left, window),
            Some(name) if !base.is_empty() && name == base => base_of.add(left, window),
            Some(name) if model.starts_with(name) => {
                if prefix.0.is_none() || name.len() > prefix_len {
                    (prefix, prefix_len) = (Class::default(), name.len());
                }
                if name.len() == prefix_len {
                    prefix.add(left, window);
                }
            }
            Some(_) => {}
        }
    }
    let class = [exact, base_of, prefix].into_iter().find(|c| c.0.is_some()).unwrap_or(plain);
    (class.0.unwrap_or(-1.0), class.1)
}

// ---------- the routes ----------

/// The errors of one signature.
#[derive(Serialize, Clone, Default)]
#[serde(rename_all = "camelCase")]
pub struct ErrorGroup {
    pub signature: String,
    pub provider: String,
    pub status: i64,
    pub classes: BTreeMap<String, i64>,
    pub count: i64,
    pub first: String,
    pub last: String,
    /// `null` when no error names one.
    pub models: Option<Vec<String>>,
    pub message: String,
    pub last_id: i64,
    pub median_ms: i64,
}

/// An admin reads every error, a dashboard key only the errors that it caused. An error stored before the key id
/// was recorded belongs to no key.
fn owns_error(r: &Req, e: &UpstreamError) -> bool {
    let p = &r.ctx.principal;
    p.admin || !e.client_key_id.is_empty() && e.client_key_id == p.key_id
}

/// The bodies can hold the prompt of another client.
fn hide_bodies(r: &Req, e: &mut UpstreamError) {
    if !owns_error(r, e) {
        e.req_body.clear();
        e.resp_body.clear();
    }
}

impl Api {
    /// ?provider=&class=&status=&signature=&since=&limit=
    pub async fn errors_list(self: &Arc<Self>, r: &mut Req, w: &mut Writer) {
        let number = |name: &str| r.query_value(name).parse().unwrap_or(0);
        let filter = ErrorFilter {
            provider: r.query_value("provider"),
            class: r.query_value("class"),
            signature: r.query_value("signature"),
            since: r.query_value("since"),
            status: number("status"),
            limit: number("limit"),
            ..Default::default()
        };
        let Ok(mut list) = self.store.run(move |db| db.list_upstream_errors(&filter)).await else {
            return w.error(500, "cannot read errors").await;
        };
        list.iter_mut().for_each(|e| hide_bodies(r, e));
        w.json(&object! {"errors": list}).await;
    }

    /// One error with its bodies.
    pub async fn error_get(self: &Arc<Self>, r: &mut Req, w: &mut Writer) {
        let id = r.var("id").parse().unwrap_or(0);
        let Ok(Some(mut e)) = self.store.run(move |db| db.get_upstream_error(id)).await else {
            return w.error(404, "no such error").await;
        };
        hide_bodies(r, &mut e);
        w.json(&e).await;
    }

    /// The errors grouped by signature: ?provider=&since=
    pub async fn error_stats(self: &Arc<Self>, r: &mut Req, w: &mut Writer) {
        let filter = ErrorFilter { provider: r.query_value("provider"), since: r.query_value("since"), ..Default::default() };
        match self.error_groups(filter).await {
            Ok(groups) => w.json(&object! {"groups": groups}).await,
            Err(_) => w.error(500, "cannot read errors").await,
        }
    }

    pub async fn error_groups(&self, filter: ErrorFilter) -> intact_store::Result<Vec<ErrorGroup>> {
        let filter = ErrorFilter { limit: 5000, ..filter };
        let list = self.store.run(move |db| db.list_upstream_errors(&filter)).await?;
        Ok(grouped(list))
    }

    /// How many answers of a provider refused a request since a time: the evidence that a blacklist needs, so no
    /// real limits and no network faults.
    pub async fn refusals_since(&self, provider: &str, since: &str) -> usize {
        let filter = ErrorFilter { provider: provider.into(), since: since.into(), limit: 5000, ..Default::default() };
        let list = self.store.run(move |db| db.list_upstream_errors(&filter)).await.unwrap_or_default();
        list.iter().filter(|e| matches!(e.class.as_str(), REJECTED | FAKE_429)).count()
    }
}

/// `list` has the newest error first.
fn grouped(list: Vec<UpstreamError>) -> Vec<ErrorGroup> {
    let mut index = HashMap::new();
    let mut groups: Vec<(ErrorGroup, Vec<i64>)> = Vec::new();
    for e in list {
        let at = *index.entry((e.provider.clone(), e.signature.clone())).or_insert_with(|| {
            let (signature, provider, message, last) = (e.signature, e.provider, e.message, e.at.clone());
            groups.push((
                ErrorGroup { signature, provider, status: e.status, message, last, last_id: e.id, ..Default::default() },
                Vec::new(),
            ));
            groups.len() - 1
        });
        let (group, latencies) = &mut groups[at];
        group.count += 1;
        group.first = e.at;
        *group.classes.entry(e.class).or_default() += 1;
        if !e.model.is_empty() {
            let models = group.models.get_or_insert_default();
            if models.len() < 8 && !models.contains(&e.model) {
                models.push(e.model);
            }
        }
        latencies.push(e.latency_ms);
    }
    let finished = groups.into_iter().map(|(mut group, mut latencies)| {
        latencies.sort_unstable();
        group.median_ms = latencies[latencies.len() / 2];
        group
    });
    finished.collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alike_errors_get_one_signature() {
        for (message, want) in [
            ("Rate limit of 20.5 req reached,  retry in 3s", "429 rate limit of # req reached, retry in #s"),
            ("Request req_011CabC failed for 3f2504e0-4f89-11d3-9a0c-0305e82c3301", "429 request # failed for #"),
            ("org abcdefghijklmnopqrstuvwxyz is off", "429 org # is off"),
            ("", "429 "),
        ] {
            assert_eq!(err_signature(429, message), want);
        }
        assert_eq!(err_signature(0, &"é".repeat(100)).len(), 162);
    }

    #[test]
    fn the_message_of_an_answer_is_found() {
        for (body, want) in [
            (r#"{"error":{"message":"a"},"message":"b"}"#, "a"),
            (r#"{"error":"c","error_description":"d"}"#, "c"),
            (r#"{"detail":"e"}"#, "e"),
            (r#"{"error":{"code":1}}"#, r#"{"error":{"code":1}}"#),
            (" plain ", "plain"),
        ] {
            assert_eq!(err_message(body.as_bytes()), want);
        }
    }

    #[test]
    fn the_window_of_the_model_decides() {
        let windows = [("5h", 50.0), ("weekly", 120.0), ("model a", 10.0), ("model a-b", 40.0), ("model c", -1.0)];
        let windows = windows.map(|(name, used_pct)| QuotaWindow { name: name.into(), used_pct, ..Default::default() }).to_vec();
        let quota = AccountQuota { windows, ..Default::default() };
        let class = |model: &str| {
            let (left, windows) = quota_class(&quota, model);
            (left, windows.len())
        };
        assert_eq!(class("a-b-c"), (0.6, 1));
        assert_eq!(class("a"), (0.9, 1));
        assert_eq!(class("c"), (0.0, 2));
        assert_eq!(quota_class(&AccountQuota::default(), "a").0, -1.0);
    }

    #[test]
    fn a_group_holds_its_counts() {
        let error = |id, model: &str, latency_ms| UpstreamError {
            id,
            provider: "p".into(),
            signature: "s".into(),
            at: id.to_string(),
            model: model.into(),
            class: "auth".into(),
            latency_ms,
            ..Default::default()
        };
        let all = grouped(vec![error(3, "m", 30), error(2, "", 10), error(1, "m", 20)]);
        let group = &all[0];
        assert_eq!((all.len(), group.count, group.last_id, group.median_ms), (1, 3, 3, 20));
        assert_eq!(
            (group.first.as_str(), group.last.as_str(), group.models.as_deref(), group.classes["auth"]),
            ("1", "3", Some(&["m".to_owned()][..]), 3)
        );
    }
}
