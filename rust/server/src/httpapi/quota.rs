//! The quota of each account: the cache in front of the providers, and the lists that show it.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::Duration;

use jiff::{SignedDuration, Timestamp};
use serde::Serialize;
use tokio::sync::watch;
use tokio::time::Instant;

use super::Api;
use super::catalog::provider_for;
use super::ctx::{CANCELED, Ctx};
use super::http::{Req, Writer};
use super::quota_providers::{ReadError, Reader};
use super::quota_resets::QuotaReset;
use intact_core::object;
use intact_core::util::{Mutex, quote, rfc3339};
use intact_store::{Connection, parse_rfc3339};

/// One limit of an account: a rolling window, a monthly pool, the share of a model.
#[derive(Clone, Default, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QuotaWindow {
    pub name: String,
    /// 0 to 100, or -1 when the provider gives no ratio.
    pub used_pct: f64,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub used: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub limit: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub reset_at: String,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub unlimited: bool,
}

/// What intact knows of the quota of one account.
#[derive(Clone, Default, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountQuota {
    pub connection_id: String,
    pub provider: String,
    pub label: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub plan: String,
    /// "api": read from the provider. "headers": from its last answer. "stale": the last good read, and `error` says
    /// why it is not current.
    pub source: &'static str,
    pub windows: Vec<QuotaWindow>,
    pub resets: Vec<QuotaReset>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub resets_error: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub error: String,
    /// When the read started, to the second.
    pub fetched_at: String,

    /// Claude sent the block that its weekly reset, or its grants, are read from.
    #[serde(skip)]
    pub has_juniper_tide: bool,
    #[serde(skip)]
    pub has_cedar_ember: bool,
    /// When the read ended.
    #[serde(skip)]
    pub done_at: Option<Instant>,
    /// Holds every read of this account after a 429, so that intact does not keep the limit alive.
    #[serde(skip)]
    pub retry_until: Option<Instant>,
}

const TTL: Duration = Duration::from_secs(60);
const READ_TIMEOUT: Duration = Duration::from_secs(20);
const BACKOFF_MIN: Duration = Duration::from_secs(5 * 60);
const BACKOFF_MAX: Duration = Duration::from_secs(30 * 60);

/// How long to stop reading after an error. Only a 429 asks for a pause.
fn backoff(err: &ReadError) -> Option<Duration> {
    (err.status == 429).then(|| err.retry_after.clamp(BACKOFF_MIN, BACKOFF_MAX))
}

impl AccountQuota {
    /// `read` as the quota of this account, read now.
    fn of(c: &Connection, read: Self) -> Self {
        let (connection_id, provider, label) = (c.id.clone(), c.provider.clone(), c.label.clone());
        Self { connection_id, provider, label, fetched_at: rfc3339(Timestamp::now()), ..read }
    }

    fn failed(c: &Connection, error: &str) -> Self {
        Self::of(c, Self { error: error.to_owned(), ..Self::default() })
    }

    fn is_held(&self) -> bool {
        self.retry_until.is_some_and(|until| Instant::now() < until)
    }

    fn is_fresh(&self) -> bool {
        parse_rfc3339(&self.fetched_at)
            .is_some_and(|at| Timestamp::now().duration_since(at) < SignedDuration::try_from(TTL).unwrap_or_default())
    }
}

/// A running read. It holds the quota once it ends.
type Flight = watch::Receiver<Option<AccountQuota>>;

#[derive(Default)]
pub struct QuotaCache(Mutex<Cache>);

/// Reads are numbered as they start. One that ends after a newer one is not stored: it saw an older state.
#[derive(Default)]
struct Cache {
    last: u64,
    current: HashMap<String, AccountQuota>,
    /// The newest read that counts, by account.
    newest: HashMap<String, u64>,
    flights: HashMap<String, (u64, Flight)>,
    /// The last read with windows. Only the lists show it; the routing reads `current`, which holds the error.
    last_good: HashMap<String, AccountQuota>,
}

impl Cache {
    fn next(&mut self) -> u64 {
        self.last += 1;
        self.last
    }

    fn put(&mut self, read: u64, quota: &AccountQuota) {
        let id = &quota.connection_id;
        let newest = self.newest.entry(id.clone()).or_default();
        if read <= *newest {
            return;
        }
        *newest = read;
        self.current.insert(id.clone(), quota.clone());
        if quota.error.is_empty() && !quota.windows.is_empty() {
            self.last_good.insert(id.clone(), quota.clone());
        }
    }
}

impl QuotaCache {
    /// The last quota that was read from an account.
    pub fn cached(&self, connection: &str) -> Option<AccountQuota> {
        self.0.lock().current.get(connection).cloned()
    }

    /// Forgets the quota of an account. A read that runs now is not stored either.
    pub fn invalidate(&self, connection: &str) {
        let mut cache = self.0.lock();
        cache.current.remove(connection);
        let read = cache.next();
        cache.newest.insert(connection.to_owned(), read);
    }

    /// Answers a failed read without windows with the last good one, marked stale and with the error of now.
    fn or_last_good(&self, quota: AccountQuota) -> AccountQuota {
        if quota.error.is_empty() || !quota.windows.is_empty() {
            return quota;
        }
        match self.0.lock().last_good.get(&quota.connection_id) {
            Some(good) => AccountQuota { source: "stale", error: quota.error, ..good.clone() },
            None => quota,
        }
    }
}

impl Api {
    /// The quota of an account: from the cache while it is fresh, else from one shared read. `refresh` reads again.
    pub async fn quota_for(self: &Arc<Self>, ctx: &Ctx, c: &Connection, refresh: bool) -> AccountQuota {
        if refresh {
            if let Some(held) = self.quota.cached(&c.id).filter(AccountQuota::is_held) {
                return held;
            }
            let read = self.quota.0.lock().next();
            let quota = self.read_quota(ctx, c).await;
            self.quota.0.lock().put(read, &quota);
            return quota;
        }
        let mut flight = {
            let mut cache = self.quota.0.lock();
            if let Some(quota) = cache.current.get(&c.id).filter(|q| q.is_held() || q.is_fresh()) {
                return quota.clone();
            }
            let newest = cache.newest.get(&c.id).copied().unwrap_or(0);
            // A read whose task died has closed its channel.
            match cache.flights.get(&c.id).filter(|(read, flight)| *read > newest && flight.has_changed().is_ok()) {
                Some((_, flight)) => flight.clone(),
                None => {
                    let read = cache.next();
                    let (done, flight) = watch::channel(None);
                    cache.flights.insert(c.id.clone(), (read, flight.clone()));
                    // The read outlives the caller that started it: others wait for it.
                    let (api, ctx, c) = (Arc::clone(self), ctx.detached(), c.clone());
                    tokio::spawn(async move {
                        let quota = api.read_quota(&ctx, &c).await;
                        let mut cache = api.quota.0.lock();
                        cache.put(read, &quota);
                        if cache.flights.get(&c.id).is_some_and(|(flying, _)| *flying == read) {
                            cache.flights.remove(&c.id);
                        }
                        done.send_replace(Some(quota));
                    });
                    flight
                }
            }
        };
        let ended = tokio::select! {
            ended = flight.wait_for(Option::is_some) => ended.ok().and_then(|quota| quota.clone()),
            () = ctx.done() => return AccountQuota::failed(c, ctx.err().unwrap_or(CANCELED)),
        };
        // A newer read may have ended meanwhile.
        self.quota.cached(&c.id).or(ended).unwrap_or_else(|| AccountQuota::failed(c, "the quota read stopped"))
    }

    /// Asks the provider, when it has a quota endpoint. Without a window from there, the rate-limit headers of the last
    /// answer say where the account stands.
    async fn read_quota(self: &Arc<Self>, ctx: &Ctx, c: &Connection) -> AccountQuota {
        let ctx = ctx.detached().within(READ_TIMEOUT);
        let mut quota = AccountQuota::of(c, AccountQuota::default());
        if let Some(reader) = Reader::of(c) {
            let read = match self.secret_for(&ctx, &c.id).await {
                Ok(token) => self.ask_quota(reader, &ctx, c, &token).await,
                Err(err) => Err(err.into()),
            };
            match read {
                Ok(read) => quota = AccountQuota { source: "api", fetched_at: quota.fetched_at, ..AccountQuota::of(c, read) },
                Err(err) => (quota.error, quota.retry_until) = (err.to_string(), backoff(&err).map(|pause| Instant::now() + pause)),
            }
        }
        if quota.windows.is_empty()
            && let Some(last) = self.rate.get(&c.id)
        {
            (quota.windows, quota.source) = (windows_from_headers(&last.headers), "headers");
            if !quota.windows.is_empty() {
                quota.error.clear();
            }
        }
        quota.done_at = Some(Instant::now());
        quota
    }

    /// Reads the quota from the provider now, past the cache and past the pause of a 429.
    pub async fn fresh_quota(self: &Arc<Self>, ctx: &Ctx, c: &Connection) -> Result<AccountQuota, ReadError> {
        let reader = Reader::of(c).ok_or_else(|| format!("no quota fetcher for provider {}", quote(&c.provider)))?;
        let ctx = ctx.detached().within(READ_TIMEOUT);
        let token = self.secret_for(&ctx, &c.id).await?;
        let read = self.quota.0.lock().next();
        let quota = AccountQuota { source: "api", ..AccountQuota::of(c, self.ask_quota(reader, &ctx, c, &token).await?) };
        self.quota.0.lock().put(read, &quota);
        Ok(quota)
    }

    /// The quota of the dashboard, which may ask for a read now.
    pub async fn quota_page(self: &Arc<Self>, r: &mut Req, w: &mut Writer) {
        self.quota_list(r, w, true).await;
    }

    pub async fn quota_api(self: &Arc<Self>, r: &mut Req, w: &mut Writer) {
        self.quota_list(r, w, false).await;
    }

    /// Answers with the quota of every active account, read at the same time. Query: provider, connection, refresh=1.
    async fn quota_list(self: &Arc<Self>, r: &Req, w: &mut Writer, may_refresh: bool) {
        let Ok(mut list) = self.store.run(|db| db.list_connections()).await else {
            return w.error(500, "cannot read connections").await;
        };
        let (provider, connection) = (r.query_value("provider"), r.query_value("connection"));
        let same_site = matches!(r.header("Sec-Fetch-Site").as_str(), "" | "same-origin");
        let refresh = may_refresh && r.query_value("refresh") == "1" && same_site;
        let wanted = |want: &str, is: &str| want.is_empty() || want == is;
        list.retain(|c| c.is_active && wanted(&provider, &c.provider) && wanted(&connection, &c.id) && provider_for(c).is_some());
        let reads: Vec<_> = list
            .into_iter()
            .map(|c| {
                let (api, ctx) = (Arc::clone(self), r.ctx.clone().within(READ_TIMEOUT));
                tokio::spawn(async move { api.quota.or_last_good(api.quota_for(&ctx, &c, refresh).await) })
            })
            .collect();
        let mut accounts = Vec::new();
        for read in reads {
            accounts.extend(read.await);
        }
        accounts.sort_by(|a, b| (&a.provider, &a.label).cmp(&(&b.provider, &b.label)));
        w.json(&object! {"accounts": accounts}).await;
    }
}

// ---------- the headers of an answer ----------

/// `time.ParseDuration`, in seconds.
fn duration(text: &str) -> Option<f64> {
    let (sign, mut rest) = match text.strip_prefix('-') {
        Some(rest) => (-1.0, rest),
        None => (1.0, text.strip_prefix('+').unwrap_or(text)),
    };
    if rest == "0" {
        return Some(0.0);
    }
    let mut total = 0.0;
    loop {
        let (number, tail) = rest.split_at(rest.find(|c: char| c != '.' && !c.is_ascii_digit())?);
        let (unit, tail) = tail.split_at(tail.find(|c: char| c == '.' || c.is_ascii_digit()).unwrap_or(tail.len()));
        let seconds = match unit {
            "ns" => 1e-9,
            "us" | "µs" | "μs" => 1e-6,
            "ms" => 1e-3,
            "s" => 1.0,
            "m" => 60.0,
            "h" => 3600.0,
            _ => return None,
        };
        total += number.parse::<f64>().ok()? * seconds;
        if tail.is_empty() {
            return Some(sign * total);
        }
        rest = tail;
    }
}

/// Reads the rate-limit headers that providers send with each answer: the x-ratelimit-{limit,remaining,reset}-* of
/// OpenAI, the x-codex-{primary,secondary}-* of Codex and the x-quota-snapshot-* of Copilot.
pub fn windows_from_headers(headers: &BTreeMap<String, String>) -> Vec<QuotaWindow> {
    let get = |name: String| headers.get(&name).map_or("", String::as_str);
    let number = |text: &str| text.parse::<f64>().ok().filter(|n| n.is_finite());
    let mut out = Vec::new();
    for name in ["primary", "secondary"] {
        let Some(used) = headers.get(&format!("x-codex-{name}-used-percent")) else { continue };
        let minutes = get(format!("x-codex-{name}-window-minutes")).parse().ok().filter(|m| *m > 0);
        let reset = get(format!("x-codex-{name}-reset-at")).parse().ok().filter(|at| *at > 0);
        out.push(QuotaWindow {
            name: minutes.map_or_else(|| name.to_owned(), window_name),
            used_pct: number(used).unwrap_or(0.0),
            reset_at: reset.and_then(|at| Timestamp::from_second(at).ok()).map(rfc3339).unwrap_or_default(),
            ..Default::default()
        });
    }
    for name in ["requests", "tokens"] {
        let (limit, left) = (get(format!("x-ratelimit-limit-{name}")), get(format!("x-ratelimit-remaining-{name}")));
        if limit.is_empty() || left.is_empty() {
            continue;
        }
        let (total, left) = (number(limit).unwrap_or(0.0), number(left).unwrap_or(0.0));
        let used = total - left;
        let wait = duration(get(format!("x-ratelimit-reset-{name}"))).and_then(|s| SignedDuration::try_from_secs_f64(s).ok());
        out.push(QuotaWindow {
            name: name.into(),
            used_pct: if total > 0.0 { 100.0 * used / total } else { -1.0 },
            used: used.to_string(),
            limit: limit.into(),
            reset_at: wait.and_then(|wait| Timestamp::now().checked_add(wait).ok()).map(rfc3339).unwrap_or_default(),
            ..Default::default()
        });
    }
    // A value as ent=500&rem=450&rst=…: rem is a count of what is left of ent, not a percent.
    for (header, value) in headers {
        let Some(name) = header.strip_prefix("x-quota-snapshot-") else { continue };
        let values: HashMap<&str, &str> = value.split('&').filter_map(|part| part.split_once('=')).collect();
        let get = |name: &str| values.get(name).copied().unwrap_or("");
        let mut window = QuotaWindow { name: name.into(), used_pct: -1.0, reset_at: get("rst").into(), ..Default::default() };
        window.unlimited = get("ent") == "-1";
        if let Some(left) = number(get("rem")).filter(|_| !window.unlimited) {
            window.limit = get("ent").into();
            if let Some(total) = number(get("ent")).filter(|n| *n > 0.0) {
                (window.used_pct, window.used) = (100.0 * (total - left) / total, (total - left).to_string());
            }
        }
        out.push(window);
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// The name of a window by its length: 300 minutes is "5h", 10080 is "7d".
pub fn window_name(minutes: i64) -> String {
    match minutes {
        m if m % 1440 == 0 => format!("{}d", m / 1440),
        m if m % 60 == 0 => format!("{}h", m / 60),
        m => format!("{m}m"),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use hyper::header::HeaderMap;
    use serde_json::{Value, json};
    use tokio::sync::Semaphore;

    use super::*;
    use crate::httpapi::ctx::Token;
    use crate::httpapi::oauth::tests::{api, connect, upstream};
    use intact_core::gojson;
    use intact_core::net::set_header;

    /// A Claude usage endpoint: the call n answers with n percent, and waits for `gate` first.
    async fn usage(gate: &Arc<Semaphore>) -> (String, Arc<AtomicUsize>) {
        let (calls, gate) = (Arc::new(AtomicUsize::new(0)), gate.clone());
        let count = calls.clone();
        let url = upstream(move |_| {
            let (n, gate) = (count.fetch_add(1, Ordering::SeqCst) + 1, gate.clone());
            async move {
                gate.acquire().await.unwrap().forget();
                (200, json!({"five_hour": {"utilization": n}}).to_string())
            }
        });
        (url.await, calls)
    }

    async fn until(done: impl Fn() -> bool) {
        while !done() {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }

    /// Makes the cached quota older than its limit.
    fn age(api: &Api, id: &str) {
        api.quota.0.lock().current.get_mut(id).unwrap().fetched_at = rfc3339(Timestamp::now() - TTL * 2);
    }

    fn pct(quota: &AccountQuota) -> f64 {
        quota.windows.first().map_or(-1.0, |w| w.used_pct)
    }

    async fn listed(api: &Arc<Api>, query: &str, refresh: bool) -> Value {
        let mut r = Req::internal(Ctx::default(), "/quota", "");
        r.query = query.into();
        let mut w = Writer::memory();
        if refresh {
            api.quota_page(&mut r, &mut w).await
        } else {
            api.quota_api(&mut r, &mut w).await
        }
        gojson::parse(w.body()).unwrap()["accounts"].clone()
    }

    #[tokio::test(flavor = "current_thread")]
    async fn callers_share_one_read_and_then_the_cache() {
        let gate = Arc::new(Semaphore::new(0));
        let (url, calls) = usage(&gate).await;
        let api = api(&[("claude", &url)]).await;
        let c = connect(&api, "claude", "k").await;
        let gone = Token::default();
        let tasks: Vec<_> = (0..20)
            .map(|i| {
                let ctx = if i == 0 { Ctx::default().with_token(gone.clone()) } else { Ctx::default() };
                let (api, c) = (api.clone(), c.clone());
                tokio::spawn(async move { api.quota_for(&ctx, &c, false).await })
            })
            .collect();
        until(|| calls.load(Ordering::SeqCst) > 0).await;
        // The caller that started the read goes away, and the read goes on.
        gone.cancel();
        tokio::time::sleep(Duration::from_millis(20)).await;
        gate.add_permits(1);
        for (i, task) in tasks.into_iter().enumerate() {
            let quota = task.await.unwrap();
            assert_eq!((quota.error.as_str(), pct(&quota)), if i == 0 { (CANCELED, -1.0) } else { ("", 1.0) });
        }
        assert_eq!(pct(&api.quota_for(&Ctx::default(), &c, false).await), 1.0);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(api.quota.0.lock().flights.is_empty());
        gate.add_permits(9);
        assert_eq!(pct(&api.quota_for(&Ctx::default(), &c, true).await), 2.0);
        age(&api, &c.id);
        assert_eq!(pct(&api.quota_for(&Ctx::default(), &c, false).await), 3.0);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_read_that_ends_after_a_newer_one_is_not_stored() {
        let gates = [Arc::new(Semaphore::new(0)), Arc::new(Semaphore::new(1))];
        let calls = Arc::new(AtomicUsize::new(0));
        let (count, waits) = (calls.clone(), gates.clone());
        let url = upstream(move |_| {
            let n = count.fetch_add(1, Ordering::SeqCst);
            let gate = waits[n.min(1)].clone();
            async move {
                gate.acquire().await.unwrap().forget();
                (200, json!({"five_hour": {"utilization": n + 1}}).to_string())
            }
        })
        .await;
        let api = api(&[("claude", &url)]).await;
        let c = connect(&api, "claude", "k").await;
        let slow = tokio::spawn({
            let (api, c) = (api.clone(), c.clone());
            async move { api.fresh_quota(&Ctx::default(), &c).await.unwrap() }
        });
        until(|| calls.load(Ordering::SeqCst) == 1).await;
        assert_eq!(pct(&api.quota_for(&Ctx::default(), &c, true).await), 2.0);
        gates[0].add_permits(1);
        assert_eq!(pct(&slow.await.unwrap()), 1.0);
        assert_eq!(pct(&api.quota.cached(&c.id).unwrap()), 2.0);

        // The same for a read that runs while the quota is forgotten.
        gates[0].add_permits(1);
        let running = tokio::spawn({
            let (api, c) = (api.clone(), c.clone());
            async move { api.quota_for(&Ctx::default(), &c, true).await }
        });
        until(|| calls.load(Ordering::SeqCst) == 3).await;
        api.quota.invalidate(&c.id);
        gates[1].add_permits(1);
        assert_eq!(pct(&running.await.unwrap()), 3.0);
        assert!(api.quota.cached(&c.id).is_none());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_429_stops_the_reads_and_the_list_shows_the_last_good_one() {
        let calls = Arc::new(AtomicUsize::new(0));
        let count = calls.clone();
        let url = upstream(move |_| {
            let first = count.fetch_add(1, Ordering::SeqCst) == 0;
            async move { if first { (200, r#"{"five_hour":{"utilization":40}}"#.into()) } else { (429, "busy".into()) } }
        })
        .await;
        let api = api(&[("claude", &url)]).await;
        let c = connect(&api, "claude", "k").await;
        let good = listed(&api, "", false).await[0].clone();
        assert_eq!((&good["source"], &good["windows"][0]["usedPct"]), (&json!("api"), &json!(40)));
        for refresh in [false, true, false] {
            age(&api, &c.id);
            let quota = api.quota_for(&Ctx::default(), &c, refresh).await;
            assert_eq!((quota.error.as_str(), quota.windows.len(), calls.load(Ordering::SeqCst)), ("429: busy", 0, 2));
        }
        // It keeps the time of the good read.
        api.quota.0.lock().last_good.get_mut(&c.id).unwrap().fetched_at = "2026-09-23T00:00:00Z".into();
        let stale = listed(&api, "refresh=1", true).await[0].clone();
        assert_eq!((&stale["source"], &stale["error"], &stale["windows"]), (&json!("stale"), &json!("429: busy"), &good["windows"]));
        assert_eq!(stale["fetchedAt"], "2026-09-23T00:00:00Z");
        // After the pause the next read goes out again.
        api.quota.0.lock().current.get_mut(&c.id).unwrap().retry_until = Some(Instant::now());
        api.quota_for(&Ctx::default(), &c, false).await;
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        let error = |status, seconds| ReadError { status, retry_after: Duration::from_secs(seconds), ..Default::default() };
        for (status, seconds, want) in [(429, 900, Some(900)), (429, 99999, Some(1800)), (429, 0, Some(300)), (500, 900, None)] {
            assert_eq!(backoff(&error(status, seconds)), want.map(Duration::from_secs), "{status} {seconds}");
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn an_account_without_a_quota_endpoint_shows_its_last_headers() {
        let api = api(&[]).await;
        let c = connect(&api, "mistral", "k").await;
        let quota = api.quota_for(&Ctx::default(), &c, true).await;
        let empty = format!(
            r#"{{"connectionId":"{}","provider":"mistral","label":"P","source":"","windows":[],"resets":[],"fetchedAt":"{}"}}"#,
            c.id, quota.fetched_at
        );
        assert_eq!(gojson::marshal_string(&quota), empty);
        assert_eq!(api.fresh_quota(&Ctx::default(), &c).await.unwrap_err().to_string(), "no quota fetcher for provider \"mistral\"");
        for (name, value, windows) in [("retry-after", "5", 0), ("x-codex-primary-used-percent", "12.5", 1)] {
            let mut headers = HeaderMap::new();
            set_header(&mut headers, name, value);
            api.rate.capture(&c.id, &headers);
            let quota = api.quota_for(&Ctx::default(), &c, true).await;
            assert_eq!((quota.source, quota.windows.len()), ("headers", windows));
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn the_list_is_filtered_and_only_the_dashboard_refreshes() {
        let gate = Arc::new(Semaphore::new(100));
        let (url, calls) = usage(&gate).await;
        let api = api(&[("claude", &url), ("codex", &url)]).await;
        let (codex, claude) = (connect(&api, "codex", "k").await, connect(&api, "claude", "k").await);
        connect(&api, "nobody", "k").await;
        let ids = |list: Value| list.as_array().unwrap().iter().map(|a| gojson::text(&a["connectionId"]).to_owned()).collect::<Vec<_>>();
        assert_eq!(ids(listed(&api, "", false).await), [claude.id.clone(), codex.id.clone()]);
        assert_eq!(ids(listed(&api, "provider=codex", false).await), std::slice::from_ref(&codex.id));
        assert_eq!(ids(listed(&api, &format!("connection={}", claude.id), false).await), std::slice::from_ref(&claude.id));
        assert_eq!(listed(&api, "connection=unknown", false).await, json!([]));
        let read = calls.load(Ordering::SeqCst);
        listed(&api, "refresh=1", false).await;
        assert_eq!(calls.load(Ordering::SeqCst), read);
        listed(&api, "refresh=1&provider=claude", true).await;
        assert_eq!(calls.load(Ordering::SeqCst), read + 1);
    }

    #[test]
    fn headers_become_windows() {
        let read = |pairs: &[(&str, &str)]| windows_from_headers(&pairs.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect());
        let window = |name: &str, used_pct, used: &str, limit: &str, reset_at: &str, unlimited| {
            let [name, used, limit, reset_at] = [name, used, limit, reset_at].map(String::from);
            QuotaWindow { name, used_pct, used, limit, reset_at, unlimited }
        };
        assert_eq!(
            read(&[
                ("x-codex-primary-used-percent", "12.5"),
                ("x-codex-primary-window-minutes", "300"),
                ("x-codex-primary-reset-at", "1793512926"),
                ("x-codex-secondary-used-percent", "bad"),
                ("x-codex-secondary-window-minutes", "0"),
                ("x-ratelimit-limit-tokens", "6000"),
                ("x-ratelimit-remaining-tokens", "4500"),
                ("x-ratelimit-reset-tokens", "tomorrow"),
                ("x-ratelimit-limit-requests", "0"),
                ("x-ratelimit-remaining-requests", "0"),
                ("x-ratelimit-limit-other", "9"),
                ("x-quota-snapshot-chat", "ent=-1&rem=0&rst=2026-11-01"),
                ("x-quota-snapshot-premium", "ent=500&rem=450.5&ov=0"),
                ("x-quota-snapshot-z", "rem=x"),
            ]),
            [
                window("5h", 12.5, "", "", "2026-11-01T06:02:06Z", false),
                window("chat", -1.0, "", "", "2026-11-01", true),
                window("premium", 9.9, "49.5", "500", "", false),
                window("requests", -1.0, "0", "0", "", false),
                window("secondary", 0.0, "", "", "", false),
                window("tokens", 25.0, "1500", "6000", "", false),
                window("z", -1.0, "", "", "", false),
            ]
        );
        let reset =
            &read(&[("x-ratelimit-limit-tokens", "1"), ("x-ratelimit-remaining-tokens", "1"), ("x-ratelimit-reset-tokens", "2m30s")])[0]
                .reset_at;
        let wait = parse_rfc3339(reset).unwrap().duration_since(Timestamp::now()).as_secs();
        assert!((148..=150).contains(&wait), "{reset}");
    }

    #[test]
    fn durations_and_window_names_are_the_ones_of_go() {
        for (text, want) in [
            ("2m59.5s", Some(179.5)),
            ("1h2m3s4ms", Some(3723.004)),
            ("-1.5h", Some(-5400.0)),
            ("+.5s", Some(0.5)),
            ("0", Some(0.0)),
            ("500us", Some(0.0005)),
            ("", None),
            ("5", None),
            ("s", None),
            (".s", None),
            ("1d", None),
            ("1.2.3s", None),
            ("1s ", None),
            ("-", None),
        ] {
            assert_eq!(duration(text), want, "{text}");
        }
        for (minutes, want) in [(300, "5h"), (10080, "7d"), (90, "90m"), (0, "0d")] {
            assert_eq!(window_name(minutes), want);
        }
    }
}
