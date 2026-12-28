//! The error review settles recurring provider errors with no person involved. A chat model reads a group of alike
//! errors (the newest request that failed, the answer, what drift saw change, the rules in place) and proposes an
//! action. intact checks it before it acts:
//!
//! - blacklist: each candidate rule must remove something from the failing request, and the request, replayed without
//!   it, must be accepted. When the request cannot be replayed, the message of the provider must name the rule.
//! - disable_model: the provider says that it does not serve the model, and every error of the group is on that model.
//! - disable_account: sign-in errors of one account for ten minutes or more.
//! - ignore: nothing to change (the client's own mistake, a passing failure, a real limit).
//!
//! Before it asks the model, intact replays the request: when it now succeeds, or the blacklist in place already fixes
//! it, the group is closed without a model call. A false 429 that the replay reproduces is first searched by replay in
//! the system prompt (see `errbisect`).

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use super::Api;
use super::catalog::provider_for;
use super::contentguard::{catch_all_system, essential_field};
use super::ctx::Ctx;
use super::driftreview::{PAUSE_AGAIN, REVIEW_EVERY, ReviewError, no_verdict};
use super::errbisect::prompt_sentences;
use super::errlog::{AUTH, ErrorGroup, FAKE_429, REJECTED, err_message};
use super::http::{Req, Writer};
use super::notify::{EVENT_ERROR_ACTION, EVENT_ERROR_BURST, EVENT_ERROR_UNRESOLVED, EVENT_REVIEW_PAUSED, NotifyMsg};
use super::principal::{INTACT_JOB, Principal};
use super::profiles::read_object;
use super::proxy::Outgoing;
use super::variants::split_variant;
use intact_core::gojson::{self, float, null_is_zero, text};
use intact_core::util::{head, rfc3339};
use intact_core::{log, object};
use intact_parts::{filter, provider};
use intact_store::{ErrorFilter, ErrorVerdict, Filter, NO_ROWS, UpstreamError, parse_rfc3339};

const SETTING: &str = "error-review-config";
const BATCH: usize = 5;
/// How long a group that was left alone is not judged again.
const SNOOZE: Duration = Duration::from_secs(24 * 3600);
const BURST_COUNT: i64 = 20;
const DEFAULT_MIN_ERRORS: i64 = 3;
const REPLAY_TIMEOUT: Duration = Duration::from_secs(90);
/// The error log cuts a longer request, and marks it with "…".
const KEPT_REQUEST: usize = 64 << 10;
const PROMPT_REQUEST: usize = 14 << 10;
/// Leaves room for the reasoning of a thinking model before its JSON answer: 1024 cut the answer of Gemini 3.8 Flash.
const MAX_TOKENS: u32 = 8192;

/// The text, cut after n bytes.
pub fn truncate(s: &str, n: usize) -> String {
    if s.len() > n { format!("{}…", head(s, n)) } else { s.to_owned() }
}

/// The name that the owner gave a provider, else its id.
pub fn provider_name(id: &str) -> String {
    provider::declared(id).map(|d| d.name).filter(|name| !name.is_empty()).unwrap_or_else(|| id.to_owned())
}

/// The JSON object in the answer of a chat model, which may have words around it.
pub fn json_part(text: &str) -> Option<&str> {
    let (start, end) = (text.find('{')?, text.rfind('}')?);
    (start < end).then(|| &text[start..=end])
}

fn hours_ago(hours: i64) -> String {
    rfc3339(Timestamp::now() - SignedDuration::from_hours(hours))
}

fn group_key(provider: &str, signature: &str) -> String {
    format!("{provider}|{signature}")
}

// ---------- the settings ----------

/// The settings of the error review.
#[derive(Clone, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ErrorReviewConfig {
    enabled: bool,
    /// Any chat model that intact serves. Without one, the review cannot be on.
    model: String,
    /// The errors that a group needs, within a day, to be reviewed.
    min_errors: i64,
    /// Replays a failing request to check a fix and to find a passing failure. It costs a provider call per check.
    replay: bool,
}

impl Default for ErrorReviewConfig {
    fn default() -> Self {
        Self { enabled: false, model: String::new(), min_errors: 0, replay: true }
    }
}

/// What a caller asks of the review: the settings that it names, the others keep their value, and a pass now.
#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct ErrorReviewChange {
    enabled: Option<bool>,
    model: Option<String>,
    min_errors: Option<i64>,
    replay: Option<bool>,
    #[serde(deserialize_with = "null_is_zero")]
    run: bool,
}

impl Api {
    async fn error_review_config(&self) -> ErrorReviewConfig {
        let stored = self.setting(SETTING).await;
        let mut c: ErrorReviewConfig = gojson::parse_as(stored.as_bytes()).unwrap_or_default();
        if c.min_errors <= 0 {
            c.min_errors = DEFAULT_MIN_ERRORS;
        }
        c.enabled &= !c.model.is_empty();
        c
    }

    async fn check_error_review_config(&self, c: &ErrorReviewConfig) -> Result<(), &'static str> {
        if !c.model.is_empty() && !self.serves(&c.model, false).await {
            return Err("model: a chat model intact serves, <provider>/<model> (such as antigravity/gemini-3.8-flash)");
        }
        if c.enabled && c.model.is_empty() {
            return Err("the error review needs a model before it can be on");
        }
        if (1..=1000).contains(&c.min_errors) { Ok(()) } else { Err("minErrors: 1 to 1000") }
    }

    async fn error_review_status(&self) -> Map<String, Value> {
        let c = self.error_review_config().await;
        let status = json!({
            "enabled": c.enabled, "model": c.model, "minErrors": c.min_errors, "replay": c.replay,
            "ready": self.model_is_ready(&c.model).await, "lastError": self.err_review.last_error(),
        });
        let Value::Object(status) = status else { unreachable!() };
        status
    }
}

// ---------- the groups that are due ----------

fn is_reviewable(g: &ErrorGroup) -> bool {
    [REJECTED, FAKE_429, AUTH].iter().any(|class| g.classes.contains_key(*class))
}

fn count_of(g: &ErrorGroup, class: &str) -> i64 {
    g.classes.get(class).copied().unwrap_or(0)
}

/// Whether the error kept its request whole.
fn has_whole_request(e: &UpstreamError) -> bool {
    !e.req_body.is_empty() && !(e.req_body.len() >= KEPT_REQUEST && e.req_body.ends_with('…'))
}

impl Api {
    /// The groups that are due for a review: enough errors in a day and never judged, errors again after an applied
    /// fix, or still failing a day after being left alone.
    async fn pending_groups(&self, cfg: &ErrorReviewConfig) -> Result<Vec<ErrorGroup>, ReviewError> {
        let groups = self.error_groups(ErrorFilter { since: hours_ago(24), ..ErrorFilter::default() }).await?;
        let verdicts = self.store.run_slow(|db| db.error_verdicts()).await?;
        let mut due = Vec::new();
        for g in groups {
            if !is_reviewable(&g) || g.count < cfg.min_errors {
                continue;
            }
            if let Some(v) = verdicts.get(&group_key(&g.provider, &g.signature))
                && !self.is_due_again(cfg, &g, v).await
            {
                continue;
            }
            due.push(g);
            if due.len() == BATCH {
                break;
            }
        }
        Ok(due)
    }

    async fn is_due_again(&self, cfg: &ErrorReviewConfig, g: &ErrorGroup, v: &ErrorVerdict) -> bool {
        if g.last <= v.at {
            return false;
        }
        let of = ErrorFilter {
            provider: g.provider.clone(),
            signature: g.signature.clone(),
            since: v.at.clone(),
            limit: 1000,
            ..ErrorFilter::default()
        };
        let after = self.store.run_slow(move |db| db.list_upstream_errors(&of)).await.unwrap_or_default();
        if (after.iter().filter(|e| e.at > v.at).count() as i64) < cfg.min_errors {
            return false;
        }
        let at = parse_rfc3339(&v.at).unwrap_or(Timestamp::UNIX_EPOCH);
        let fixed = v.applied && v.action != "ignore";
        fixed || Timestamp::now().duration_since(at).unsigned_abs() >= SNOOZE || self.guess_can_be_checked(g, v).await
    }

    /// A false 429 that a model judged without a replay, while its newest error can now be replayed: the snooze would
    /// keep a guess.
    async fn guess_can_be_checked(&self, g: &ErrorGroup, v: &ErrorVerdict) -> bool {
        if count_of(g, FAKE_429) == 0 || v.applied || v.replayed || v.by == "intact" {
            return false;
        }
        let id = g.last_id;
        match self.store.run(move |db| db.get_upstream_error(id)).await {
            Ok(Some(e)) => !self.replay_body(&e).await.is_empty(),
            _ => false,
        }
    }

    /// The request to replay: the error's own when it was kept whole, else the full request kept for its group.
    async fn replay_body(&self, e: &UpstreamError) -> String {
        if has_whole_request(e) {
            return e.req_body.clone();
        }
        let (provider, signature) = (e.provider.clone(), e.signature.clone());
        self.store.run(move |db| db.error_body(&provider, &signature)).await.unwrap_or_default()
    }

    /// Sends a request body again, as it was sent, through the account that failed. It gives the status and the
    /// message of the answer.
    pub async fn replay(self: &Arc<Self>, ctx: &Ctx, e: &UpstreamError, body: Bytes) -> Result<(u16, String), String> {
        let account = self.connection(&e.connection).await.filter(|c| c.is_active).ok_or("the account is gone or off")?;
        let p = provider_for(&account).ok_or("no provider")?;
        let secret = self.secret_for(ctx, &account.id).await?;
        let secret = self.exchanged(ctx, &p, &account.id, secret).await?;
        let mut r = Req::internal(ctx.clone().within(REPLAY_TIMEOUT).by(Principal::job()), "/v1/replay", Bytes::new());
        // As in the Go build: a replay has none of the headers that a client sends, Content-Type included.
        r.headers.clear();
        // The stored endpoint carries its own query.
        let outgoing = Outgoing { r: &r, query: "", provider: &p, connection: &account, path: &e.endpoint, model: &e.model };
        let mut answer = self.send(&outgoing, &secret, body).await?;
        let (start, _) = answer.read_some(4096).await;
        Ok((answer.status, err_message(&start)))
    }
}

// ---------- what the model reads ----------

/// Shortens a request for a prompt: long strings are cut, long arrays keep their first and last items.
fn sketch_json(raw: &str, limit: usize) -> String {
    fn walk(v: &Value, chars: usize, items: usize) -> Value {
        match v {
            Value::String(s) if s.len() > chars => format!("{}…(+{} chars)", head(s, chars), s.len() - chars).into(),
            Value::Array(all) if all.len() > items => {
                let more = Value::from(format!("…({} more items)…", all.len() - items));
                let last = &all[all.len() - (items - 1)..];
                all[..1].iter().chain([&more]).chain(last).map(|v| walk(v, chars, items)).collect()
            }
            Value::Array(all) => all.iter().map(|v| walk(v, chars, items)).collect(),
            Value::Object(all) => all.iter().map(|(key, v)| (key.clone(), walk(v, chars, items))).collect(),
            _ => v.clone(),
        }
    }
    let Ok(v) = gojson::parse(raw.as_bytes()) else { return truncate(raw, limit) };
    let mut out = String::new();
    for (chars, items) in [(300, 8), (120, 5), (60, 3), (40, 2)] {
        out = gojson::marshal_string(&walk(&v, chars, items));
        if out.len() <= limit {
            break;
        }
    }
    truncate(&out, limit)
}

const PROMPT: &str = r#"You fix errors that providers answer to intact, an LLM gateway. Clients send requests to intact, which forwards them to a provider account. You see one group of alike errors from one provider: the newest failing request exactly as it was sent to the provider (long text shortened), the provider's answer, and facts intact knows.

Choose one action:
- blacklist: the request carries something this provider refuses. intact will strip it from every request to this provider. Give up to 3 candidates, most likely first, written for the request as shown:
  - {"kind":"field","pattern":"<dot path; * matches any key or array item>"} such as "request.generationConfig.foo" or "messages.*.cache_control";
  - {"kind":"schema","pattern":"<key>"}: a key removed at every depth of the tools' JSON schemas, such as "$schema";
  - {"kind":"system","pattern":"<regular expression>"}: system prompt lines to remove;
  - {"kind":"header","pattern":"<header name>"}.
  Never strip what the request needs (model, messages, contents, tools, the system prompt as a whole).
- disable_model: the provider no longer serves this model (not found, unsupported, deprecated).
- disable_account: this account's credentials are revoked, or the account is suspended; not a passing sign-in hiccup.
- ignore: nothing intact should change: the client sent a request only the client can fix (a malformed tool schema, a prompt too long), a passing failure, or a real rate limit.

class fake_rate_limit is a 429 answered at once while the account's quota was left: often the provider refused the content, not a rate limit. When the replay says the request fails again and the rules below find nothing, it can still be a real limit that the provider names (a shared pool, an upstream provider). Most often the provider refuses a sentence of the system prompt that names the client, its maker or its model, such as "You are Codex, an agent based on GPT-5." or "You are a Claude agent, built on Anthropic's Claude Agent SDK."; system_prompt_sentences lists them. Give system candidates that match only the smallest part of that sentence that names the client, words joined by \s+, such as "\\bbuilt\\s+on\\s+Anthropic's\\b"; never a pattern that matches ordinary instructions. Otherwise it is an unknown field or header.
intact checks you: a blacklist rule is kept only if the replayed request is accepted without it.

Answer with one JSON object and nothing else: {"cause":"<a few words>","action":"blacklist"|"disable_model"|"disable_account"|"ignore","candidates":[{"kind":"...","pattern":"..."}],"reason":"<one short sentence>"}"#;

#[derive(Default, Deserialize)]
#[serde(default)]
struct Candidate {
    #[serde(deserialize_with = "null_is_zero")]
    kind: String,
    #[serde(deserialize_with = "null_is_zero")]
    pattern: String,
}

/// What the model proposes.
#[derive(Default, Deserialize)]
#[serde(default)]
struct Proposal {
    #[serde(deserialize_with = "null_is_zero")]
    cause: String,
    #[serde(deserialize_with = "null_is_zero")]
    action: String,
    #[serde(deserialize_with = "null_is_zero")]
    candidates: Vec<Candidate>,
    #[serde(deserialize_with = "null_is_zero")]
    reason: String,
}

/// A nil slice.
fn list_or_null(list: Vec<String>) -> Value {
    if list.is_empty() { Value::Null } else { list.into() }
}

impl Api {
    /// Sends one chat request through intact's own /v1 and gives the text of the answer.
    pub async fn chat_once(self: &Arc<Self>, ctx: &Ctx, model: &str, system: &str, user: &str) -> Result<String, String> {
        let messages = json!([{"role": "system", "content": system}, {"role": "user", "content": user}]);
        let body = json!({"model": model, "max_tokens": MAX_TOKENS, "messages": messages});
        let raw = self.ask_own(ctx, Duration::from_secs(120), "/v1/chat/completions", model, &body).await?;
        let answer = gojson::parse(&raw).unwrap_or_default();
        let choice = answer["choices"].get(0).ok_or_else(|| format!("{model} gave no answer"))?;
        Ok(text(&choice["message"]["content"]).to_owned())
    }

    /// What intact knows of a group.
    async fn error_facts(&self, g: &ErrorGroup, e: &UpstreamError, body: &str, reproduced: &str) -> Value {
        let first = parse_rfc3339(&g.first).unwrap_or(Timestamp::UNIX_EPOCH);
        let since = rfc3339(first - SignedDuration::from_hours(48));
        let changes = self.store.run_slow(move |db| db.shape_changes_since(&since)).await.unwrap_or_default();
        let new_field = |c: &&intact_store::ShapeChange| {
            c.provider == g.provider && c.direction == "request" && matches!(c.kind.as_str(), "added" | "type") && c.at <= g.last
        };
        let drift = changes.iter().filter(new_field).take(20).map(|c| format!("{} ({} {})", c.path, c.kind, c.at)).collect();
        let rules = self.rules_for(&g.provider).await.iter().map(|r| format!("{}: {}", r.kind, r.pattern)).collect();
        json!({
            "provider": g.provider, "status": g.status, "classes": g.classes, "errors_in_24h": g.count, "first": g.first, "last": g.last,
            "models": g.models, "median_latency_ms": g.median_ms, "quota_left_at_newest": float(e.quota_left), "client_of_newest": e.client,
            "endpoint": e.endpoint, "message": e.message, "answer": truncate(&e.resp_body, 2000), "answer_headers": e.headers,
            "request_fields_new_to_this_provider_before_the_errors": list_or_null(drift),
            "blacklist_rules_already_in_place": list_or_null(rules),
            "replay_of_the_failing_request": reproduced,
            "system_prompt_sentences": list_or_null(prompt_sentences(body)),
            "request_sent": sketch_json(&e.req_body, PROMPT_REQUEST),
        })
    }
}

// ---------- the verdict ----------

/// A rule that would strip what a request needs. The kinds of the body ask the shared content guard; only the list
/// of headers is its own.
fn is_protected(kind: &str, pattern: &str) -> bool {
    match kind {
        filter::FIELD => essential_field(pattern),
        filter::SYSTEM => catch_all_system(pattern),
        filter::HEADER => matches!(pattern.to_lowercase().as_str(), "authorization" | "content-type" | "x-api-key" | "host"),
        _ => false,
    }
}

/// The request text can steer the model: a dashboard key sent it, or it came from the review's own model call. The
/// verdict is stored, and nothing acts on it.
fn needs_owner_approval(e: &UpstreamError) -> bool {
    !e.client_key_id.is_empty() || e.client == INTACT_JOB
}

/// The text that the message of a provider must have, for a rule that no replay checked.
fn rule_name<'a>(kind: &str, pattern: &'a str) -> &'a str {
    if kind == filter::FIELD { pattern.rsplit(['.', '*']).next().unwrap_or("") } else { pattern }
}

/// `d.Round(time.Minute).String()`.
fn minutes_text(d: SignedDuration) -> String {
    let minutes = (d.as_secs() + 30) / 60;
    if minutes >= 60 { format!("{}h{}m0s", minutes / 60, minutes % 60) } else { format!("{minutes}m0s") }
}

impl Api {
    /// Stores the verdict of a group, and tells the channels when it is news.
    async fn close_group(self: &Arc<Self>, g: &ErrorGroup, v: ErrorVerdict, alert: bool) -> Result<bool, String> {
        let saved = self.store.run(move |db| db.add_error_verdict(v)).await.map_err(|err| err.message)?;
        if alert {
            self.alert_verdict(&saved, g).await;
        }
        Ok(true)
    }

    /// Judges one group and acts on the verdict. False when another pass has settled the group since it was read.
    async fn review_error_group(self: &Arc<Self>, ctx: &Ctx, cfg: &ErrorReviewConfig, g: &ErrorGroup) -> Result<bool, String> {
        let verdicts = self.store.run_slow(|db| db.error_verdicts()).await.unwrap_or_default();
        if verdicts.get(&group_key(&g.provider, &g.signature)).is_some_and(|last| g.last <= last.at) {
            return Ok(false);
        }
        let mut v = ErrorVerdict {
            provider: g.provider.clone(),
            signature: g.signature.clone(),
            errors: g.count,
            last_error: g.last.clone(),
            ..ErrorVerdict::default()
        };
        let id = g.last_id;
        let e = self.store.run(move |db| db.get_upstream_error(id)).await.map_err(|err| err.message)?.ok_or(NO_ROWS)?;
        let body = self.replay_body(&e).await;
        let mut can_replay = cfg.replay && !body.is_empty() && (count_of(g, REJECTED) > 0 || count_of(g, FAKE_429) > 0);
        let mut reproduced = "not replayed".to_owned();
        if can_replay {
            if let Some(now) = filter::apply(body.as_bytes(), &self.rules_for(&g.provider).await)
                && self.replay(ctx, &e, now.into()).await.is_ok_and(|(status, _)| status < 400)
            {
                (v.action, v.by, v.verified) = ("ignore".to_owned(), "intact".to_owned(), true);
                v.cause = "fixed already".to_owned();
                v.note = "the blacklist in place now removes the cause: the request is accepted".to_owned();
                return self.close_group(g, v, false).await;
            }
            match self.replay(ctx, &e, body.clone().into()).await {
                Err(err) => {
                    can_replay = false;
                    reproduced = format!("could not replay: {err}");
                }
                Ok((status, _)) if status < 400 => {
                    (v.action, v.by, v.cause) = ("ignore".to_owned(), "intact".to_owned(), "passing failure".to_owned());
                    v.note = format!("the same request is accepted now ({status})");
                    return self.close_group(g, v, false).await;
                }
                // Another error than the group's: the replay does not stand for it.
                Ok((status, message)) if i64::from(status) != g.status => {
                    can_replay = false;
                    reproduced = format!("the replay failed differently: {status} {}", truncate(&message, 200));
                }
                Ok((status, message)) => {
                    reproduced = format!("the same request fails again: {status} {message}");
                    if count_of(g, FAKE_429) > 0 && self.settle_fake_429(ctx, &mut v, g, &e, &body).await {
                        return self.close_group(g, v, true).await;
                    }
                }
            }
        }
        v.replayed = can_replay;
        let facts = self.error_facts(g, &e, &body, &reproduced).await;
        let answer = self.chat_once(ctx, &cfg.model, PROMPT, &gojson::marshal_string(&facts)).await?;
        let proposal = json_part(&answer).and_then(|part| gojson::parse_as::<Proposal>(part.as_bytes()).ok());
        let p = proposal.filter(|p| !p.action.is_empty()).ok_or_else(|| no_verdict(&cfg.model, &answer))?;
        (v.by, v.cause, v.reason, v.action) = (cfg.model.clone(), p.cause, p.reason, p.action);
        match v.action.as_str() {
            "ignore" => {}
            "blacklist" | "disable_model" | "disable_account" if needs_owner_approval(&e) => {
                v.note =
                    "the owner must approve: the failing request was sent by a dashboard key, so its text can steer the model".to_owned();
            }
            "blacklist" => self.try_blacklist(ctx, &mut v, &e, &body, &p.candidates, can_replay).await,
            "disable_model" => self.try_disable_model(&mut v, g, &e).await,
            "disable_account" => self.try_disable_account(&mut v, g, cfg).await,
            other => {
                v.note = format!("unknown action {other}");
                v.action = "ignore".to_owned();
            }
        }
        let alert = v.action != "ignore";
        self.close_group(g, v, alert).await
    }

    /// Tries the first three candidates and keeps the first rule that holds.
    async fn try_blacklist(
        self: &Arc<Self>,
        ctx: &Ctx,
        v: &mut ErrorVerdict,
        e: &UpstreamError,
        request: &str,
        candidates: &[Candidate],
        can_replay: bool,
    ) {
        let mut notes = Vec::new();
        for c in candidates.iter().take(3) {
            let tried = self.try_rule(ctx, v, e, request, c, can_replay).await;
            notes.push(format!("{} {}: {}", c.kind, c.pattern, tried.as_ref().unwrap_or_else(|why| why)));
            if tried.is_ok() {
                break;
            }
        }
        if candidates.is_empty() {
            notes.push("no candidate given".to_owned());
        }
        v.note = notes.join("; ");
    }

    /// Installs one candidate when it holds: it removes something from the failing request, and the request is accepted
    /// without it, or the provider names it. It says what was found, as an error when the rule is not kept.
    async fn try_rule(
        self: &Arc<Self>,
        ctx: &Ctx,
        v: &mut ErrorVerdict,
        e: &UpstreamError,
        request: &str,
        c: &Candidate,
        can_replay: bool,
    ) -> Result<String, String> {
        let rule = filter::compile(&c.kind, &c.pattern)?;
        if is_protected(&c.kind, &rule.pattern) {
            return Err("the request needs it".to_owned());
        }
        let mut verified = false;
        if c.kind != filter::HEADER {
            let without =
                filter::apply(request.as_bytes(), std::slice::from_ref(&rule)).ok_or("removes nothing from the failing request")?;
            if can_replay {
                let (status, message) = self.replay(ctx, e, without.into()).await.unwrap_or_default();
                if !(1..400).contains(&status) {
                    let message = message.split_whitespace().collect::<Vec<_>>().join(" ");
                    return Err(format!("still refused ({status} {})", truncate(&message, 80)));
                }
                verified = true;
            }
        }
        if !verified {
            let name = rule_name(&c.kind, &rule.pattern).to_lowercase();
            if name.is_empty() || !format!("{}{}", e.message, e.resp_body).to_lowercase().contains(&name) {
                return Err("not checked, and the provider's message does not name it".to_owned());
            }
        }
        let detail = format!("{}: {}", c.kind, rule.pattern);
        let in_place = self.filter_in_place(&e.provider, &c.kind, &rule.pattern).await;
        if !in_place {
            let note = format!("error review: {}", truncate(&e.signature, 80));
            let (provider, kind) = (e.provider.clone(), c.kind.clone());
            self.put_filter(Filter { provider, kind, pattern: rule.pattern, note, enabled: true, ..Filter::default() }).await?;
        }
        (v.applied, v.verified, v.detail) = (true, verified, detail);
        let found = match (in_place, verified) {
            (true, _) => "the rule is already in place",
            (_, true) => "the request is accepted without it",
            _ => "named in the provider's message",
        };
        Ok(found.to_owned())
    }

    async fn try_disable_model(&self, v: &mut ErrorVerdict, g: &ErrorGroup, e: &UpstreamError) {
        v.note = match self.disable_model(g, e).await {
            Ok(model) => {
                (v.applied, v.detail) = (true, format!("{}/{model}", g.provider));
                "switched off in the model table".to_owned()
            }
            Err(why) => why,
        };
    }

    /// Switches the model of a group off and gives its id in the model table.
    async fn disable_model(&self, g: &ErrorGroup, e: &UpstreamError) -> Result<String, String> {
        let [model] = g.models.as_deref().unwrap_or_default() else {
            return Err("not switched off: the errors are on several models".to_owned());
        };
        if !matches!(g.status, 400 | 403 | 404) {
            return Err(format!("not switched off: status {} does not say the model is gone", g.status));
        }
        if !format!("{} {}", e.message, e.resp_body).to_lowercase().contains("model") {
            return Err("not switched off: the provider's message does not speak of the model".to_owned());
        }
        let provider = g.provider.clone();
        let table = self.store.run(move |db| db.list_models(&provider)).await.unwrap_or_default();
        let known = [model.as_str(), split_variant(model).0].into_iter().find(|id| table.iter().any(|m| m.model == *id));
        let id = known.ok_or_else(|| format!("not switched off: {model} is not in the model table"))?.to_owned();
        let (provider, ids) = (g.provider.clone(), [id.clone()]);
        let off = self.store.run(move |db| db.set_models_active(&provider, &ids, false)).await;
        off.map_err(|err| format!("switching off failed: {err}"))?;
        Ok(id)
    }

    async fn try_disable_account(&self, v: &mut ErrorVerdict, g: &ErrorGroup, cfg: &ErrorReviewConfig) {
        v.note = match self.disable_account(g, cfg).await {
            Ok((detail, note)) => {
                (v.applied, v.detail) = (true, detail);
                note
            }
            Err(why) => why,
        };
    }

    /// Switches off the account with the most sign-in errors, and says which one and why.
    async fn disable_account(&self, g: &ErrorGroup, cfg: &ErrorReviewConfig) -> Result<(String, String), String> {
        let (provider, signature) = (g.provider.clone(), g.signature.clone());
        let of = ErrorFilter { provider, signature, class: AUTH.into(), since: hours_ago(24), limit: 1000, ..ErrorFilter::default() };
        let list = self.store.run_slow(move |db| db.list_upstream_errors(&of)).await.unwrap_or_default();
        // The times of the errors of each account, the newest first.
        let mut times: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        for e in &list {
            times.entry(&e.connection).or_default().push(&e.at);
        }
        let mut best: Option<(&str, &Vec<&str>)> = None;
        for (id, at) in &times {
            if at.len() as i64 >= cfg.min_errors && best.is_none_or(|(_, most)| at.len() > most.len()) {
                best = Some((id, at));
            }
        }
        let (id, at) = best.ok_or("not switched off: no account has enough sign-in errors")?;
        let time = |at: Option<&&str>| at.and_then(|at| parse_rfc3339(at)).unwrap_or(Timestamp::UNIX_EPOCH);
        let span = time(at.first()).duration_since(time(at.last()));
        if span < SignedDuration::from_mins(10) {
            return Err("not switched off: the sign-in errors span less than ten minutes".to_owned());
        }
        let account = self.connection(id).await;
        let key = id.to_owned();
        self.store.run(move |db| db.set_active(&key, false)).await.map_err(|err| format!("switching off failed: {err}"))?;
        let label = account.map(|c| c.label).filter(|label| !label.is_empty()).unwrap_or_else(|| id.to_owned());
        let note = format!("switched off after {} sign-in errors over {}", at.len(), minutes_text(span));
        Ok((format!("{label} ({id})"), note))
    }

    async fn alert_verdict(self: &Arc<Self>, v: &ErrorVerdict, g: &ErrorGroup) {
        let mut lines = vec![
            format!("Provider: {}", provider_name(&v.provider)),
            format!("Error: {}", truncate(&g.message, 200)),
            format!("Errors in 24h: {}", g.count),
        ];
        if !v.reason.is_empty() {
            lines.push(format!("Why: {}", v.reason));
        }
        if !v.note.is_empty() {
            lines.push(format!("Checked: {}", truncate(&v.note, 300)));
        }
        lines.push(format!("By: {}", v.by));
        let path = "#/errors/groups".to_owned();
        if v.applied {
            let what = match v.action.as_str() {
                "blacklist" => "Blacklisted",
                "disable_model" => "Model switched off:",
                _ => "Account switched off:",
            };
            let m = NotifyMsg { title: format!("{what} {}", v.detail), lines, path, ..NotifyMsg::default() };
            return self.notify_and_wait(EVENT_ERROR_ACTION, "", Duration::ZERO, m).await;
        }
        let m = NotifyMsg { title: format!("Error not fixed ({} refused)", v.action), lines, path, ..NotifyMsg::default() };
        let key = format!("unresolved|{}", group_key(&v.provider, &v.signature));
        self.notify_and_wait(EVENT_ERROR_UNRESOLVED, &key, SNOOZE, m).await;
    }

    // ---------- a pass ----------

    /// Judges the groups that are due. It stops at the first failure of the model.
    async fn review_errors(self: &Arc<Self>, ctx: &Ctx) -> Result<usize, ReviewError> {
        let Ok(_alone) = self.err_review.run.try_lock() else { return Err(ReviewError::Running) };
        let cfg = self.error_review_config().await;
        if !cfg.enabled {
            return Ok(0);
        }
        let mut judged = 0;
        for g in self.pending_groups(&cfg).await? {
            judged += usize::from(self.review_error_group(ctx, &cfg, &g).await?);
        }
        Ok(judged)
    }

    /// Tells the channels of a group of errors that grows fast, once in six hours per group.
    async fn alert_bursts(self: &Arc<Self>) {
        let groups = self.error_groups(ErrorFilter { since: hours_ago(1), ..ErrorFilter::default() }).await.unwrap_or_default();
        for g in groups.iter().filter(|g| g.count >= BURST_COUNT) {
            let classes: Vec<_> = g.classes.iter().map(|(class, n)| format!("{class} ×{n}")).collect();
            let lines = vec![
                format!("Error: {}", truncate(&g.message, 200)),
                format!("Classes: {}", classes.join(", ")),
                format!("Models: {}", g.models.as_deref().unwrap_or_default().join(", ")),
            ];
            let title = format!("{} errors in an hour from {}", g.count, provider_name(&g.provider));
            let m = NotifyMsg { title, lines, path: "#/errors/groups".to_owned(), ..NotifyMsg::default() };
            let key = format!("burst|{}", group_key(&g.provider, &g.signature));
            self.notify_and_wait(EVENT_ERROR_BURST, &key, PAUSE_AGAIN, m).await;
        }
    }

    /// Runs the error review and the burst alerts.
    pub async fn error_review_loop(self: Arc<Self>) {
        tokio::time::sleep(Duration::from_secs(120)).await;
        loop {
            self.alert_bursts().await;
            if !self.err_review.is_paused() {
                self.error_review_once().await;
            }
            tokio::time::sleep(REVIEW_EVERY).await;
        }
    }

    /// Runs one pass and records a failure of the model. A pass that runs already is no failure, so it neither pauses
    /// nor alerts.
    async fn error_review_once(self: &Arc<Self>) {
        match self.review_errors(&Ctx::default()).await {
            Ok(0) | Err(ReviewError::Running) => {}
            Ok(judged) => {
                self.err_review.clear_error();
                log!("error review: judged {judged} group(s)");
            }
            Err(ReviewError::Failed(err)) => {
                log!("error review: {err}");
                self.err_review.pause(&err);
                let lines = vec![truncate(&err, 300)];
                let m = NotifyMsg {
                    title: "Error review paused for 10 minutes".into(),
                    lines,
                    path: "#/errors".into(),
                    ..NotifyMsg::default()
                };
                self.notify_and_wait(EVENT_REVIEW_PAUSED, "paused|errors", PAUSE_AGAIN, m).await;
            }
        }
    }

    /// The settings and the state of the review. POST takes settings, those left out keep their value, and
    /// {"run":true} to judge the groups that are due now.
    pub async fn error_review(self: &Arc<Self>, r: &mut Req, w: &mut Writer) {
        let mut judged = None;
        if r.method == hyper::Method::POST {
            let Some(change) = read_object::<ErrorReviewChange>(r, 4 << 10).await else { return w.error(400, "bad json").await };
            let mut c = self.error_review_config().await;
            if let Some(model) = change.model {
                c.model = model.trim().to_owned();
            }
            c.min_errors = change.min_errors.unwrap_or(c.min_errors);
            c.replay = change.replay.unwrap_or(c.replay);
            c.enabled = change.enabled.unwrap_or(c.enabled) && !c.model.is_empty();
            if let Err(err) = self.check_error_review_config(&c).await {
                return w.error(400, err).await;
            }
            let _ = self.store.run(move |db| db.set_setting(SETTING, &gojson::marshal_string(&c))).await;
            if change.run {
                match self.review_errors(&r.ctx).await {
                    Ok(n) => judged = Some(n),
                    Err(err) => return err.write(w).await,
                }
                self.err_review.resume();
            }
        }
        let mut status = self.error_review_status().await;
        if let Some(n) = judged {
            status.insert("judged".to_owned(), n.into());
        }
        w.json(&status).await;
    }

    /// The verdicts of the review, newest first.
    pub async fn error_verdicts(self: &Arc<Self>, _: &mut Req, w: &mut Writer) {
        match self.store.run(|db| db.list_error_verdicts(0)).await {
            Ok(list) => w.json(&object! {"verdicts": list}).await,
            Err(_) => w.error(500, "cannot read verdicts").await,
        }
    }
}

#[cfg(test)]
mod tests {
    use tokio::sync::Semaphore;

    use super::super::driftreview::tests::{Log, add_channel, alerts, chat, post, review_filters, server};
    use super::super::oauth::tests::{api, connect, upstream};
    use super::*;

    const ANTI_CHEAT: &str = r#"{"cause":"unknown field","action":"blacklist","candidates":[{"kind":"field","pattern":"messages"},{"kind":"field","pattern":"foo"},{"kind":"field","pattern":"anti_cheat"}],"reason":"the provider refuses anti_cheat"}"#;
    const REAL_LIMIT: &str = r#"{"cause":"rate limit","action":"ignore","candidates":[],"reason":"a real limit"}"#;
    const EXHAUSTED: &str = r#"{"error":{"message":"Resource has been exhausted (e.g. check quota)."}}"#;

    /// Stores the settings of a review that is on.
    async fn turn_on(api: &Api, replay: bool) {
        let c = json!({"enabled": true, "model": "openrouter/judge", "minErrors": 3, "replay": replay}).to_string();
        api.store.run(move |db| db.set_setting(SETTING, &c)).await.unwrap();
    }

    /// A server with an account of groq and the judge at openrouter. It gives the id of the first one.
    async fn started(groq: &str, judge: &str, telegram: &str) -> (Arc<Api>, String) {
        let api = api(&[("groq", groq), ("openrouter", judge), ("telegram", telegram)]).await;
        let id = connect(&api, "groq", "k").await.id;
        connect(&api, "openrouter", "k2").await;
        (api, id)
    }

    fn error(connection: &str, status: i64, class: &str, message: &str, request: &str) -> UpstreamError {
        UpstreamError {
            at: rfc3339(Timestamp::now()),
            provider: "groq".into(),
            connection: connection.into(),
            model: "m".into(),
            client: "cty".into(),
            endpoint: "chat/completions".into(),
            status,
            class: class.into(),
            signature: format!("{status} {message}"),
            message: message.into(),
            req_body: request.into(),
            quota_left: 0.9,
            ..UpstreamError::default()
        }
    }

    async fn add(api: &Api, times: usize, e: UpstreamError) {
        for _ in 0..times {
            let e = e.clone();
            api.store.run(move |db| db.add_upstream_error(&e)).await.unwrap();
        }
    }

    async fn review(api: &Arc<Api>) -> Result<usize, ReviewError> {
        api.review_errors(&Ctx::default()).await
    }

    /// The verdicts, newest first.
    async fn verdicts(api: &Api) -> Vec<ErrorVerdict> {
        api.store.run(|db| db.list_error_verdicts(0)).await.unwrap()
    }

    /// A provider that answers 429 while the request has this text.
    async fn refusing(text: &'static str) -> (String, Log) {
        server(move |r| if r.body.contains(text) { (429, EXHAUSTED.into()) } else { chat("OK") }).await
    }

    fn system_request(system: &str) -> String {
        json!({"model": "m", "messages": [{"role": "system", "content": system}, {"role": "user", "content": "hi"}]}).to_string()
    }

    #[test]
    fn a_rule_that_a_request_needs_is_protected() {
        for (kind, pattern, protected) in [
            ("field", "request.contents", true),
            ("field", "contents.*.parts.*.text", true),
            ("system", "^", true),
            ("system", r"[\s\S]{2,}", true),
            ("header", "Authorization", true),
            ("header", "x-api-key", true),
            ("header", "Content-Type", true),
            ("header", "host", true),
            ("header", "anthropic-beta", false),
            ("field", "messages.*.cache_control", false),
            ("field", "request.generationConfig.foo", false),
            ("system", "^x-anthropic-billing-header:.*$", false),
            ("schema", "$schema", false),
        ] {
            assert_eq!(is_protected(kind, pattern), protected, "{kind} {pattern}");
        }
    }

    #[test]
    fn a_sketch_keeps_the_ends_of_a_long_request() {
        let turn = json!({"role": "user", "content": "x".repeat(2000)});
        let mut all = vec![turn; 40];
        all.push(json!({"role": "user", "content": "end"}));
        let sketch = sketch_json(&json!({"messages": all, "anti_cheat": 1}).to_string(), 4000);
        assert!(sketch.len() <= 4000, "{}", sketch.len());
        for part in ["anti_cheat", "…(33 more items)…", "…(+1700 chars)", r#""content":"end""#] {
            assert!(sketch.contains(part), "{part}: {sketch}");
        }
        assert_eq!(sketch_json(r#"{"b":1.0,"a":[1,2]}"#, 100), r#"{"a":[1,2],"b":1}"#);
        assert_eq!(sketch_json("no json at all", 7), "no json…");
        // Even the shortest form can be too long.
        let wide: Map<_, _> = (0..500).map(|i| (format!("key{i}"), Value::from("v"))).collect();
        let sketch = sketch_json(&Value::Object(wide).to_string(), 1000);
        assert!(sketch.len() == 1003 && sketch.ends_with('…'));
    }

    #[test]
    fn small_texts() {
        for (seconds, want) in [(600, "10m0s"), (629, "10m0s"), (630, "11m0s"), (3599, "1h0m0s"), (5400, "1h30m0s"), (90_000, "25h0m0s")] {
            assert_eq!(minutes_text(SignedDuration::from_secs(seconds)), want);
        }
        for (kind, pattern, name) in [
            ("field", "a.*.b_c", "b_c"),
            ("field", "a.*", ""),
            ("field", "x", "x"),
            ("schema", "$schema", "$schema"),
            ("system", "a.*b", "a.*b"),
        ] {
            assert_eq!(rule_name(kind, pattern), name);
        }
        for (text, part) in [("so: {\"a\":{}} ok", Some("{\"a\":{}}")), ("} {", None), ("none", None), ("{", None)] {
            assert_eq!(json_part(text), part);
        }
        assert_eq!((truncate("éé", 3).as_str(), truncate("éé", 4).as_str()), ("é…", "éé"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn the_settings() {
        let api = api(&[]).await;
        for (body, status, part) in [
            (r#"{"enabled":true}"#, 200, r#"{"enabled":false,"lastError":"","minErrors":3,"model":"","ready":false,"replay":true}"#),
            (r#"{"model":"typesafe/jev-latest"}"#, 400, "model: a chat model intact serves"),
            (r#"{"minErrors":1001}"#, 400, "minErrors: 1 to 1000"),
            (r#"{"minErrors":0}"#, 400, "minErrors: 1 to 1000"),
            (
                r#"{"enabled":true,"model":" openrouter/judge ","replay":false}"#,
                200,
                r#""enabled":true,"lastError":"","minErrors":3,"model":"openrouter/judge","ready":false,"replay":false"#,
            ),
            (
                r#"{"minErrors":5}"#,
                200,
                r#""enabled":true,"lastError":"","minErrors":5,"model":"openrouter/judge","ready":false,"replay":false"#,
            ),
        ] {
            let (got, text) = post(&api, "/errors/review", body).await;
            assert!(got == status && text.contains(part), "{body}: {got} {text}");
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_rule_is_kept_when_the_replay_proves_it() {
        let ((groq, replays), (judge, asked), (telegram, sent)) = tokio::join!(
            server(|r| if r.body.contains("anti_cheat") { (400, r#"{"error":{"message":"Invalid request"}}"#.into()) } else { chat("OK") }),
            server(|_| chat(ANTI_CHEAT)),
            server(|_| (200, "{}".into())),
        );
        let (api, id) = started(&groq, &judge, &telegram).await;
        add_channel(&api).await;
        turn_on(&api, true).await;
        let request = r#"{"model":"m","anti_cheat":1,"messages":[{"role":"user","content":"hi"}]}"#;
        add(&api, 2, error(&id, 400, REJECTED, "Invalid request", request)).await;
        // Two errors are not enough.
        assert_eq!(review(&api).await, Ok(0));
        add(&api, 1, error(&id, 400, REJECTED, "Invalid request", request)).await;
        let (status, text) = post(&api, "/errors/review", r#"{"run":true}"#).await;
        assert!(status == 200 && text.contains(r#""judged":1"#), "{text}");
        let v = verdicts(&api).await.remove(0);
        assert!(v.applied && v.verified && v.replayed && v.by == "openrouter/judge", "{v:?}");
        assert_eq!((v.action.as_str(), v.detail.as_str()), ("blacklist", "field: anti_cheat"));
        assert_eq!(
            v.note,
            "field messages: the request needs it; field foo: removes nothing from the failing request; field anti_cheat: the request is accepted without it"
        );
        assert_eq!(review_filters(&api).await, ["groq:field:anti_cheat"]);
        // The replay of the request as it was, then without the field. The account and the endpoint are those of the error.
        let bodies: Vec<_> = replays.lock().iter().map(|(_, body)| body.contains("anti_cheat")).collect();
        assert_eq!((bodies, asked.lock().len()), (vec![true, false], 1));
        // The next request of a client goes through.
        let mut r = Req::internal(Ctx::default(), "/v1/chat/completions", request.replace(r#""m""#, r#""groq/m""#));
        let mut w = Writer::memory();
        api.v1(&mut r, &mut w).await;
        assert_eq!((w.status(), replays.lock().last().unwrap().1.contains("anti_cheat")), (200, false));
        // It was judged, so nothing is due.
        assert_eq!(review(&api).await, Ok(0));
        let alerts = alerts(&sent);
        assert!(alerts.len() == 1 && alerts[0].starts_with("🛡 <b>Blacklisted field: anti_cheat</b>\nProvider: "), "{alerts:?}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_group_that_is_over_costs_no_model_call() {
        let ((groq, _), (judge, asked)) = tokio::join!(
            server(|r| if r.body.contains("old_field") { (400, "{}".into()) } else { chat("OK") }),
            server(|_| chat(ANTI_CHEAT)),
        );
        let (api, id) = started(&groq, &judge, "").await;
        turn_on(&api, true).await;
        add(&api, 3, error(&id, 400, REJECTED, "try later", r#"{"model":"m","messages":[]}"#)).await;
        assert_eq!(review(&api).await, Ok(1));
        let v = verdicts(&api).await.remove(0);
        assert_eq!((v.action.as_str(), v.by.as_str(), v.cause.as_str()), ("ignore", "intact", "passing failure"));
        assert_eq!(v.note, "the same request is accepted now (200)");
        // A rule that is in place by now removes the cause.
        let rule =
            Filter { provider: "groq".into(), kind: "field".into(), pattern: "old_field".into(), enabled: true, ..Filter::default() };
        api.put_filter(rule).await.unwrap();
        add(&api, 3, error(&id, 400, REJECTED, "old_field", r#"{"model":"m","old_field":1,"messages":[]}"#)).await;
        assert_eq!(review(&api).await, Ok(1));
        let v = verdicts(&api).await.remove(0);
        assert_eq!((v.cause.as_str(), v.verified, v.applied), ("fixed already", true, false));
        assert!(asked.lock().is_empty());
    }

    /// A replay that fails in another way proves nothing about a rule, and an account that is off sends nothing.
    #[tokio::test(flavor = "current_thread")]
    async fn without_a_replay_the_provider_must_name_the_field() {
        let ((groq, _), (judge, prompts)) = tokio::join!(
            server(|_| (503, "{}".into())),
            server(|_| chat(
                r#"{"action":"blacklist","candidates":[{"kind":"field","pattern":"foo"},{"kind":"header","pattern":"Host"},{"kind":"header","pattern":"x-odd"},{"kind":"field","pattern":"bar"}]}"#
            )),
        );
        let (api, id) = started(&groq, &judge, "").await;
        turn_on(&api, true).await;
        let request = r#"{"model":"m","foo":1,"bar":1,"messages":[]}"#;
        add(&api, 3, error(&id, 400, REJECTED, "bad request", request)).await;
        assert_eq!(review(&api).await, Ok(1));
        let v = verdicts(&api).await.remove(0);
        assert!(!v.applied && !v.replayed);
        assert_eq!(
            v.note,
            "field foo: not checked, and the provider's message does not name it; header Host: the request needs it; \
             header x-odd: not checked, and the provider's message does not name it"
        );
        assert!(prompts.lock()[0].1.contains("the replay failed differently: 503"), "{:?}", prompts.lock());
        add(&api, 3, error("gone", 400, REJECTED, "Unknown name \\\"foo\\\"", request)).await;
        assert_eq!(review(&api).await, Ok(1));
        let v = verdicts(&api).await.remove(0);
        assert_eq!((v.applied, v.verified, v.note.as_str()), (true, false, "field foo: named in the provider's message"));
        assert!(prompts.lock()[1].1.contains("could not replay: the account is gone or off"));
        assert_eq!(review_filters(&api).await, ["groq:field:foo"]);
    }

    /// The text of a key's request can steer the model, so its verdict is stored and nothing acts on it.
    #[tokio::test(flavor = "current_thread")]
    async fn the_traffic_of_a_key_waits_for_the_owner() {
        let answer = r#"{"cause":"unknown field","action":"blacklist","candidates":[{"kind":"field","pattern":"messages.*.cache_control"}],"reason":"named"}"#;
        let ((judge, _), (telegram, sent)) = tokio::join!(server(move |_| chat(answer)), server(|_| (200, "{}".into())));
        let (api, id) = started("", &judge, &telegram).await;
        add_channel(&api).await;
        turn_on(&api, false).await;
        let request = r#"{"model":"m","messages":[{"role":"user","content":"x","cache_control":{}}]}"#;
        let refused = |message: &str| error(&id, 400, REJECTED, message, request);
        add(&api, 3, UpstreamError { client_key_id: "key1".into(), ..refused("cache_control is not allowed") }).await;
        add(&api, 3, UpstreamError { client: INTACT_JOB.into(), ..refused("cache_control is refused") }).await;
        assert_eq!(review(&api).await, Ok(2));
        let all = verdicts(&api).await;
        assert!(all.iter().all(|v| !v.applied && v.note.starts_with("the owner must approve")), "{all:?}");
        assert!(review_filters(&api).await.is_empty());
        let alerts = alerts(&sent);
        assert!(alerts.len() == 2 && alerts[0].starts_with("🛡 <b>Error not fixed (blacklist refused)</b>"), "{alerts:?}");
        add(&api, 3, refused("cache_control is wrong")).await;
        assert_eq!(review(&api).await, Ok(1));
        assert_eq!(review_filters(&api).await, ["groq:field:messages.*.cache_control"]);
    }

    /// Two passes over one group would pay the model twice and file the rule twice. A busy pass is no failure.
    #[tokio::test(flavor = "current_thread")]
    async fn one_pass_runs_at_a_time() {
        let (entered, release) = (Arc::new(Semaphore::new(0)), Arc::new(Semaphore::new(0)));
        let gates = (entered.clone(), release.clone());
        let judge = upstream(move |_| {
            let (entered, release) = gates.clone();
            async move {
                entered.add_permits(1);
                release.acquire().await.unwrap().forget();
                chat(ANTI_CHEAT)
            }
        });
        let (telegram, sent) = server(|_| (200, "{}".into())).await;
        let (api, _) = started("", &judge.await, &telegram).await;
        add_channel(&api).await;
        turn_on(&api, false).await;
        add(&api, 3, error("c1", 400, REJECTED, "Unknown field anti_cheat", r#"{"model":"m","anti_cheat":1,"messages":[]}"#)).await;
        let first = tokio::spawn({
            let api = api.clone();
            async move { review(&api).await }
        });
        entered.acquire().await.unwrap().forget();
        assert_eq!(review(&api).await, Err(ReviewError::Running));
        assert_eq!(post(&api, "/errors/review", r#"{"run":true}"#).await.0, 409);
        api.error_review_once().await;
        assert!(!api.err_review.is_paused() && api.err_review.last_error().is_empty() && alerts(&sent).is_empty());
        release.add_permits(2);
        assert_eq!(first.await.unwrap(), Ok(1));
        assert_eq!((entered.available_permits(), review_filters(&api).await.len(), alerts(&sent).len()), (0, 1, 1));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_failed_model_pauses_the_review() {
        let ((judge, _), (telegram, sent)) = tokio::join!(server(|_| chat("I cannot say.")), server(|_| (200, "{}".into())));
        let (api, _) = started("", &judge, &telegram).await;
        add_channel(&api).await;
        turn_on(&api, false).await;
        add(&api, 3, error("c1", 400, REJECTED, "no", "{}")).await;
        api.error_review_once().await;
        api.error_review_once().await;
        assert!(api.err_review.is_paused() && verdicts(&api).await.is_empty());
        assert_eq!(api.err_review.last_error(), "openrouter/judge answered no verdict: I cannot say.");
        let alerts = alerts(&sent);
        assert!(alerts.len() == 1 && alerts[0].starts_with("🛡 <b>Error review paused for 10 minutes</b>"), "{alerts:?}");
    }

    /// A false 429 on one sentence of the system prompt is found by replays, not by the guess of a model. It is
    /// installed for the traffic of a key too: the rule can only remove text that the provider refuses.
    #[tokio::test(flavor = "current_thread")]
    async fn a_false_429_is_found_by_replay() {
        let system = "You are Codex, an agent based on GPT-5. You and the user share one workspace.\n\n# Personality\n\n\
                      You match the tone of the user. Keep answers short.\nNever run destructive commands without asking.";
        let ((groq, replays), (judge, asked)) = tokio::join!(refusing("Codex, an agent based on GPT-5"), server(|_| chat(REAL_LIMIT)));
        let (api, id) = started(&groq, &judge, "").await;
        turn_on(&api, true).await;
        let request = system_request(system);
        let e = error(&id, 429, FAKE_429, "Resource has been exhausted (e.g. check quota).", &request);
        add(&api, 3, UpstreamError { client_key_id: "key1".into(), ..e }).await;
        assert_eq!(review(&api).await, Ok(1));
        let v = verdicts(&api).await.remove(0);
        assert!(v.applied && v.verified && v.by == "intact" && v.action == "blacklist", "{v:?}");
        assert!(asked.lock().is_empty() && replays.lock().len() <= 17, "{} replays", replays.lock().len());
        assert_eq!(review_filters(&api).await.len(), 1);
        let left = filter::apply(request.as_bytes(), &api.rules_for("groq").await).unwrap();
        let left = String::from_utf8(left).unwrap();
        for kept in ["You and the user share one workspace.", "# Personality", "Keep answers short.", "Never run destructive commands"] {
            assert!(left.contains(kept), "{kept}: {left}");
        }
        assert!(!left.contains("Codex, an agent based on GPT-5"), "{left}");
        // The next pass over the same text finds the rule.
        let mut again = v.clone();
        let groups = api.error_groups(ErrorFilter::default()).await.unwrap();
        let newest = api.store.run(|db| db.get_upstream_error(1)).await.unwrap().unwrap();
        assert!(api.settle_fake_429(&Ctx::default(), &mut again, &groups[0], &newest, &request).await);
        assert_eq!((again.note.as_str(), review_filters(&api).await.len()), ("the rule is already in place", 1));
    }

    /// The request of a coding client is far larger than what one error keeps. The newest full one of each group is
    /// kept apart, so the search still runs on it. A guess that was made before there was one is judged again.
    #[tokio::test(flavor = "current_thread")]
    async fn a_guess_is_judged_again_when_the_request_can_be_replayed() {
        let ((groq, _), (judge, asked)) = tokio::join!(refusing("built on Anthropic's Claude Agent SDK"), server(|_| chat(REAL_LIMIT)));
        let (api, id) = started(&groq, &judge, "").await;
        turn_on(&api, true).await;
        let cut = format!("{}…", "x".repeat(KEPT_REQUEST));
        let e = error(&id, 429, FAKE_429, "Resource has been exhausted (e.g. check quota).", &cut);
        add(&api, 3, e.clone()).await;
        assert_eq!(review(&api).await, Ok(1));
        assert!(!verdicts(&api).await[0].replayed);
        // The times are kept to the second.
        let later = UpstreamError { at: rfc3339(Timestamp::now() + SignedDuration::from_secs(5)), ..e.clone() };
        add(&api, 3, later).await;
        assert_eq!(review(&api).await, Ok(0));
        // The system message comes after 80 KB of history.
        let full = json!({"model": "m", "messages": [
            {"role": "user", "content": "history ".repeat(10 << 10)},
            {"role": "system", "content": "You are a Claude agent, built on Anthropic's Claude Agent SDK. Be brief."},
        ]})
        .to_string();
        api.store.run(move |db| db.save_error_body("groq", &e.signature, 6, &full)).await.unwrap();
        assert_eq!(review(&api).await, Ok(1));
        let all = verdicts(&api).await;
        assert!(all.len() == 2 && all[0].by == "intact" && all[0].applied && asked.lock().len() == 1, "{all:?}");
    }

    /// A shared pool answers 429 fast with the account's credit untouched. The replay fails again and no system text
    /// helps, so the "real limit" of the model stands for a day.
    #[tokio::test(flavor = "current_thread")]
    async fn a_replayed_limit_is_left_alone_for_a_day() {
        let ((groq, _), (judge, asked)) =
            tokio::join!(server(|_| (429, r#"{"error":{"message":"Provider returned error"}}"#.into())), server(|_| chat(REAL_LIMIT)));
        let (api, id) = started(&groq, &judge, "").await;
        turn_on(&api, true).await;
        let e = error(&id, 429, FAKE_429, "Provider returned error", &system_request("Be brief."));
        add(&api, 3, e.clone()).await;
        assert_eq!(review(&api).await, Ok(1));
        let v = verdicts(&api).await.remove(0);
        assert!(v.action == "ignore" && v.replayed && !v.applied, "{v:?}");
        assert!(asked.lock()[0].1.contains("the same request fails again: 429 Provider returned error"));
        let at = |hours: i64| rfc3339(Timestamp::now() + SignedDuration::from_secs(hours * 3600 + 5));
        add(&api, 3, UpstreamError { at: at(0), ..e }).await;
        assert_eq!((review(&api).await, asked.lock().len()), (Ok(0), 1));
        let group = api.error_groups(ErrorFilter::default()).await.unwrap().remove(0);
        let cfg = api.error_review_config().await;
        let day_ago = ErrorVerdict { at: at(-25), ..v.clone() };
        let acted = ErrorVerdict { applied: true, action: "blacklist".into(), ..v.clone() };
        for (v, due) in [(day_ago, true), (acted, true), (ErrorVerdict { applied: true, ..v }, false)] {
            assert_eq!(api.is_due_again(&cfg, &group, &v).await, due, "{v:?}");
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_model_is_switched_off_only_when_the_provider_says_so() {
        let api = api(&[]).await;
        api.store.run(|db| db.sync_models("groq", &["m".to_owned()], true, None)).await.unwrap();
        let group = |status: i64, models: &[&str]| ErrorGroup {
            provider: "groq".into(),
            status,
            models: Some(models.iter().map(|m| (*m).to_owned()).collect()),
            ..ErrorGroup::default()
        };
        let says = |message: &str| UpstreamError { message: message.into(), ..UpstreamError::default() };
        for (g, message, want) in [
            (group(404, &["m", "n"]), "no such model", Err("not switched off: the errors are on several models")),
            (group(404, &[]), "no such model", Err("not switched off: the errors are on several models")),
            (group(500, &["m"]), "no such model", Err("not switched off: status 500 does not say the model is gone")),
            (group(404, &["m"]), "not found", Err("not switched off: the provider's message does not speak of the model")),
            (group(404, &["other"]), "no such model", Err("not switched off: other is not in the model table")),
            (group(404, &["m"]), "No such MODEL", Ok("m")),
            // A level variant is a row of its base.
            (group(400, &["m-high"]), "no such model", Ok("m")),
        ] {
            assert_eq!(api.disable_model(&g, &says(message)).await.as_deref().map_err(String::as_str), want, "{message}");
            let off = api.store.run(|db| db.inactive_models("groq")).await;
            assert_eq!(off.iter().any(|m| m == "m"), want.is_ok());
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn an_account_is_switched_off_after_ten_minutes_of_sign_in_errors() {
        let api = api(&[]).await;
        let [one, two] = [connect(&api, "groq", "k1").await.id, connect(&api, "groq", "k2").await.id];
        let cfg = ErrorReviewConfig { min_errors: 3, ..ErrorReviewConfig::default() };
        let g = ErrorGroup { provider: "groq".into(), signature: "401 no".into(), ..ErrorGroup::default() };
        let at = |id: &str, minutes: i64| UpstreamError {
            at: rfc3339(Timestamp::now() - SignedDuration::from_mins(minutes)),
            ..error(id, 401, AUTH, "no", "")
        };
        let is_active = async |id: &str| api.connection(id).await.unwrap().is_active;
        for minutes in [30, 20] {
            add(&api, 1, at(&one, minutes)).await;
        }
        assert_eq!(api.disable_account(&g, &cfg).await.unwrap_err(), "not switched off: no account has enough sign-in errors");
        for minutes in [9, 5, 1, 0] {
            add(&api, 1, at(&two, minutes)).await;
        }
        assert_eq!(api.disable_account(&g, &cfg).await.unwrap_err(), "not switched off: the sign-in errors span less than ten minutes");
        assert!(is_active(&one).await && is_active(&two).await);
        for minutes in [25, 18, 15] {
            add(&api, 1, at(&one, minutes)).await;
        }
        let (detail, note) = api.disable_account(&g, &cfg).await.unwrap();
        assert_eq!((detail, note.as_str()), (format!("P ({one})"), "switched off after 5 sign-in errors over 15m0s"));
        assert!(!is_active(&one).await && is_active(&two).await);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_burst_alerts_once() {
        let (telegram, sent) = server(|_| (200, "{}".into())).await;
        let api = api(&[("telegram", &telegram)]).await;
        add_channel(&api).await;
        add(&api, 19, error("c", 429, "rate_limit", "slow down", "")).await;
        api.alert_bursts().await;
        assert!(alerts(&sent).is_empty());
        add(&api, 1, error("c", 429, FAKE_429, "slow down", "")).await;
        api.alert_bursts().await;
        api.alert_bursts().await;
        let alerts = alerts(&sent);
        assert!(
            alerts.len() == 1 && alerts[0].contains(" errors in an hour from ") && alerts[0].ends_with("rate_limit ×19\nModels: m"),
            "{alerts:?}"
        );
    }

    /// The model sees the system prompt as sentences: a false 429 is most often one of them.
    #[tokio::test(flavor = "current_thread")]
    async fn the_facts_of_a_group() {
        let api = api(&[]).await;
        let request = system_request("You are Codex, an agent based on GPT-5. Be brief.");
        let e = UpstreamError { resp_body: "r".repeat(3000), ..error("c", 429, FAKE_429, "no", &request) };
        let g = ErrorGroup { provider: "groq".into(), status: 429, count: 3, ..ErrorGroup::default() };
        let facts = api.error_facts(&g, &e, &request, "not replayed").await;
        assert_eq!(facts["system_prompt_sentences"], json!(["You are Codex, an agent based on GPT-5.", "Be brief."]));
        assert_eq!((facts["answer"].as_str().unwrap().len(), &facts["models"]), (2003, &Value::Null));
        assert_eq!((facts["request_sent"].as_str(), &facts["quota_left_at_newest"]), (Some(request.as_str()), &float(0.9)));
        assert!(PROMPT.contains("system_prompt_sentences"));
    }
}
