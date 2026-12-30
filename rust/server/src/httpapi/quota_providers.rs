//! How the quota of an account is read from each provider: the calls, and the readers of their answers.

use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use hyper::Method;
use hyper::header::HeaderMap;
use jiff::Timestamp;
use jiff::civil::DateTime;
use jiff::tz::TimeZone;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};

use super::Api;
use super::catalog::provider_for;
use super::ctx::Ctx;
use super::proxy::chatgpt_account_id;
use super::quota::{AccountQuota, QuotaWindow, window_name, windows_from_headers};
use super::quota_resets::{claude_reset_rows, codex_reset_rows};
use intact_core::gojson::{self, null_is_zero, text};
use intact_core::net::{self, Call, DEADLINE};
use intact_core::util::{first_non_empty, head, quote, rfc3339};
use intact_parts::provider::{self, Provider};
use intact_store::{Connection, parse_rfc3339};

pub const CODEX_API: &str = "https://chatgpt.com";
pub const CLAUDE_API: &str = "https://api.anthropic.com";
const COPILOT_USER_URL: &str = "https://api.github.com/copilot_internal/user";
const OPENROUTER_KEY_URL: &str = "https://openrouter.ai/api/v1/key";
const GROQ_API: &str = "https://api.groq.com/openai/v1";
const ANTIGRAVITY_API: &str = "https://daily-cloudcode-pa.googleapis.com";
const OPENCODE_GO_USAGE_URL: &str = "https://opencode.ai/zen/go/v1/usage";
const VERCEL_CREDITS_URL: &str = "https://ai-gateway.vercel.sh/v1/credits";

const MAX_ANSWER: usize = 4 << 20;

// ---------- the call ----------

/// Why a provider gave no quota.
#[derive(Debug, Default)]
pub struct ReadError {
    /// 0 when the provider did not answer, or not with what was asked for.
    pub status: u16,
    pub retry_after: Duration,
    pub message: String,
}

impl fmt::Display for ReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.status != 0 {
            write!(f, "{}: ", self.status)?;
        }
        f.write_str(&self.message)
    }
}

impl From<String> for ReadError {
    fn from(message: String) -> Self {
        Self { message, ..Self::default() }
    }
}

/// `http.ParseTime`.
fn http_date(text: &str) -> Option<Timestamp> {
    let formats = ["%a, %d %b %Y %H:%M:%S GMT", "%A, %d-%b-%y %H:%M:%S GMT", "%a %b %e %H:%M:%S %Y"];
    let date = formats.iter().find_map(|format| DateTime::strptime(format, text).ok())?;
    TimeZone::UTC.to_timestamp(date).ok()
}

/// Reads Retry-After as seconds or as a date. 0 when absent or in the past.
fn retry_after(headers: &HeaderMap) -> Duration {
    let value = net::header(headers, "Retry-After");
    let value = value.trim();
    match value.parse() {
        Ok(seconds) => Duration::from_secs(seconds),
        Err(_) => http_date(value).and_then(|at| at.duration_since(Timestamp::now()).try_into().ok()).unwrap_or_default(),
    }
}

/// Sends one call and reads its answer. A status from 300 on is an error.
async fn fetch(ctx: &Ctx, call: Call) -> Result<(HeaderMap, Vec<u8>), ReadError> {
    let late = format!("{} {}: {DEADLINE}", if call.method == Method::GET { "Get" } else { "Post" }, quote(&call.url));
    // A refresh of the token before this call may have used up the time.
    let sent = match ctx.err() {
        Some(over) => Err(over.to_owned()),
        None => ctx.run(call.header("Accept", "application/json").send()).await,
    };
    let mut answer = sent.map_err(|err| if err == DEADLINE { late } else { err })?;
    let mut raw = Vec::new();
    // What came before a broken end can still be whole JSON.
    while raw.len() < MAX_ANSWER
        && let Ok(Some(chunk)) = ctx.run(answer.chunk()).await
    {
        raw.extend_from_slice(&chunk);
    }
    raw.truncate(MAX_ANSWER);
    if answer.status >= 300 {
        let message = head(String::from_utf8_lossy(&raw).trim(), 200).to_owned();
        return Err(ReadError { status: answer.status, retry_after: retry_after(&answer.headers), message });
    }
    Ok((answer.headers, raw))
}

async fn fetch_json<T: DeserializeOwned + Default>(ctx: &Ctx, call: Call) -> Result<T, ReadError> {
    let (_, raw) = fetch(ctx, call).await?;
    let answer: Option<T> = gojson::parse_first(&raw).map_err(|err| format!("unreadable answer: {err}"))?;
    Ok(answer.unwrap_or_default())
}

/// The same for an answer that must be a JSON object. Its numbers keep their text.
pub async fn fetch_object(ctx: &Ctx, call: Call) -> Result<Value, ReadError> {
    fetch_json::<Map<String, Value>>(ctx, call).await.map(Value::Object)
}

/// The headers of a Claude account, as the interactive Claude Code sends them: only that client is offered resets.
pub fn as_claude(mut call: Call, token: &str) -> Call {
    call = call.bearer(token).header("Anthropic-Beta", "oauth-2025-04-20").header("Anthropic-Version", "2023-06-01");
    for (name, value) in provider::lookup("claude").unwrap_or_default().identity {
        call = call.header(&name, &value);
    }
    call.header("User-Agent", provider::CLAUDE_INTERACTIVE_USER_AGENT)
}

pub fn as_codex(call: Call, token: &str) -> Call {
    let account = chatgpt_account_id(token);
    let call = call.bearer(token);
    if account.is_empty() { call } else { call.header("ChatGPT-Account-ID", &account) }
}

// ---------- values ----------

fn number(text: &str) -> Option<f64> {
    text.parse().ok().filter(|n: &f64| n.is_finite())
}

/// A number, also one that is given as a text.
pub fn jnum(v: &Value) -> Option<f64> {
    match v {
        Value::String(text) => number(text),
        _ => v.as_f64(),
    }
}

fn object(v: &Value) -> Option<&Value> {
    v.is_object().then_some(v)
}

fn list(v: &Value) -> &[Value] {
    v.as_array().map_or(&[], Vec::as_slice)
}

fn members(v: &Value) -> impl Iterator<Item = (&String, &Value)> {
    v.as_object().into_iter().flatten()
}

fn is_true(v: &Value) -> bool {
    *v == true
}

/// A reset as RFC 3339, from such a text or from seconds or milliseconds since 1970. "" for anything else.
fn reset_time(v: &Value) -> String {
    if parse_rfc3339(text(v)).is_some() {
        return text(v).to_owned();
    }
    let at = match jnum(v) {
        Some(n) if n > 1e12 => Timestamp::from_millisecond(n as i64),
        Some(n) if n > 0.0 => Timestamp::from_second(n as i64),
        _ => return String::new(),
    };
    at.map(rfc3339).unwrap_or_default()
}

fn clamp_pct(pct: f64) -> f64 {
    pct.clamp(0.0, 100.0)
}

/// A window of which `left` remains of `total`.
fn pool(name: &str, total: f64, left: f64, reset_at: String) -> QuotaWindow {
    let used = total - left;
    let (used_pct, used, limit) = (clamp_pct(100.0 * used / total), used.to_string(), total.to_string());
    QuotaWindow { name: name.into(), used_pct, used, limit, reset_at, unlimited: false }
}

/// A used or limit value, given as text or as a number.
fn quota_text(v: &Value) -> String {
    match v {
        Value::String(text) => text.clone(),
        Value::Number(n) => n.to_string(),
        _ => String::new(),
    }
}

// ---------- the readers ----------

/// Who reads the quota of an account.
pub enum Reader {
    Codex,
    Claude,
    Copilot,
    Antigravity,
    Groq,
    OpenRouter,
    OpenCodeGo,
    Vercel,
    /// The quotaUrl of a declared provider.
    Declared(Box<Provider>),
}

impl Reader {
    pub fn of(connection: &Connection) -> Option<Self> {
        Some(match provider::base(&connection.provider).as_str() {
            "codex" => Self::Codex,
            "claude" => Self::Claude,
            "github" => Self::Copilot,
            "antigravity" => Self::Antigravity,
            "groq" => Self::Groq,
            "openrouter" => Self::OpenRouter,
            "opencode-go" => Self::OpenCodeGo,
            "vercel" => Self::Vercel,
            _ => Self::Declared(provider_for(connection).filter(|p| !p.quota_url.is_empty())?.into()),
        })
    }
}

impl Api {
    /// Asks the provider of an account for its quota. The caller fills in whose quota it is.
    pub async fn ask_quota(self: &Arc<Self>, reader: Reader, ctx: &Ctx, c: &Connection, token: &str) -> Result<AccountQuota, ReadError> {
        match reader {
            Reader::Codex => self.ask_codex(ctx, token).await,
            Reader::Claude => {
                let base = self.overridden("claude").unwrap_or_else(|| CLAUDE_API.into());
                let call = Call::get(format!("{base}/api/oauth/usage?at_wall=1&skip_spend=1"));
                Ok(claude_quota(&fetch_object(ctx, as_claude(call, token)).await?, Timestamp::now()))
            }
            Reader::Copilot => {
                let call = Call::get(COPILOT_USER_URL)
                    .header("Authorization", &format!("token {token}"))
                    .header("X-Github-Api-Version", "2022-11-28")
                    .header("User-Agent", &format!("GitHubCopilotChat/{}", provider::COPILOT_CHAT_VERSION))
                    .header("Editor-Version", &format!("vscode/{}", provider::COPILOT_VSCODE_VERSION))
                    .header("Editor-Plugin-Version", &format!("copilot-chat/{}", provider::COPILOT_CHAT_VERSION));
                Ok(copilot_quota(&fetch_object(ctx, call).await?))
            }
            Reader::Antigravity => self.ask_antigravity(ctx, c, token).await,
            // Groq has no quota endpoint: a cheap call brings the limits in its headers.
            Reader::Groq => {
                let base = self.overridden("groq").unwrap_or_else(|| GROQ_API.into());
                let (headers, _) = fetch(ctx, Call::get(format!("{base}/models")).bearer(token)).await?;
                let headers = headers.keys().map(|k| (k.as_str().to_owned(), net::header(&headers, k.as_str()))).collect();
                Ok(AccountQuota { windows: windows_from_headers(&headers), ..Default::default() })
            }
            Reader::OpenRouter => Ok(openrouter_quota(&fetch_json(ctx, Call::get(OPENROUTER_KEY_URL).bearer(token)).await?)),
            Reader::OpenCodeGo => {
                let call = Call::get(OPENCODE_GO_USAGE_URL)
                    .bearer(token)
                    .header("User-Agent", "opencode/latest/2.3.0/cli")
                    .header("x-opencode-session", "ses_0123456789abcdef0123456789");
                Ok(opencode_go_quota(&fetch_json(ctx, call).await?))
            }
            Reader::Vercel => Ok(vercel_quota(&fetch_object(ctx, Call::get(VERCEL_CREDITS_URL).bearer(token)).await?)),
            Reader::Declared(p) => self.ask_declared(ctx, &p, c, token).await,
        }
    }

    async fn ask_codex(&self, ctx: &Ctx, token: &str) -> Result<AccountQuota, ReadError> {
        let base = self.overridden("codex").unwrap_or_else(|| CODEX_API.into());
        let usage = fetch_object(ctx, as_codex(Call::get(format!("{base}/backend-api/wham/usage")), token)).await?;
        let mut quota = codex_quota(&usage);
        if jnum(&usage["rate_limit_reset_credits"]["available_count"]).is_some_and(|n| n > 0.0) {
            let call = Call::get(format!("{base}/backend-api/wham/rate-limit-reset-credits"));
            match fetch_object(ctx, as_codex(call, token)).await {
                Ok(credits) => {
                    let rolling: Vec<_> = quota.windows.iter().map(|w| w.name.as_str()).filter(|name| !name.contains(' ')).collect();
                    quota.resets = codex_reset_rows(&credits, Timestamp::now(), &rolling);
                }
                Err(err) => quota.resets_error = err.to_string(),
            }
        }
        Ok(quota)
    }

    /// Reads the weekly buckets, and the share of each model.
    async fn ask_antigravity(self: &Arc<Self>, ctx: &Ctx, c: &Connection, token: &str) -> Result<AccountQuota, ReadError> {
        let project = json!({"project": self.antigravity_project(ctx, c, token).await?});
        let base = self.overridden("antigravity").unwrap_or_else(|| ANTIGRAVITY_API.into());
        let ask = |method: &str| {
            let call = Call::post_json(format!("{base}/v1internal:{method}"), &project).bearer(token);
            fetch_object(ctx, call.header("User-Agent", provider::ANTIGRAVITY_USER_AGENT))
        };
        let mut windows = antigravity_buckets(&ask("retrieveUserQuotaSummary").await.unwrap_or_default());
        match ask("fetchAvailableModels").await {
            Ok(answer) => windows.extend(antigravity_models(&answer)),
            Err(err) if windows.is_empty() => return Err(err),
            Err(_) => {}
        }
        Ok(AccountQuota { windows, ..Default::default() })
    }

    async fn ask_declared(&self, ctx: &Ctx, p: &Provider, c: &Connection, token: &str) -> Result<AccountQuota, ReadError> {
        let secret = self.exchanged(ctx, p, &c.id, token.to_owned()).await?;
        let mut url = p.quota_url.clone();
        if url.contains("{accountId}") {
            let account = c
                .meta
                .get("accountId")
                .filter(|id| !id.is_empty())
                .ok_or_else(|| "the account has no account id for quotaUrl".to_owned())?;
            url = url.replace("{accountId}", &path_escape(account));
        }
        let mut call = Call::get(url);
        for (name, value) in p.defaults.iter().chain(&p.identity) {
            call = call.header(name, value);
        }
        if !p.auth_header.is_empty() {
            call = call.header(&p.auth_header, &format!("{}{secret}", p.auth_prefix));
        }
        Ok(declared_quota(fetch_json(ctx, call).await?))
    }
}

/// `url.PathEscape`.
fn path_escape(text: &str) -> String {
    let keep = |b: u8| b.is_ascii_alphanumeric() || b"-_.~$&+:=@".contains(&b);
    text.bytes().map(|b| if keep(b) { char::from(b).to_string() } else { format!("%{b:02X}") }).collect()
}

/// The windows of the ChatGPT plan of a Codex account.
fn codex_quota(usage: &Value) -> AccountQuota {
    let mut windows = Vec::new();
    let mut add = |prefix: &str, limits: &Value| {
        let limits = object(&limits["rate_limit"]).unwrap_or(limits);
        for (key, short_key, name) in [("primary_window", "primary", "session"), ("secondary_window", "secondary", "weekly")] {
            let Some(w) = object(&limits[key]).or_else(|| object(&limits[short_key])) else { continue };
            let used = jnum(&w["used_percent"]).or_else(|| jnum(&w["percent_used"])).unwrap_or(0.0);
            let seconds = jnum(&w["limit_window_seconds"]).filter(|s| *s > 0.0);
            let name = seconds.map_or_else(|| name.to_owned(), |s| window_name((s / 60.0) as i64));
            let name = if prefix.is_empty() { name } else { format!("{prefix} {name}") };
            let reset_at = first_non_empty(&[&reset_time(&w["reset_at"]), &reset_time(&w["resets_at"])]).to_owned();
            windows.push(QuotaWindow { name, used_pct: clamp_pct(used), reset_at, ..Default::default() });
        }
    };
    let plan = [&usage["rate_limit"], &usage["rate_limits"], &usage["rate_limits_by_limit_id"]["codex"]];
    if let Some(limits) = plan.into_iter().find_map(object) {
        add("", limits);
    }
    if let Some(limits) = object(&usage["code_review_rate_limit"]) {
        add("review", limits);
    }
    for limits in list(&usage["additional_rate_limits"]) {
        let name = first_non_empty(&[text(&limits["limit_name"]), text(&limits["metered_feature"])]);
        if !name.is_empty() {
            add(name, limits);
        }
    }
    AccountQuota { plan: text(&usage["plan_type"]).into(), windows, ..Default::default() }
}

/// The 5-hour and the weekly use of a Claude plan, and the resets that it offers.
fn claude_quota(usage: &Value, now: Timestamp) -> AccountQuota {
    let weekly = members(usage).filter_map(|(key, w)| Some((format!("7d {}", key.strip_prefix("seven_day_")?), w)));
    let all = [("5h".to_owned(), &usage["five_hour"]), ("7d".to_owned(), &usage["seven_day"])].into_iter().chain(weekly);
    let windows = all.filter_map(|(name, w)| {
        let used_pct = clamp_pct(jnum(&w["utilization"])?);
        Some(QuotaWindow { name, used_pct, reset_at: reset_time(&w["resets_at"]), ..Default::default() })
    });
    AccountQuota {
        windows: windows.collect(),
        has_juniper_tide: usage["juniper_tide"].is_object(),
        has_cedar_ember: usage["cedar_ember"].is_object(),
        resets: claude_reset_rows(usage, now),
        ..Default::default()
    }
}

/// The monthly pools of a Copilot plan.
fn copilot_quota(user: &Value) -> AccountQuota {
    let mut plan = text(&user["copilot_plan"]);
    let windows = if let Some(snapshots) = object(&user["quota_snapshots"]) {
        let reset_at = first_non_empty(&[&reset_time(&user["quota_reset_date"]), text(&user["quota_reset_date"])]).to_owned();
        let window = |(name, s): (&String, &Value)| {
            let open = QuotaWindow { name: name.clone(), used_pct: -1.0, reset_at: reset_at.clone(), ..Default::default() };
            if is_true(&s["unlimited"]) {
                QuotaWindow { unlimited: true, ..open }
            } else if let Some(total) = jnum(&s["entitlement"]).filter(|n| *n > 0.0) {
                pool(name, total, jnum(&s["remaining"]).unwrap_or(0.0), open.reset_at)
            } else {
                let used_pct = jnum(&s["percent_remaining"]).map_or(-1.0, |left| clamp_pct(100.0 - left));
                QuotaWindow { used_pct, ..open }
            }
        };
        members(snapshots).map(window).collect()
    } else {
        plan = first_non_empty(&[plan, text(&user["access_type_sku"])]);
        let reset_at = reset_time(&user["limited_user_reset_date"]);
        let window = |name| {
            let total = jnum(&user["monthly_quotas"][name]).filter(|n| *n > 0.0)?;
            // limited_user_quotas holds what is left of the pool of the month.
            Some(pool(name, total, jnum(&user["limited_user_quotas"][name]).unwrap_or(0.0), reset_at.clone()))
        };
        ["chat", "completions"].into_iter().filter_map(window).collect()
    };
    AccountQuota { plan: plan.into(), windows, ..Default::default() }
}

fn antigravity_buckets(summary: &Value) -> Vec<QuotaWindow> {
    let groups = if summary["groups"].is_array() { &summary["groups"] } else { &summary["quotaSummary"]["groups"] };
    let buckets = list(groups).iter().flat_map(|group| list(&group["buckets"]).iter().map(move |bucket| (group, bucket)));
    let windows = buckets.filter(|(_, bucket)| !is_true(&bucket["disabled"])).map(|(group, bucket)| {
        let name = first_non_empty(&[text(&bucket["displayName"]), text(&bucket["bucketId"])]);
        QuotaWindow {
            name: format!("{} · {}", short_bucket(text(&group["displayName"])), short_bucket(name)),
            used_pct: jnum(&bucket["remainingFraction"]).map_or(-1.0, |left| clamp_pct(100.0 * (1.0 - left))),
            reset_at: reset_time(&bucket["resetTime"]),
            ..Default::default()
        }
    });
    windows.collect()
}

fn antigravity_models(answer: &Value) -> Vec<QuotaWindow> {
    let shown = members(&answer["models"]).filter(|(_, model)| !is_true(&model["isInternal"]));
    let windows = shown.filter_map(|(id, model)| {
        let quota = object(&model["quotaInfo"])?;
        // A spent model has no fraction.
        let left = jnum(&quota["remainingFraction"]).unwrap_or(0.0);
        let used_pct = clamp_pct(100.0 * (1.0 - left));
        Some(QuotaWindow { name: format!("model {id}"), used_pct, reset_at: reset_time(&quota["resetTime"]), ..Default::default() })
    });
    windows.collect()
}

/// Shortens the names of Antigravity: "Gemini Models" is "Gemini", "Five Hour Limit Remaining" is "5h".
fn short_bucket(name: &str) -> String {
    let shorter = [(" Limit Remaining", ""), (" Limit", ""), (" Remaining", ""), (" Models", ""), (" models", "")];
    let shorter = shorter.into_iter().chain([("Five Hour", "5h"), ("Weekly", "weekly"), ("Daily", "daily")]);
    shorter.fold(name.to_owned(), |name, (long, short)| name.replace(long, short)).trim().to_owned()
}

#[derive(Default, Deserialize)]
struct OpenRouterKey {
    #[serde(default, deserialize_with = "null_is_zero")]
    data: Map<String, Value>,
}

/// The credits that an OpenRouter key used, and its limit.
fn openrouter_quota(key: &OpenRouterKey) -> AccountQuota {
    let value = |name: &str| key.data.get(name).unwrap_or(&Value::Null);
    let used = jnum(value("usage")).unwrap_or(0.0);
    let limit = jnum(value("limit")).filter(|n| *n > 0.0);
    let credits = QuotaWindow {
        name: "credits".into(),
        used_pct: limit.map_or(-1.0, |limit| clamp_pct(100.0 * used / limit)),
        used: format!("${used:.2}"),
        limit: limit.map(|limit| format!("${limit:.2}")).unwrap_or_default(),
        unlimited: limit.is_none(),
        ..Default::default()
    };
    let plan = if is_true(value("is_free_tier")) { "free tier" } else { "" };
    AccountQuota { plan: plan.into(), windows: vec![credits], ..Default::default() }
}

/// What the quotaUrl of a declared provider answers.
#[derive(Default, Deserialize)]
struct Declared {
    #[serde(default, deserialize_with = "null_is_zero")]
    plan: String,
    #[serde(default, deserialize_with = "null_is_zero")]
    windows: Vec<Option<DeclaredWindow>>,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct DeclaredWindow {
    #[serde(deserialize_with = "null_is_zero")]
    name: String,
    used_pct: Option<f64>,
    used: Value,
    limit: Value,
    reset_at: Value,
    #[serde(deserialize_with = "null_is_zero")]
    unlimited: bool,
}

/// -1 when the provider gives no ratio.
fn known_pct(pct: Option<f64>) -> f64 {
    pct.filter(|pct| *pct >= 0.0).map_or(-1.0, clamp_pct)
}

/// A window without a name is dropped.
fn declared_quota(answer: Declared) -> AccountQuota {
    let named = answer.windows.into_iter().flatten().filter(|w| !w.name.is_empty());
    let windows = named.map(|w| QuotaWindow {
        used_pct: known_pct(w.used_pct),
        used: quota_text(&w.used),
        limit: quota_text(&w.limit),
        reset_at: reset_time(&w.reset_at),
        unlimited: w.unlimited,
        name: w.name,
    });
    AccountQuota { plan: answer.plan, windows: windows.collect(), ..Default::default() }
}

#[derive(Default, Deserialize)]
struct OpenCodeGo {
    #[serde(default, deserialize_with = "null_is_zero")]
    usage: HashMap<String, Option<OpenCodeGoWindow>>,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct OpenCodeGoWindow {
    percent: Option<f64>,
    resets_at: Option<String>,
}

fn opencode_go_quota(answer: &OpenCodeGo) -> AccountQuota {
    let windows = ["rolling", "weekly", "monthly"].into_iter().filter_map(|name| {
        let window = answer.usage.get(name)?.as_ref();
        let reset_at = window.and_then(|w| w.resets_at.clone()).map(|at| reset_time(&at.into())).unwrap_or_default();
        Some(QuotaWindow { name: name.into(), used_pct: known_pct(window.and_then(|w| w.percent)), reset_at, ..Default::default() })
    });
    AccountQuota { plan: "OpenCode Go".into(), windows: windows.collect(), ..Default::default() }
}

/// The Token Pass of a Vercel AI Gateway team, its 5-hour window first, and the prepaid balance when there is one.
fn vercel_quota(credits: &Value) -> AccountQuota {
    let window = |name: &str, used: f64, limit: f64, reset_at: &Value| QuotaWindow {
        name: name.into(),
        used_pct: clamp_pct(100.0 * used / limit),
        used: format!("${used:.2}"),
        limit: format!("${limit:.2}"),
        reset_at: reset_time(reset_at),
        unlimited: false,
    };
    let positive = |v: &Value| jnum(v).filter(|n| *n > 0.0);
    let pass = &credits["token_pass"];
    let mut windows = Vec::new();
    if let Some(limit) = positive(&pass["window"]["limit"]) {
        let used = jnum(&pass["window"]["used"]).unwrap_or(0.0);
        windows.push(window("5h", used, limit, &pass["window"]["resets_at"]));
    }
    if let (Some(granted), Some(left)) = (positive(&pass["granted"]), jnum(&pass["remaining"])) {
        windows.push(window("monthly", granted - left, granted, &pass["resets_at"]));
    }
    if let Some(balance) = positive(&credits["balance"]) {
        windows.push(QuotaWindow { name: "balance".into(), used_pct: -1.0, limit: format!("${balance:.2}"), ..Default::default() });
    }
    let plan = if pass.is_object() { "Token Pass" } else { "" };
    AccountQuota { plan: plan.into(), windows, ..Default::default() }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::httpapi::oauth::tests::{api, connect, upstream};
    use intact_core::net::set_header;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Each window as "name used% used/limit @reset", so a table reads at a glance.
    fn shown(quota: &AccountQuota) -> Vec<String> {
        let window = |w: &QuotaWindow| {
            let open = if w.unlimited { " open" } else { "" };
            format!("{} {}% {}/{} @{}{open}", w.name, w.used_pct, w.used, w.limit, w.reset_at)
        };
        quota.windows.iter().map(window).collect()
    }

    fn typed<T: DeserializeOwned>(v: Value) -> T {
        gojson::parse_first(&gojson::marshal(&v)).unwrap()
    }

    #[test]
    fn codex_windows_are_named_by_their_length_and_their_feature() {
        let usage = json!({
            "plan_type": "plus",
            "rate_limit": {
                "primary_window": {"used_percent": 40, "limit_window_seconds": 18000, "reset_at": 1793512926},
                "secondary_window": {"used_percent": "160", "limit_window_seconds": 604_800, "resets_at": "2026-11-01T06:02:06Z"},
            },
            "code_review_rate_limit": {"primary": {"percent_used": 7}, "secondary": {}},
            "additional_rate_limits": [
                {"limit_name": "spark", "rate_limit": {"primary_window": {"used_percent": -1, "limit_window_seconds": 5400}}},
                {"metered_feature": "voice", "secondary_window": {"used_percent": 1}},
                {"rate_limit": {"primary_window": {"used_percent": 1}}}, "x",
            ],
        });
        let quota = codex_quota(&usage);
        let want = [
            "5h 40% / @2026-11-01T06:02:06Z",
            "7d 100% / @2026-11-01T06:02:06Z",
            "review session 7% / @",
            "review weekly 0% / @",
            "spark 90m 0% / @",
            "voice weekly 1% / @",
        ];
        assert_eq!((quota.plan.as_str(), shown(&quota)), ("plus", want.map(String::from).to_vec()));
        for limits in [
            json!({"rate_limits": {"primary": {"used_percent": 3}}}),
            json!({"rate_limits_by_limit_id": {"codex": {"primary": {"used_percent": 3}}}}),
        ] {
            assert_eq!(shown(&codex_quota(&limits)), ["session 3% / @"]);
        }
        assert!(codex_quota(&json!({})).windows.is_empty());
    }

    #[test]
    fn claude_windows_come_with_the_weekly_share_of_each_model() {
        let usage = json!({
            "seven_day_sonnet": {"utilization": 12.5}, "seven_day_opus": {"utilization": 101}, "seven_day_none": null,
            "other": {"utilization": 1},
            "seven_day": {"utilization": 30, "resets_at": "soon"}, "five_hour": {"utilization": 25.5, "resets_at": "2026-09-23T15:00:00Z"},
            "cedar_ember": {},
        });
        let quota = claude_quota(&usage, Timestamp::now());
        assert_eq!(shown(&quota), ["5h 25.5% / @2026-09-23T15:00:00Z", "7d 30% / @", "7d opus 100% / @", "7d sonnet 12.5% / @"]);
        assert_eq!((quota.has_juniper_tide, quota.has_cedar_ember, quota.resets.len()), (false, true, 0));
        assert!(claude_quota(&json!({"five_hour": {"utilization": null}}), Timestamp::now()).windows.is_empty());
    }

    #[test]
    fn copilot_pools_are_read_from_either_plan() {
        let paid = json!({"copilot_plan": "pro", "quota_reset_date": "2026-11-01", "quota_snapshots": {
            "premium": {"entitlement": 300, "remaining": 75}, "chat": {"unlimited": true, "entitlement": 5},
            "completions": {"entitlement": 0, "percent_remaining": 80}, "odd": null,
        }});
        let quota = copilot_quota(&paid);
        let want =
            ["chat -1% / @2026-11-01 open", "completions 20% / @2026-11-01", "odd -1% / @2026-11-01", "premium 75% 225/300 @2026-11-01"];
        assert_eq!((quota.plan.as_str(), shown(&quota)), ("pro", want.map(String::from).to_vec()));
        let free = json!({
            "access_type_sku": "free", "limited_user_reset_date": 1793512926,
            "monthly_quotas": {"chat": 50, "completions": 0}, "limited_user_quotas": {"chat": 12.5},
        });
        let quota = copilot_quota(&free);
        assert_eq!((quota.plan.as_str(), shown(&quota)), ("free", vec!["chat 75% 37.5/50 @2026-11-01T06:02:06Z".into()]));
    }

    #[test]
    fn antigravity_has_buckets_and_a_share_per_model() {
        let group = json!([{"displayName": "Gemini Models", "buckets": [
            {"displayName": "Weekly Limit Remaining", "remainingFraction": 0.75, "resetTime": "2026-11-01T06:02:06Z"},
            {"bucketId": "Five Hour Limit"}, {"displayName": "x", "disabled": true},
        ]}, {"buckets": null}]);
        for summary in [json!({"groups": group}), json!({"quotaSummary": {"groups": group}})] {
            let quota = AccountQuota { windows: antigravity_buckets(&summary), ..Default::default() };
            assert_eq!(shown(&quota), ["Gemini · weekly 25% / @2026-11-01T06:02:06Z", "Gemini · 5h -1% / @"]);
        }
        let models = json!({"models": {
            "b": {"quotaInfo": {"remainingFraction": 1}}, "a": {"quotaInfo": {"resetTime": "2026-11-01T06:02:06Z"}},
            "hidden": {"isInternal": true, "quotaInfo": {}}, "none": {},
        }});
        let quota = AccountQuota { windows: antigravity_models(&models), ..Default::default() };
        assert_eq!(shown(&quota), ["model a 100% / @2026-11-01T06:02:06Z", "model b 0% / @"]);
    }

    #[test]
    fn small_answers_are_read() {
        for (data, plan, want) in [
            (json!({"usage": 1.234, "limit": 10, "is_free_tier": false}), "", "credits 12.34% $1.23/$10.00 @"),
            (json!({"usage": 5, "limit": null, "is_free_tier": true}), "free tier", "credits -1% $5.00/ @ open"),
            (Value::Null, "", "credits -1% $0.00/ @ open"),
        ] {
            let quota = openrouter_quota(&typed(json!({"data": data})));
            assert_eq!((quota.plan.as_str(), shown(&quota)), (plan, vec![want.to_owned()]));
        }
        let monthly = json!({"percent": 120, "resetsAt": "2026-11-01T06:02:06Z", "status": "ok"});
        let go = json!({"usage": {"monthly": monthly, "rolling": {"percent": -3}, "weekly": null, "x": {}}});
        assert_eq!(shown(&opencode_go_quota(&typed(go))), ["rolling -1% / @", "weekly -1% / @", "monthly 100% / @2026-11-01T06:02:06Z"]);
    }

    #[test]
    fn vercel_shows_the_token_pass_and_the_balance() {
        let quota = vercel_quota(&json!({
            "balance": "2.5", "total_used": "1",
            "token_pass": {
                "granted": "5", "remaining": "4", "resets_at": "2027-01-29T08:00:00.000Z",
                "window": {"limit": "1", "used": "0.25", "resets_at": "2026-12-30T10:02:45.305Z"},
            },
        }));
        assert_eq!(quota.plan, "Token Pass");
        assert_eq!(
            shown(&quota),
            ["5h 25% $0.25/$1.00 @2026-12-30T10:02:45.305Z", "monthly 20% $1.00/$5.00 @2027-01-29T08:00:00.000Z", "balance -1% /$2.50 @"]
        );
        // The 5-hour window has no reset before its first request, and a team can have no pass.
        let idle = json!({"balance": "0", "token_pass": {"granted": "5", "remaining": "5", "window": {"limit": "1", "used": "0", "resets_at": null}}});
        assert_eq!(shown(&vercel_quota(&idle)), ["5h 0% $0.00/$1.00 @", "monthly 0% $0.00/$5.00 @"]);
        assert!(vercel_quota(&json!({"balance": "0"})).windows.is_empty());
    }

    #[test]
    fn a_declared_provider_answers_in_the_shape_of_intact() {
        let answer = json!({"plan": "Free", "windows": [
            {"name": "Bonus Pack", "usedPct": 4, "used": "10", "limit": "250", "resetAt": "2026-11-01T06:02:06Z"},
            {"name": "no ratio", "used": 3}, {"name": "", "usedPct": 10}, null, {"name": "over", "usedPct": 150},
            {"name": "bad reset", "usedPct": 1, "resetAt": "next week"}, {"name": "open", "usedPct": -1, "unlimited": true},
            {"name": "millis", "usedPct": 0, "resetAt": 1_793_512_926_000_i64, "limit": {}},
        ]});
        let quota = declared_quota(typed(answer));
        let want = [
            "Bonus Pack 4% 10/250 @2026-11-01T06:02:06Z",
            "no ratio -1% 3/ @",
            "over 100% / @",
            "bad reset 1% / @",
            "open -1% / @ open",
            "millis 0% / @2026-11-01T06:02:06Z",
        ];
        assert_eq!((quota.plan.as_str(), shown(&quota)), ("Free", want.map(String::from).to_vec()));
        assert!(declared_quota(typed(json!({"windows": null}))).windows.is_empty());
        assert_eq!(path_escape("a/../b?x=1 é"), "a%2F..%2Fb%3Fx=1%20%C3%A9");
    }

    #[test]
    fn retry_after_is_a_number_or_a_date() {
        let at = Timestamp::now() + Duration::from_secs(600);
        let date = |format: &str| at.strftime(format).to_string();
        for (value, seconds) in [
            ("900".to_owned(), 900),
            (" 5 ".into(), 5),
            ("0".into(), 0),
            ("-5".into(), 0),
            ("soon".into(), 0),
            (String::new(), 0),
            (date("%a, %d %b %Y %H:%M:%S GMT"), 600),
            (date("%A, %d-%b-%y %H:%M:%S GMT"), 600),
            (date("%a %b %e %H:%M:%S %Y"), 600),
            ("Wed, 21 Oct 2015 07:28:00 GMT".into(), 0),
        ] {
            let mut headers = HeaderMap::new();
            set_header(&mut headers, "Retry-After", &value);
            assert!(retry_after(&headers).as_secs().abs_diff(seconds) <= 2, "{value}: {:?}", retry_after(&headers));
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_failed_read_says_why() {
        let url = upstream(|seen| async move {
            match seen.path.as_str() {
                "/busy" => (429, format!(" {} ", "x".repeat(300))),
                "/page" => (200, "<html>".into()),
                "/list" => (200, "[1]".into()),
                "/null" => (200, "null".into()),
                _ => (304, String::new()),
            }
        })
        .await;
        let ctx = Ctx::default();
        let read = async |path: &str| fetch_object(&ctx, Call::get(format!("{url}{path}"))).await.map_err(|err| err.to_string());
        assert_eq!(read("/busy").await.unwrap_err(), format!("429: {}", "x".repeat(200)));
        assert_eq!(read("/moved").await.unwrap_err(), "304: ");
        assert_eq!(read("/null").await.unwrap(), json!({}));
        for path in ["/page", "/list"] {
            assert!(read(path).await.unwrap_err().starts_with("unreadable answer: "), "{path}");
        }
        let late = fetch_object(&ctx.within(Duration::ZERO), Call::get("http://127.0.0.1:1/x")).await.unwrap_err();
        assert_eq!((late.status, late.to_string()), (0, "Get \"http://127.0.0.1:1/x\": context deadline exceeded".into()));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn codex_asks_for_the_credits_only_when_it_has_some() {
        static CREDITS: AtomicUsize = AtomicUsize::new(0);
        let url = upstream(|seen| async move {
            // The token carries the number of credits.
            let token = net::header(&seen.headers, "Authorization").replace("Bearer ", "");
            if seen.path == "/backend-api/wham/usage" {
                let windows = json!({"primary_window": {"used_percent": 40, "limit_window_seconds": 18000}});
                let extra = json!([{"limit_name": "spark", "rate_limit": windows}]);
                let count = token.parse::<i64>().unwrap_or(1);
                return (
                    200,
                    json!({"rate_limit": windows, "additional_rate_limits": extra, "rate_limit_reset_credits": {"available_count": count}})
                        .to_string(),
                );
            }
            assert_eq!(seen.path, "/backend-api/wham/rate-limit-reset-credits");
            CREDITS.fetch_add(1, Ordering::SeqCst);
            if token == "down" {
                (500, "down".into())
            } else {
                (200, json!({"credits": [{"id": "c1", "status": "available"}]}).to_string())
            }
        })
        .await;
        let api = api(&[("codex", &url)]).await;
        let c = connect(&api, "codex", "x").await;
        let ask = async |token| api.ask_quota(Reader::of(&c).unwrap(), &Ctx::default(), &c, token).await.unwrap();
        let none = ask("0").await;
        assert_eq!((none.resets.len(), none.resets_error.as_str(), CREDITS.load(Ordering::SeqCst)), (0, "", 0));
        let one = ask("1").await;
        assert_eq!((one.resets[0].id.as_str(), one.resets[0].clears.clone(), one.windows.len()), ("credit:c1", vec!["5h".to_owned()], 2));
        let failed = ask("down").await;
        assert_eq!((failed.windows.len(), failed.resets.len(), failed.resets_error.as_str()), (2, 0, "500: down"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_claude_read_comes_from_the_interactive_client() {
        let url = upstream(|seen| async move {
            assert_eq!((seen.path.as_str(), seen.query.as_str()), ("/api/oauth/usage", "at_wall=1&skip_spend=1"));
            let agent = net::header(&seen.headers, "User-Agent");
            assert!(
                agent == provider::CLAUDE_INTERACTIVE_USER_AGENT && net::header(&seen.headers, "Authorization") == "Bearer tok",
                "{agent}"
            );
            (200, r#"{"five_hour":{"utilization":25.5},"juniper_tide":{"available":true,"resets_per_week":1}}"#.into())
        })
        .await;
        let api = api(&[("claude", &url)]).await;
        let c = connect(&api, "claude", "tok").await;
        let quota = api.ask_quota(Reader::of(&c).unwrap(), &Ctx::default(), &c, "tok").await.unwrap();
        assert_eq!((shown(&quota), quota.resets[0].id.as_str(), quota.has_juniper_tide), (vec!["5h 25.5% / @".into()], "weekly", true));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_declared_quota_url_gets_the_credential_and_the_account() {
        let url = upstream(|seen| async move {
            let [key, extra, agent] = ["X-Key", "X-Extra", "User-Agent"].map(|name| net::header(&seen.headers, name));
            let window = json!({"name": format!("{key}|{extra}|{agent}|{}", seen.path), "usedPct": 5});
            (200, json!({"windows": [window]}).to_string())
        })
        .await;
        let api = api(&[]).await;
        let mut c = connect(&api, "quotaco", "sec").await;
        let pair = |name: &str, value: &str| (name.to_owned(), value.to_owned());
        let p = Provider {
            quota_url: format!("{url}/accounts/{{accountId}}/quota"),
            auth_header: "X-Key".into(),
            auth_prefix: "K ".into(),
            defaults: [pair("X-Extra", "1"), pair("User-Agent", "default")].into(),
            identity: [pair("User-Agent", "own")].into(),
            ..Default::default()
        };
        let ask = async |c: &Connection| api.ask_quota(Reader::Declared(p.clone().into()), &Ctx::default(), c, "sec").await;
        assert_eq!(ask(&c).await.unwrap_err().to_string(), "the account has no account id for quotaUrl");
        c.meta.insert("accountId".into(), "a/../b?x=1".into());
        assert_eq!(ask(&c).await.unwrap().windows[0].name, "K sec|1|own|/accounts/a%2F..%2Fb%3Fx=1/quota");
    }
}
