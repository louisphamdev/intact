//! The local API and the dashboard.

mod accounts;
mod affinity;
mod antigravity;
mod auth;
mod autotest;
mod cachetrace;
mod catalog;
mod compact;
mod compaction;
mod compaction_trigger;
mod compaction_validation;
mod contentguard;
mod contractreview;
mod contracts;
mod copilot;
mod ctx;
mod dashboard_api;
mod drift;
mod driftreview;
mod echo;
mod errbisect;
mod errlog;
mod errors;
mod errreview;
mod failover;
mod filters;
#[cfg(test)]
mod flow_tests;
mod http;
mod judge_adapter;
mod keylimit;
mod keys;
mod login;
mod loginguard;
mod mcp;
mod modelinfo;
mod models;
mod notify;
mod oauth;
mod principal;
mod profiles;
mod provdefs;
mod proxy;
mod quota;
mod quota_providers;
mod quota_resets;
mod ranking;
mod ratelimit;
mod rotation;
mod router;
mod routes;
mod serve;
mod shapes;
mod timezone;
mod typesafe;
mod v1;
mod variants;
mod web;
mod websearch;

use std::collections::HashMap;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use self::http::{Req, Writer};
use self::router::Found;
use self::routes::ROUTES;
use intact_contract::{CaptureManager, Consumer, JudgeManager, drift::Observer};
use intact_core::log;
use intact_core::util::random_hex;
use intact_parts::auth as sign_in;
use intact_store::Store;
use intact_translate::{ANTHROPIC, OPENAI};

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Everything that the handlers share. Each state lives in the module that uses it.
pub struct Api {
    store: Store,
    /// Redirects a provider to a test server. Empty in production.
    base_override: HashMap<String, String>,
    /// The gate of the server. `None` means no gate, for a loopback use.
    auth: Option<sign_in::Config>,
    /// The sign-in guard of the dashboard, against a brute force of the TOTP code.
    login: loginguard::LoginGuard,
    key_lim: keylimit::KeyLimiter,

    cursors: rotation::Cursors,
    sessions: affinity::Affinity,
    cat: catalog::Catalog,
    filters: filters::FilterCache,
    /// The exchanged Copilot tokens.
    copilot: copilot::CopilotCache,
    /// The Gemini thought signatures by function call id.
    sigs: Arc<antigravity::SigStore>,
    rate: ratelimit::RateHeaders,

    /// One token refresh at a time per connection.
    refresh: oauth::RefreshLocks,
    /// One sign-in looks for the Antigravity client secret at a time.
    ag_secret: tokio::sync::Mutex<()>,
    quota: quota::QuotaCache,
    /// Bounds the quota reads that a 429 forces.
    quota_recheck: errlog::RecheckGate,
    /// One manual quota reset at a time per connection.
    claim_locks: oauth::RefreshLocks,
    claims: quota_resets::ClaimTables,

    auto: autotest::AutoState,
    arena: ranking::ArenaState,
    web: websearch::WebState,
    notes: notify::Notifier,

    drift: Arc<Observer>,
    review: driftreview::ReviewState,
    err_review: driftreview::ReviewState,
    captures: Arc<CaptureManager>,
    consumer: Arc<Consumer>,
}

impl Api {
    /// Loads what the handlers need and starts the jobs that run on a clock.
    pub async fn start(store: Store, base_override: HashMap<String, String>, auth: Option<sign_in::Config>) -> Arc<Self> {
        let key = store.run(|db| db.get_contract_key()).await.unwrap_or_default();
        let captures = CaptureManager::new(store.clone(), key);
        let judge = judge_adapter::ContractJudge::default();
        let alert = |model: &str, tool: &str, text: &str| log!("contract change alert: model={model} tool={tool} {text}");
        let consumer = Consumer::new(&captures, Some(JudgeManager::new(store.clone(), Box::new(judge.clone()))), Box::new(alert));
        // The judge has no api yet, so what this finds waits for the consumer.
        if let Err(err) = consumer.startup_recovery().await {
            log!("contracts: startup recovery: {err}");
        }
        let api = Arc::new(Self {
            base_override,
            auth,
            login: Default::default(),
            key_lim: Default::default(),
            cursors: Default::default(),
            sessions: Default::default(),
            cat: Default::default(),
            filters: Default::default(),
            copilot: Default::default(),
            sigs: Default::default(),
            rate: Default::default(),
            refresh: Default::default(),
            ag_secret: Default::default(),
            quota: Default::default(),
            quota_recheck: Default::default(),
            claim_locks: Default::default(),
            claims: Default::default(),
            auto: Default::default(),
            arena: Default::default(),
            web: Default::default(),
            notes: Default::default(),
            drift: Observer::new(store.clone()).await,
            review: Default::default(),
            err_review: Default::default(),
            captures,
            consumer,
            store,
        });
        judge.connect(&api);
        api.consumer.start();
        api.load_defs().await;
        api.migrate_custom_endpoints().await;
        api.load_arena().await;
        tokio::spawn(api.clone().auto_test_loop());
        tokio::spawn(api.clone().arena_loop());
        tokio::spawn(api.clone().review_loop());
        tokio::spawn(api.clone().error_review_loop());
        tokio::spawn(api.clone().contract_prune_loop());
        tokio::spawn(api.clone().error_prune_loop());
        api
    }

    /// Answers one request. `raw_path` is the path as it was sent, with its escapes.
    pub async fn handle(self: &Arc<Self>, raw_path: &str, r: &mut Req, w: &mut Writer) {
        // A bind address cannot stop two attacks: DNS rebinding against an open server, and a write from another
        // site that the operator has open. Framing is refused too.
        w.set("Content-Security-Policy", "frame-ancestors 'none'");
        w.set("X-Frame-Options", "DENY");
        w.set("X-Content-Type-Options", "nosniff");
        if self.auth.is_none() && !auth::loopback_host(&r.host) {
            return w.error(403, "this server has no authentication, so it answers a loopback Host only").await;
        }
        if auth::cross_site_write(r) {
            return w.error(403, "cross-site request refused").await;
        }
        let path = router::collapse_v1(raw_path);
        r.path = router::decode(path);
        let (route, vars) = match router::find(ROUTES, |route| route.pattern, &r.method, path) {
            Found::Route(route, vars) => (route, vars),
            Found::Redirect(mut to) => {
                if !r.query.is_empty() {
                    to = format!("{to}?{}", r.query);
                }
                return w.redirect(&r.method, 307, &to).await;
            }
            Found::Methods(allowed) => {
                w.set("Allow", &allowed);
                return w.plain_error(405, "Method Not Allowed").await;
            }
            Found::Nothing => return w.plain_error(404, "404 page not found").await,
        };
        r.vars = vars;
        if r.path.starts_with("/v1/") {
            w.shape = if r.path == "/v1/messages" || r.path.starts_with("/v1/messages/") { ANTHROPIC } else { OPENAI };
            // The id of the upstream replaces it when the answer is relayed, so a provider ticket can still quote it.
            let id = format!("req_{}", random_hex::<12>());
            for name in proxy::REQUEST_ID_HEADERS {
                w.set(name, &id);
            }
            if r.method == hyper::Method::OPTIONS {
                return w.error(405, "CORS preflight is not served: call /v1 from a server, not a browser").await;
            }
        }
        if !self.admit(route.gate, r, w).await {
            return;
        }
        let start = Instant::now();
        (route.handler)(self, r, w).await;
        if route.pattern == V1 {
            note_slow_headers(r, w, start);
        }
    }
}

const V1: &str = "/v1/{path...}";

/// How long a /v1 caller may wait for the headers of its answer before the call is logged. Claude Code gives up after
/// 3 minutes without headers, and the error log skips a call whose client went away, so without this line such a hang
/// leaves no trace at all.
pub const SLOW_HEADERS: Duration = Duration::from_secs(15);

fn note_slow_headers(r: &Req, w: &Writer, start: Instant) {
    let ms = |d: Duration| Duration::from_millis(d.as_millis() as u64);
    let (total, gone) = (start.elapsed(), r.ctx.err().is_some());
    let call = format!("v1 slow: {} {} client={}", r.method, r.path, r.ctx.principal.client());
    match w.header_at {
        None if gone || total >= SLOW_HEADERS => log!("{call} no headers after {:?} (client gone={gone})", ms(total)),
        // An error header can still be written after the caller left, so a caller that gave up is always logged.
        Some(at) if gone || at - start >= SLOW_HEADERS => {
            log!("{call} headers after {:?} status={} total={:?} (client gone={gone})", ms(at - start), w.status(), ms(total));
        }
        _ => {}
    }
}

/// `d.Milliseconds()`.
pub fn millis(d: Duration) -> i64 {
    d.as_millis() as i64
}
