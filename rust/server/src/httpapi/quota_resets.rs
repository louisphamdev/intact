//! The resets that an account can spend on its own quota, and the claim that spends one.
//!
//! A reset is scarce and a claim cannot be undone. So a claim runs alone per account, reads the resets again first, and
//! one with an unknown outcome blocks every other claim of the same reset until a later read shows what became of it.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::time::Instant;

use super::Api;
use super::auth::SESSION_COOKIE;
use super::ctx::Ctx;
use super::http::{BodyError, Req, Writer};
use super::quota_providers::{CLAUDE_API, CODEX_API, ReadError, as_claude, as_codex, fetch_object, jnum};
use intact_core::gojson::{self, null_is_zero, text};
use intact_core::log;
use intact_core::net::Call;
use intact_core::util::{Mutex, head, quote};
use intact_parts::provider;
use intact_store::{Connection, parse_rfc3339};

// ---------- the resets of an account ----------

/// One reset that an account can spend.
#[derive(Clone, Default, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QuotaReset {
    /// "weekly", "grant:<id>" or "credit:<id>".
    pub id: String,
    /// weekly, grant or credit.
    pub kind: &'static str,
    pub title: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub description: String,
    /// The windows that it empties.
    pub clears: Vec<String>,
    pub left: i64,
    pub total: i64,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub valid_from: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub expires_at: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub next_at: String,
    /// Exactly when `blocked` is empty.
    pub usable: bool,
    /// Why it cannot be spent now.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub blocked: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub status: String,
}

impl QuotaReset {
    /// Blocks the reset with the first reason that holds.
    fn unless<const N: usize>(self, reasons: [(bool, &str); N]) -> Self {
        let blocked = reasons.into_iter().find(|(holds, _)| *holds).map_or("", |(_, why)| why);
        Self { usable: blocked.is_empty(), blocked: blocked.to_owned(), ..self }
    }
}

/// Gives each reset of a list its id. One that has none, or the id of an earlier one, is named by its place in the list.
struct RowIds {
    kind: &'static str,
    upper: bool,
    seen: HashSet<String>,
}

impl RowIds {
    fn new(kind: &'static str, upper: bool) -> Self {
        Self { kind, upper, seen: HashSet::new() }
    }

    /// The id, and whether it is a bad one that cannot be claimed.
    fn next(&mut self, index: usize, id: &str) -> (String, bool) {
        if id.is_empty() || !self.seen.insert(id.to_owned()) {
            return (format!("bad:{}", index + 1), true);
        }
        let plain =
            |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-') || self.upper && b.is_ascii_uppercase();
        (format!("{}:{id}", self.kind), id.len() > 128 || !id.bytes().all(plain))
    }
}

fn whole(v: &Value) -> i64 {
    jnum(v).unwrap_or(0.0).max(0.0) as i64
}

fn is_before(now: Timestamp, at: &Value) -> bool {
    parse_rfc3339(text(at)).is_some_and(|at| now < at)
}

fn is_past(now: Timestamp, at: &Value) -> bool {
    parse_rfc3339(text(at)).is_some_and(|at| now >= at)
}

fn claude_window(name: &str) -> String {
    match name {
        "five_hour" => "5h".into(),
        "seven_day" => "7d".into(),
        _ => name.strip_prefix("seven_day_").map_or_else(|| name.to_owned(), |model| format!("7d {model}")),
    }
}

/// The resets in a Claude usage answer: the weekly one (juniper_tide) and the grants (cedar_ember).
pub fn claude_reset_rows(usage: &Value, now: Timestamp) -> Vec<QuotaReset> {
    let mut rows = Vec::new();
    let refused = |block: &Value| (block["eligible"] == false, format!("ineligible:{}", text(&block["ineligible_reason"])));

    let weekly = &usage["juniper_tide"];
    if weekly.is_object() {
        let (ineligible, why) = refused(weekly);
        let (available, next_at) = (weekly["available"] == true, text(&weekly["next_available_at"]));
        let row = QuotaReset {
            id: "weekly".into(),
            kind: "weekly",
            title: "5-hour limit reset".into(),
            clears: vec!["5h".into()],
            left: available.into(),
            total: whole(&weekly["resets_per_week"]),
            next_at: next_at.into(),
            ..Default::default()
        };
        rows.push(row.unless([(ineligible, &why), (!available && !next_at.is_empty(), "used"), (!available, "not_at_limit")]));
    }

    let grants = &usage["cedar_ember"];
    let (ineligible, why) = refused(grants);
    let cooldown = is_before(now, &grants["cooldown_until"]);
    let mut ids = RowIds::new("grant", false);
    for (i, grant) in grants["grants"].as_array().into_iter().flatten().enumerate().filter(|(_, grant)| grant.is_object()) {
        let (id, bad_id) = ids.next(i, text(&grant["id"]));
        let title = Some(text(&grant["label"])).filter(|label| !label.is_empty()).unwrap_or("Grant");
        let clears = grant["clears"].as_array().into_iter().flatten().filter_map(Value::as_str);
        let left = whole(&grant["resets_left"]);
        let row = QuotaReset {
            id,
            kind: "grant",
            title: head(title, 200).into(),
            clears: clears.map(|name| head(&claude_window(name), 40).to_owned()).collect(),
            left,
            total: whole(&grant["resets_total"]),
            valid_from: text(&grant["starts_at"]).into(),
            expires_at: text(&grant["ends_at"]).into(),
            ..Default::default()
        };
        rows.push(row.unless([
            (bad_id, "bad_id"),
            (ineligible, &why),
            (cooldown, "cooldown"),
            (grant["paused"] == true, "paused"),
            (is_before(now, &grant["starts_at"]), "not_started"),
            (is_past(now, &grant["ends_at"]), "expired"),
            (left == 0, "used"),
            (grant["usable_now"] != true, "not_at_limit"),
        ]));
    }
    rows
}

/// The resets in the credits answer of Codex. `windows` are the rolling windows of the account, which a credit empties.
pub fn codex_reset_rows(credits: &Value, now: Timestamp, windows: &[&str]) -> Vec<QuotaReset> {
    let windows = if windows.is_empty() { &["5h", "7d"] } else { windows };
    let clears: Vec<String> = windows.iter().map(|name| head(name, 40).to_owned()).collect();
    let mut ids = RowIds::new("credit", true);
    let credits = credits["credits"].as_array().into_iter().flatten().enumerate().filter(|(_, credit)| credit.is_object());
    let rows = credits.map(|(i, credit)| {
        let (id, bad_id) = ids.next(i, text(&credit["id"]));
        let or = |name: &str, default, max| head(Some(text(&credit[name])).filter(|s| !s.is_empty()).unwrap_or(default), max).to_owned();
        let status = text(&credit["status"]);
        let row = QuotaReset {
            id,
            kind: "credit",
            title: or("title", "Full reset", 200),
            description: or("description", "Reset your current usage limits", 1000),
            clears: clears.clone(),
            left: (status == "available").into(),
            total: 1,
            valid_from: text(&credit["granted_at"]).into(),
            expires_at: text(&credit["expires_at"]).into(),
            status: status.into(),
            ..Default::default()
        };
        row.unless([
            (bad_id, "bad_id"),
            (is_past(now, &credit["expires_at"]), "expired"),
            (status == "redeeming", "in_progress"),
            (status == "redeemed", "used"),
            (status != "available", "unknown_status"),
        ])
    });
    rows.collect()
}

// ---------- the claim at the provider ----------

pub fn is_uuid(text: &str) -> bool {
    let parts: Vec<&str> = text.split('-').collect();
    parts.iter().map(|part| part.len()).eq([8, 4, 4, 4, 12]) && parts.iter().all(|part| part.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// What became of a claim.
#[derive(Debug, Default)]
struct Claim {
    /// reset, not_needed, spent, not_allowed, failed or unknown.
    outcome: &'static str,
    code: String,
    message: String,
}

impl Claim {
    fn new(outcome: &'static str, code: &str, message: &str) -> Self {
        Self { outcome, code: code.to_owned(), message: message.to_owned() }
    }

    /// The outcome of a claim that got no good answer. Only a status that says so proves that nothing was spent.
    fn refused(err: &ReadError) -> Self {
        match err.status {
            401 | 403 | 429 => Self::new("failed", &err.status.to_string(), &err.to_string()),
            _ => Self::new("unknown", "", &err.to_string()),
        }
    }
}

impl Api {
    /// Keeps the Claude organization of an account, or forgets it with "".
    pub async fn set_claude_org(&self, connection: &str, org: &str) -> intact_store::Result<()> {
        let (id, meta) = (connection.to_owned(), BTreeMap::from([("claudeOrgId".to_owned(), org.to_owned())]));
        self.store.run(move |db| db.set_meta(&id, &meta)).await
    }

    /// The Claude organization of an account: the one that is stored, else the one in its profile.
    async fn claude_org(&self, ctx: &Ctx, c: &Connection, token: &str) -> Result<String, ReadError> {
        let stored = self.connection(&c.id).await.and_then(|c| c.meta.get("claudeOrgId").cloned());
        if let Some(org) = stored.filter(|org| is_uuid(org)) {
            return Ok(org);
        }
        let base = self.overridden("claude").unwrap_or_else(|| CLAUDE_API.into());
        let ctx = ctx.detached().within(Duration::from_secs(20));
        let profile = fetch_object(&ctx, as_claude(Call::get(format!("{base}/api/oauth/profile")), token)).await?;
        let org = text(&profile["organization"]["uuid"]);
        if !is_uuid(org) {
            return Err(format!("profile organization.uuid {} is not a valid UUID", quote(org)).into());
        }
        if let Err(err) = self.set_claude_org(&c.id, org).await {
            log!("store claudeOrgId for {}: {err}", c.id);
        }
        Ok(org.to_owned())
    }

    async fn claim_claude(&self, ctx: &Ctx, c: &Connection, token: &str, row: &QuotaReset, request: &str) -> Claim {
        let org = match self.claude_org(ctx, c, token).await {
            Ok(org) => org,
            // No claim was sent.
            Err(err) => return Claim::new("failed", if err.status == 401 { "401" } else { "" }, &err.to_string()),
        };
        let body = match row.id.strip_prefix("grant:") {
            Some(grant) => json!({"program": "cedar_ember", "grant_id": grant, "request_id": request}),
            None => json!({"program": "juniper_tide"}),
        };
        let base = self.overridden("claude").unwrap_or_else(|| CLAUDE_API.into());
        let call = Call::post_json(format!("{base}/api/organizations/{org}/reset_rate_limits"), &body);
        let answer = match fetch_object(&ctx.detached().within(CLAIM_TIMEOUT), as_claude(call, token)).await {
            Ok(answer) => answer,
            Err(err) => {
                if matches!(err.status, 403 | 404) {
                    // The stored organization may be the wrong one.
                    let _ = self.set_claude_org(&c.id, "").await;
                }
                let claim = Claim::refused(&err);
                return if err.status == 404 { Claim { code: "404".into(), ..claim } } else { claim };
            }
        };
        let result = text(&answer["result"]);
        let outcome = match result {
            "reset" => "reset",
            "not_limited" => "not_needed",
            "already_used" => "spent",
            "ineligible" | "cooldown" => "not_allowed",
            _ => "unknown",
        };
        Claim::new(outcome, result, text(&answer["reason"]))
    }

    async fn claim_codex(&self, ctx: &Ctx, token: &str, row: &QuotaReset, request: &str) -> Claim {
        let base = self.overridden("codex").unwrap_or_else(|| CODEX_API.into());
        let credit = row.id.strip_prefix("credit:").unwrap_or(&row.id);
        let body = json!({"redeem_request_id": request, "credit_id": credit});
        let call = Call::post_json(format!("{base}/backend-api/wham/rate-limit-reset-credits/consume"), &body);
        let answer = match fetch_object(&ctx.detached().within(CLAIM_TIMEOUT), as_codex(call, token)).await {
            Ok(answer) => answer,
            Err(err) => return Claim::refused(&err),
        };
        let code = text(&answer["code"]);
        let outcome = match code {
            "reset" => "reset",
            "nothing_to_reset" => "not_needed",
            "already_redeemed" | "no_credit" => "spent",
            _ => "unknown",
        };
        Claim::new(outcome, code, "")
    }
}

// ---------- the route ----------

const CLAIM_TIMEOUT: Duration = Duration::from_secs(25);
/// How long a provider may take to show a claim in its answers.
const SETTLE: Duration = Duration::from_secs(60);
const DONE_TTL: Duration = Duration::from_secs(15 * 60);

/// An account, and a reset or a request of it.
type Key = (String, String);

#[derive(Default)]
pub struct ClaimTables(Mutex<Tables>);

#[derive(Default)]
struct Tables {
    /// The claims without a known outcome, by reset.
    unknown: HashMap<Key, Unknown>,
    /// The resets that were just spent: what was left before.
    hold: HashMap<Key, (i64, Instant)>,
    /// The outcomes, by request.
    done: HashMap<Key, (&'static str, Instant)>,
}

struct Unknown {
    request: String,
    at: Instant,
    /// What was left before the claim.
    left: i64,
}

impl Tables {
    /// What was left before an unknown claim that this request repeats, or why this request may not claim.
    fn admit(&mut self, reset: &Key, request: &Key) -> Result<Option<i64>, Value> {
        self.done.retain(|_, (_, at)| at.elapsed() <= DONE_TTL);
        if let Some((outcome, _)) = self.done.get(request) {
            return Err(json!({"error": "already_done", "outcome": outcome}));
        }
        match self.unknown.get(reset) {
            Some(unknown) if unknown.request != request.1 || unknown.at.elapsed() < SETTLE => {
                Err(json!({"error": "unknown_pending", "requestId": unknown.request}))
            }
            unknown => Ok(unknown.map(|u| u.left)),
        }
    }

    /// Whether this reset was spent a moment ago and the provider does not show it yet.
    fn is_held(&mut self, reset: &Key, row: Option<&QuotaReset>) -> bool {
        let held = self.hold.get(reset).is_some_and(|(left, at)| !row.is_some_and(|row| row.left < *left) && at.elapsed() < SETTLE);
        if !held {
            self.hold.remove(reset);
        }
        held
    }

    fn finish(&mut self, reset: &Key, request: &Key, outcome: &'static str) {
        self.unknown.remove(reset);
        self.done.insert(request.clone(), (outcome, Instant::now()));
    }

    fn record(&mut self, reset: Key, request: &Key, outcome: &'static str, left: i64) {
        match outcome {
            // The request may be sent again, and an unknown claim of before stays unknown.
            "failed" => {}
            "unknown" => {
                self.unknown.insert(reset, Unknown { request: request.1.clone(), at: Instant::now(), left });
            }
            _ => {
                self.finish(&reset, request, outcome);
                if outcome == "reset" {
                    self.hold.insert(reset, (left, Instant::now()));
                }
            }
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClaimBody {
    #[serde(default, deserialize_with = "null_is_zero")]
    reset_id: String,
    #[serde(default, deserialize_with = "null_is_zero")]
    request_id: String,
}

async fn conflict(w: &mut Writer, body: &Value) {
    w.set("Content-Type", "application/json");
    w.write_header(409);
    let _ = w.write(&gojson::marshal(body)).await;
}

async fn blocked(w: &mut Writer, why: &str) {
    conflict(w, &json!({"error": why, "blocked": why})).await;
}

impl Api {
    /// Spends one reset of an account. Only a person who is signed in to the dashboard can do it.
    pub async fn claim_reset(self: &Arc<Self>, r: &mut Req, w: &mut Writer) {
        let signed_in = self.auth.as_ref().is_some_and(|auth| r.cookie(SESSION_COOKIE).is_some_and(|session| auth.valid_session(&session)));
        if !signed_in {
            return w.error(403, "claims need sign-in").await;
        }
        if !matches!(r.header("Sec-Fetch-Site").as_str(), "" | "same-origin") {
            return w.error(403, "cross-site request refused").await;
        }
        if !r.header("Content-Type").starts_with("application/json") {
            return w.error(400, "Content-Type must be application/json").await;
        }
        let Some(c) = self.connection(r.var("id")).await.filter(|c| c.is_active) else {
            return w.error(404, "unknown connection").await;
        };
        let is_claude = match provider::base(&c.provider).as_str() {
            "claude" => true,
            "codex" => false,
            _ => return w.error(404, "provider has no claimer").await,
        };
        let body = match r.read_body(4 << 10).await {
            Ok(body) => gojson::parse_first::<Option<ClaimBody>>(&body),
            Err(BodyError::TooBig) => Err("http: request body too large".into()),
            Err(BodyError::Broken) => Err("unexpected EOF".into()),
        };
        let (reset_id, request_id) = match body {
            Ok(body) => body.map(|body| (body.reset_id, body.request_id)).unwrap_or_default(),
            Err(err) => return w.error(400, &format!("bad json body: {err}")).await,
        };
        if !(1..=200).contains(&reset_id.len()) {
            return w.error(400, "resetId must be 1-200 characters").await;
        }
        let plain = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-');
        if !(1..=64).contains(&request_id.len()) || !request_id.bytes().all(plain) {
            return w.error(400, "invalid requestId format").await;
        }

        let Some(_alone) = self.claim_locks.try_lock(&c.id) else {
            return conflict(w, &json!({"error": "claim_in_progress"})).await;
        };
        let (reset, request) = ((c.id.clone(), reset_id.clone()), (c.id.clone(), request_id.clone()));
        let admitted = self.claims.0.lock().admit(&reset, &request);
        let left_before = match admitted {
            Ok(left) => left,
            Err(why) => return conflict(w, &why).await,
        };

        let fresh = self.fresh_quota(&r.ctx, &c).await.ok().filter(|fresh| fresh.resets_error.is_empty());
        // Claude leaves a block out when it cannot say, and that must not read as "spent".
        let told = |fresh: &super::quota::AccountQuota| {
            !(is_claude && (reset_id == "weekly" && !fresh.has_juniper_tide || reset_id.starts_with("grant:") && !fresh.has_cedar_ember))
        };
        let Some(fresh) = fresh.filter(told) else {
            return w.error(503, "cannot read resets now").await;
        };
        let row = fresh.resets.iter().find(|row| row.id == reset_id);

        // Fewer resets than before the unknown claim: it was the one that spent it.
        let went_down = |left: i64| row.is_none_or(|row| row.left < left && (row.kind != "weekly" || !row.next_at.is_empty()));
        if left_before.is_some_and(went_down) {
            self.claims.0.lock().finish(&reset, &request, "likely_spent");
            return w.json(&json!({"outcome": "likely_spent", "requestId": request_id})).await;
        }
        let held = self.claims.0.lock().is_held(&reset, row);
        if held {
            return blocked(w, "just_reset").await;
        }
        let Some(row) = row else { return blocked(w, "not_found").await };
        if !row.usable {
            return blocked(w, &row.blocked).await;
        }

        log!("claim sent: connection={} resetId={reset_id} requestId={request_id}", c.id);
        let Ok(token) = self.secret_for(&r.ctx.detached().within(Duration::from_secs(20)), &c.id).await else {
            return w.error(503, "cannot read connection token").await;
        };
        let claim = if is_claude {
            self.claim_claude(&r.ctx, &c, &token, row, &request_id).await
        } else {
            self.claim_codex(&r.ctx, &token, row, &request_id).await
        };
        if claim.outcome == "failed" && claim.code == "401" {
            let (api, id) = (Arc::clone(self), c.id.clone());
            tokio::spawn(async move { api.force_refresh(&Ctx::default(), &id, &token).await });
        }
        let Claim { outcome, code, message } = claim;
        log!("claim outcome: connection={} resetId={reset_id} requestId={request_id} outcome={outcome} providerCode={code}", c.id);

        self.quota.invalidate(&c.id);
        self.claims.0.lock().record(reset, &request, outcome, row.left);

        let mut answer = vec![
            ("outcome", gojson::marshal(outcome)),
            ("providerCode", gojson::marshal(&code)),
            ("message", gojson::marshal(&message)),
            ("requestId", gojson::marshal(&request_id)),
        ];
        if outcome == "reset"
            && let Ok(quota) = self.fresh_quota(&r.ctx, &c).await
        {
            answer.push(("quota", gojson::marshal(&quota)));
        }
        w.json(&gojson::object_of(answer)).await;
    }
}

#[cfg(test)]
mod tests {
    use hyper::Method;
    use serde_json::json;

    use super::*;
    use crate::httpapi::oauth::tests::{connect, signed_in_api, upstream};

    const ORG: &str = "11111111-2222-3333-4444-555555555555";

    fn now() -> Timestamp {
        "2026-09-23T12:00:00Z".parse().unwrap()
    }

    /// Each row as "id left/total blocked".
    fn shown(rows: &[QuotaReset]) -> Vec<String> {
        assert!(rows.iter().all(|row| row.usable == row.blocked.is_empty()));
        rows.iter().map(|row| format!("{} {}/{} {}", row.id, row.left, row.total, row.blocked)).collect()
    }

    #[test]
    fn the_weekly_reset_says_why_it_is_blocked() {
        assert!(claude_reset_rows(&json!({"juniper_tide": null}), now()).is_empty());
        for (block, want) in [
            (json!({"eligible": true, "available": true, "resets_per_week": 1}), "weekly 1/1 "),
            (json!({"available": true, "resets_per_week": -2}), "weekly 1/0 "),
            (json!({"eligible": false, "available": true, "ineligible_reason": "surface"}), "weekly 1/0 ineligible:surface"),
            (json!({"available": false, "next_available_at": "2026-09-28T00:00:00Z"}), "weekly 0/0 used"),
            (json!({}), "weekly 0/0 not_at_limit"),
        ] {
            assert_eq!(shown(&claude_reset_rows(&json!({"juniper_tide": block}), now())), [want]);
        }
    }

    #[test]
    fn a_grant_says_why_it_is_blocked() {
        let (past, future) = ("2026-09-20T00:00:00Z", "2026-09-30T00:00:00Z");
        let long = "a".repeat(129);
        let grants = json!([
            {"id": "ok", "label": "Standard", "resets_total": 5, "resets_left": "3", "starts_at": past, "ends_at": future,
             "clears": ["five_hour", 1, "seven_day", "seven_day_opus", "x"], "usable_now": true},
            {"id": "paused", "resets_left": 2, "paused": true, "starts_at": future},
            {"id": "later", "resets_left": 2, "starts_at": future, "ends_at": past},
            {"id": "over", "resets_left": 2, "ends_at": "2026-09-23T12:00:00Z"}, {"id": "none", "usable_now": true},
            {"id": "idle", "resets_left": 1},
            {"id": "UPPER", "resets_left": 1, "usable_now": true}, {"id": "ok", "resets_left": 1}, {"resets_left": -1}, null, {"id": long},
        ]);
        let rows = claude_reset_rows(&json!({"cedar_ember": {"grants": grants}}), now());
        let want = [
            "grant:ok 3/5 ",
            "grant:paused 2/0 paused",
            "grant:later 2/0 not_started",
            "grant:over 2/0 expired",
            "grant:none 0/0 used",
            "grant:idle 1/0 not_at_limit",
            "grant:UPPER 1/0 bad_id",
            "bad:8 1/0 bad_id",
            "bad:9 0/0 bad_id",
            &format!("grant:{long} 0/0 bad_id"),
        ];
        assert_eq!(shown(&rows), want);
        assert_eq!(
            (rows[0].title.as_str(), rows[1].title.as_str(), rows[0].clears.join(",")),
            ("Standard", "Grant", "5h,7d,7d opus,x".into())
        );
        for (block, why) in [
            (json!({"eligible": false, "ineligible_reason": "not_subscribed", "cooldown_until": future}), "ineligible:not_subscribed"),
            (json!({"cooldown_until": future}), "cooldown"),
            (json!({"cooldown_until": past}), ""),
        ] {
            let mut block = block;
            block["grants"] = json!([{"id": "g", "resets_left": 1, "usable_now": true}]);
            assert_eq!(shown(&claude_reset_rows(&json!({"cedar_ember": block}), now())), [format!("grant:g 1/0 {why}")]);
        }
    }

    #[test]
    fn a_credit_says_why_it_is_blocked() {
        let future = "2026-10-01T00:00:00Z";
        let credits = json!({"credits": [
            {"id": "Credit-1", "status": "available", "granted_at": "2026-09-01T00:00:00Z", "expires_at": future,
             "title": "One", "description": "Desc"},
            {"id": "b", "status": "redeeming", "expires_at": future}, {"id": "c", "status": "redeemed"},
            {"id": "d", "status": "available", "expires_at": "2026-09-01T00:00:00Z"},
            {"id": "e", "status": "odd"}, {"id": "a/b", "status": "available"}, {"id": "e", "status": "available"}, "x",
        ]});
        let rows = codex_reset_rows(&credits, now(), &[]);
        let want = [
            "credit:Credit-1 1/1 ",
            "credit:b 0/1 in_progress",
            "credit:c 0/1 used",
            "credit:d 1/1 expired",
            "credit:e 0/1 unknown_status",
            "credit:a/b 1/1 bad_id",
            "bad:7 1/1 bad_id",
        ];
        assert_eq!(shown(&rows), want);
        assert_eq!(
            (rows[0].description.as_str(), rows[1].title.as_str(), rows[1].description.as_str()),
            ("Desc", "Full reset", "Reset your current usage limits")
        );
        assert_eq!(
            (rows[0].clears.join(","), codex_reset_rows(&credits, now(), &["5h"])[0].clears.join(",")),
            ("5h,7d".into(), "5h".into())
        );
        let first = concat!(
            r#"{"id":"credit:Credit-1","kind":"credit","title":"One","description":"Desc","clears":["5h","7d"],"left":1,"total":1,"#,
            r#""validFrom":"2026-09-01T00:00:00Z","expiresAt":"2026-10-01T00:00:00Z","usable":true,"status":"available"}"#,
        );
        assert_eq!(gojson::marshal_string(&rows[0]), first);
    }

    /// What the test provider answers, and the calls that it got except the reads of the quota.
    #[derive(Default)]
    struct Provider {
        usage: Mutex<Value>,
        /// The answer to a claim.
        claim: Mutex<(u16, Value)>,
        profile: Mutex<(u16, Value)>,
        calls: Mutex<Vec<String>>,
    }

    impl Provider {
        fn answer(&self, status: u16, body: Value) {
            *self.claim.lock() = (status, body);
        }

        fn grant(&self, left: i64) {
            *self.usage.lock() =
                json!({"cedar_ember": {"grants": [{"id": "g1", "resets_left": left, "resets_total": 3, "usable_now": true}]}});
        }

        fn credit(&self, status: &str) {
            let credits = json!([{"id": "c1", "status": status}]);
            *self.usage.lock() = json!({"rate_limit_reset_credits": {"available_count": 1}, "credits": credits});
        }

        fn claims(&self) -> usize {
            self.calls.lock().iter().filter(|call| !call.contains("/profile")).count()
        }
    }

    /// A server with one account at the test provider.
    async fn account(provider: &'static str) -> (Arc<Api>, Connection, Arc<Provider>) {
        let fake = Arc::new(Provider::default());
        fake.answer(200, json!({"result": "reset", "reason": "ok", "code": "reset"}));
        *fake.profile.lock() = (200, json!({"organization": {"uuid": ORG}}));
        let seen_by = fake.clone();
        let url = upstream(move |seen| {
            let fake = seen_by.clone();
            async move {
                if seen.path.ends_with("/usage") || seen.path.ends_with("/rate-limit-reset-credits") {
                    let usage = fake.usage.lock().clone();
                    return if usage["down"] == seen.path { (500, "down".into()) } else { (200, usage.to_string()) };
                }
                fake.calls.lock().push(format!("{} {}", seen.path, seen.body));
                let answer = if seen.path.ends_with("/profile") { &fake.profile } else { &fake.claim };
                let (status, body) = answer.lock().clone();
                (status, body.to_string())
            }
        })
        .await;
        let api = signed_in_api(&[(provider, &url)]).await;
        let c = connect(&api, provider, "token-x").await;
        (api, c, fake)
    }

    fn request(api: &Api, connection: &str, body: &str) -> Req {
        let mut r = Req::internal(Ctx::default(), "/quota/x/reset", body.to_owned());
        r.method = Method::POST;
        r.vars = vec![("id", connection.to_owned())];
        let session = api.auth.as_ref().map(|auth| auth.issue_session()).unwrap_or_default();
        intact_core::net::set_header(&mut r.headers, "Cookie", &format!("{SESSION_COOKIE}={session}"));
        r
    }

    async fn send(api: &Arc<Api>, mut r: Req) -> (u16, Value) {
        let mut w = Writer::memory();
        api.claim_reset(&mut r, &mut w).await;
        (w.status(), gojson::parse(w.body()).unwrap())
    }

    /// Claims, and returns the status with the outcome or the error.
    async fn claim(api: &Arc<Api>, c: &Connection, reset: &str, request_id: &str) -> (u16, String) {
        let body = json!({"resetId": reset, "requestId": request_id}).to_string();
        let (status, answer) = send(api, request(api, &c.id, &body)).await;
        (status, text(&answer[if status == 200 { "outcome" } else { "error" }]).to_owned())
    }

    /// Lets the provider's time to settle pass.
    fn settle(api: &Api) {
        let mut tables = api.claims.0.lock();
        let past = Instant::now() - SETTLE;
        tables.unknown.values_mut().for_each(|unknown| unknown.at = past);
        tables.hold.values_mut().for_each(|(_, at)| *at = past);
    }

    fn said(status: u16, text: &str) -> (u16, String) {
        (status, text.to_owned())
    }

    #[tokio::test(flavor = "current_thread")]
    async fn only_a_signed_in_person_with_a_sound_request_can_claim() {
        let (api, c, fake) = account("claude").await;
        fake.grant(3);
        let other = connect(&api, "groq", "k").await;
        let off = connect(&api, "claude", "k").await;
        let id = off.id.clone();
        api.store.run(move |db| db.set_active(&id, false)).await.unwrap();
        let good = r#"{"resetId":"grant:g1","requestId":"r1"}"#;
        let with = |name: &str, value: &str| {
            let mut r = request(&api, &c.id, good);
            intact_core::net::set_header(&mut r.headers, name, value);
            r
        };
        let long = format!(r#"{{"resetId":"{}","requestId":"r1"}}"#, "x".repeat(201));
        for (r, want) in [
            (with("Cookie", "intact_session=x"), said(403, "claims need sign-in")),
            (with("Sec-Fetch-Site", "cross-site"), said(403, "cross-site request refused")),
            (with("Content-Type", "text/plain"), said(400, "Content-Type must be application/json")),
            (request(&api, "gone", good), said(404, "unknown connection")),
            (request(&api, "", good), said(404, "unknown connection")),
            (request(&api, &off.id, good), said(404, "unknown connection")),
            (request(&api, &other.id, good), said(404, "provider has no claimer")),
            (request(&api, &c.id, &" ".repeat(5000)), said(400, "bad json body: http: request body too large")),
            (request(&api, &c.id, "null"), said(400, "resetId must be 1-200 characters")),
            (request(&api, &c.id, &long), said(400, "resetId must be 1-200 characters")),
            (request(&api, &c.id, r#"{"resetId":"grant:g1","requestId":"a b"}"#), said(400, "invalid requestId format")),
            (request(&api, &c.id, r#"{"resetId":"grant:g1"}"#), said(400, "invalid requestId format")),
        ] {
            let (status, answer) = send(&api, r).await;
            assert_eq!((status, text(&answer["error"]).to_owned()), want);
        }
        assert!(text(&send(&api, request(&api, &c.id, "{")).await.1["error"]).starts_with("bad json body: "));

        let running = api.claim_locks.try_lock(&c.id).unwrap();
        assert_eq!(claim(&api, &c, "grant:g1", "r1").await, said(409, "claim_in_progress"));
        drop(running);
        assert_eq!(claim(&api, &c, "grant:g2", "r1").await, said(409, "not_found"));
        fake.usage.lock()["cedar_ember"]["grants"][0]["paused"] = json!(true);
        assert_eq!(claim(&api, &c, "grant:g1", "r1").await, said(409, "paused"));
        assert_eq!(fake.claims(), 0);
        fake.grant(3);
        assert_eq!(claim(&api, &c, "grant:g1", "r1").await, said(200, "reset"));
        let calls = fake.calls.lock().clone();
        let body = r#"{"grant_id":"g1","program":"cedar_ember","request_id":"r1"}"#;
        assert_eq!(calls, ["/api/oauth/profile ".to_owned(), format!("/api/organizations/{ORG}/reset_rate_limits {body}")]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_reset_is_not_spent_twice_while_the_provider_still_shows_it() {
        let (api, c, fake) = account("claude").await;
        fake.grant(3);
        let (status, answer) = send(&api, request(&api, &c.id, r#"{"resetId":"grant:g1","requestId":"r1"}"#)).await;
        assert_eq!(
            (status, &answer["outcome"], &answer["providerCode"], &answer["message"], &answer["requestId"]),
            (200, &json!("reset"), &json!("reset"), &json!("ok"), &json!("r1"))
        );
        assert_eq!((&answer["quota"]["resets"][0]["left"], &answer["quota"]["source"]), (&json!(3), &json!("api")));
        assert_eq!(claim(&api, &c, "grant:g1", "r1").await, said(409, "already_done"));
        assert_eq!(claim(&api, &c, "grant:g1", "r2").await, said(409, "just_reset"));
        // The provider shows the claim, so the next one is a new one.
        fake.grant(2);
        assert_eq!(claim(&api, &c, "grant:g1", "r2").await, said(200, "reset"));
        settle(&api);
        assert_eq!(claim(&api, &c, "grant:g1", "r3").await, said(200, "reset"));
        assert_eq!(fake.claims(), 3);
        api.claims.0.lock().done.values_mut().for_each(|(_, at)| *at = Instant::now() - DONE_TTL - Duration::from_secs(1));
        settle(&api);
        assert_eq!(claim(&api, &c, "grant:g1", "r1").await, said(200, "reset"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_claim_with_an_unknown_outcome_blocks_the_others() {
        let (api, c, fake) = account("claude").await;
        fake.grant(3);
        fake.answer(500, json!("down"));
        assert_eq!(claim(&api, &c, "grant:g1", "r1").await, said(200, "unknown"));
        for request_id in ["r1", "r2"] {
            let body = json!({"resetId": "grant:g1", "requestId": request_id}).to_string();
            assert_eq!(send(&api, request(&api, &c.id, &body)).await, (409, json!({"error": "unknown_pending", "requestId": "r1"})));
        }
        settle(&api);
        assert_eq!(claim(&api, &c, "grant:g1", "r2").await, said(409, "unknown_pending"));
        // The same request may go again, with its own id. A refusal does not settle what the first one did.
        fake.answer(429, json!("busy"));
        assert_eq!(claim(&api, &c, "grant:g1", "r1").await, said(200, "failed"));
        assert_eq!((fake.claims(), claim(&api, &c, "grant:g1", "r2").await), (2, said(409, "unknown_pending")));
        fake.grant(2);
        assert_eq!(claim(&api, &c, "grant:g1", "r1").await, said(200, "likely_spent"));
        assert_eq!(claim(&api, &c, "grant:g1", "r1").await, said(409, "already_done"));
        assert_eq!(fake.claims(), 2);

        // The weekly reset is spent only when it also names its next time.
        let weekly = |block: Value| *fake.usage.lock() = json!({"juniper_tide": block});
        weekly(json!({"available": true}));
        fake.answer(200, json!({"result": "odd"}));
        assert_eq!(claim(&api, &c, "weekly", "w1").await, said(200, "unknown"));
        settle(&api);
        weekly(json!({"available": false}));
        assert_eq!(claim(&api, &c, "weekly", "w1").await, said(409, "not_at_limit"));
        weekly(json!({"available": false, "next_available_at": "2026-09-28T00:00:00Z"}));
        assert_eq!(claim(&api, &c, "weekly", "w1").await, said(200, "likely_spent"));
        assert!(fake.calls.lock().last().unwrap().ends_with(r#"{"program":"juniper_tide"}"#));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn nothing_is_claimed_when_the_resets_cannot_be_read() {
        let (api, c, fake) = account("claude").await;
        for (reset, usage) in [
            ("weekly", json!({"cedar_ember": {}})),
            ("grant:g1", json!({"juniper_tide": {"available": true}})),
            ("weekly", json!({"down": "/api/oauth/usage"})),
        ] {
            *fake.usage.lock() = usage;
            assert_eq!(claim(&api, &c, reset, "r1").await, said(503, "cannot read resets now"));
        }
        assert!(fake.calls.lock().is_empty());
        let (api, c, fake) = account("codex").await;
        for down in ["/backend-api/wham/usage", "/backend-api/wham/rate-limit-reset-credits"] {
            fake.credit("available");
            fake.usage.lock()["down"] = json!(down);
            assert_eq!(claim(&api, &c, "credit:c1", "r1").await, said(503, "cannot read resets now"));
        }
        assert!(fake.calls.lock().is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn the_answer_of_claude_decides_the_outcome() {
        let (api, c, fake) = account("claude").await;
        fake.grant(3);
        for (i, (status, body, outcome, code, org)) in [
            (200, json!({"result": "not_limited", "reason": "why"}), "not_needed", "not_limited", ORG),
            (200, json!({"result": "already_used"}), "spent", "already_used", ORG),
            (200, json!({"result": "ineligible"}), "not_allowed", "ineligible", ORG),
            (200, json!({"result": "cooldown"}), "not_allowed", "cooldown", ORG),
            (401, json!("x"), "failed", "401", ORG),
            (429, json!("x"), "failed", "429", ORG),
            (403, json!("x"), "failed", "403", ""),
            (404, json!("x"), "unknown", "404", ""),
        ]
        .into_iter()
        .enumerate()
        {
            fake.answer(status, body);
            let body = json!({"resetId": "grant:g1", "requestId": format!("r{i}")}).to_string();
            let (status, answer) = send(&api, request(&api, &c.id, &body)).await;
            assert_eq!((status, text(&answer["outcome"]), text(&answer["providerCode"])), (200, outcome, code));
            assert!(answer.get("quota").is_none());
            assert_eq!(api.connection(&c.id).await.unwrap().meta["claudeOrgId"], org);
        }
        let claims = fake.claims();
        api.claims.0.lock().unknown.clear();
        // Without the organization no claim is sent, so the outcome is known.
        for (status, body, code, message) in [
            (401, json!("x"), "401", "401: \"x\""),
            (500, json!("x"), "", "500: \"x\""),
            (200, json!({"organization": {"uuid": "no"}}), "", "profile organization.uuid \"no\" is not a valid UUID"),
        ] {
            *fake.profile.lock() = (status, body);
            let (status, answer) = send(&api, request(&api, &c.id, r#"{"resetId":"grant:g1","requestId":"r9"}"#)).await;
            assert_eq!(
                (status, text(&answer["outcome"]), text(&answer["providerCode"]), text(&answer["message"])),
                (200, "failed", code, message)
            );
        }
        assert_eq!(fake.claims(), claims);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_codex_credit_is_claimed() {
        let (api, c, fake) = account("codex").await;
        fake.credit("available");
        for (i, (status, body, outcome)) in [
            (200, json!({"code": "nothing_to_reset"}), "not_needed"),
            (200, json!({"code": "no_credit"}), "spent"),
            (200, json!({"code": "already_redeemed"}), "spent"),
            (401, json!("x"), "failed"),
            (403, json!("x"), "failed"),
            (429, json!("x"), "failed"),
            (200, json!({"code": "reset"}), "reset"),
        ]
        .into_iter()
        .enumerate()
        {
            fake.answer(status, body);
            assert_eq!(claim(&api, &c, "credit:c1", &format!("r{i}")).await, said(200, outcome));
        }
        let call = r#"/backend-api/wham/rate-limit-reset-credits/consume {"credit_id":"c1","redeem_request_id":"r0"}"#;
        assert_eq!(fake.calls.lock()[0], call);
        // A redeemed credit has nothing left, so an unknown claim of it was the one that spent it.
        settle(&api);
        fake.answer(404, json!("x"));
        assert_eq!(claim(&api, &c, "credit:c1", "u1").await, said(200, "unknown"));
        settle(&api);
        fake.credit("redeemed");
        assert_eq!(claim(&api, &c, "credit:c1", "u1").await, said(200, "likely_spent"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn the_stored_organization_is_used_while_it_is_sound() {
        let (api, c, fake) = account("claude").await;
        for (stored, profiles) in [("", 1), (ORG, 1), ("not-a-uuid", 2)] {
            api.set_claude_org(&c.id, stored).await.unwrap();
            assert_eq!(api.claude_org(&Ctx::default(), &c, "t").await.unwrap(), ORG);
            assert_eq!(fake.calls.lock().len(), profiles);
            assert_eq!(api.connection(&c.id).await.unwrap().meta["claudeOrgId"], ORG);
        }
        for (text, want) in
            [(ORG, true), ("11111111-2222-3333-4444-55555555555g", false), ("1111111-12222-3333-4444-555555555555", false), ("", false)]
        {
            assert_eq!(is_uuid(text), want, "{text}");
        }
    }
}
