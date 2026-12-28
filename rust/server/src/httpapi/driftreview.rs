//! The drift review: a decision model judges each recorded change, so the ones that a client or its data caused are
//! acknowledged without a person.
//!
//! intact computes what it knows of the change (where the path lies, whether the same field came and went today,
//! whether a new client started streaming or sending tools that hour, how many answers failed since) and asks a
//! System One model to choose a cause. A benign cause with enough confidence, and no failed answer since, acknowledges
//! the change. Anything else goes to the resolver, or waits for a person with the verdict beside it.
//!
//! Only the cause is asked. In a trial on 48 real changes Jev matched a hand review on 44 with these facts; asked
//! yes/no questions ("blacklist it?", "does a person need to see it?") it told nothing apart.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tokio::time::Instant;

use super::Api;
use super::contentguard::essential_field;
use super::ctx::Ctx;
use super::errlog::REJECTED;
use super::errreview::{json_part, provider_name, truncate};
use super::http::{Req, Writer};
use super::notify::{EVENT_DRIFT_ACTION, EVENT_REVIEW_PAUSED, NotifyMsg};
use super::principal::Principal;
use super::profiles::read_object;
use super::typesafe::TypeSafeAnswer;
use intact_core::gojson::{self, float, null_is_zero};
use intact_core::log;
use intact_core::util::{Mutex, first_non_empty, head, rfc3339};
use intact_parts::{filter, provider};
use intact_store::{DbError, ErrorFilter, Filter, ShapeChange, Verdict, parse_rfc3339};

pub const REVIEW_EVERY: Duration = Duration::from_secs(60);
pub const REVIEW_BATCH: i64 = 20;
/// How long a review waits after its model failed, and how often that is told.
const BACKOFF: Duration = Duration::from_secs(600);
pub const PAUSE_AGAIN: Duration = Duration::from_secs(6 * 3600);
/// The setting of the first version: "off" or not.
const OLD_SETTING: &str = "drift-review";
const SETTING: &str = "drift-review-config";
const DEFAULT_CONFIDENCE: f64 = 0.6;

// ---------- the state of a review ----------

/// The state of one of the two reviews.
#[derive(Default)]
pub struct ReviewState {
    seen: Mutex<Seen>,
    /// Held for the length of one pass. A second pass would read the same rows and pay every model call again.
    pub run: tokio::sync::Mutex<()>,
}

#[derive(Default)]
struct Seen {
    pause_till: Option<Instant>,
    last_error: String,
}

impl ReviewState {
    pub fn is_paused(&self) -> bool {
        self.seen.lock().pause_till.is_some_and(|till| Instant::now() < till)
    }

    pub fn last_error(&self) -> String {
        self.seen.lock().last_error.clone()
    }

    pub fn pause(&self, error: &str) {
        *self.seen.lock() = Seen { pause_till: Some(Instant::now() + BACKOFF), last_error: error.to_owned() };
    }

    pub fn resume(&self) {
        *self.seen.lock() = Seen::default();
    }

    pub fn clear_error(&self) {
        self.seen.lock().last_error.clear();
    }
}

/// Why a pass gave no result.
#[derive(Debug, PartialEq)]
pub enum ReviewError {
    /// A pass runs already. It is no failure: the caller that holds the lock does the work.
    Running,
    Failed(String),
}

impl fmt::Display for ReviewError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Running => "a review is already running",
            Self::Failed(reason) => reason,
        })
    }
}

impl ReviewError {
    /// Answers a caller that asked for a pass.
    pub async fn write(&self, w: &mut Writer) {
        w.error(if *self == Self::Running { 409 } else { 502 }, &self.to_string()).await;
    }
}

impl From<String> for ReviewError {
    fn from(reason: String) -> Self {
        Self::Failed(reason)
    }
}

impl From<DbError> for ReviewError {
    fn from(err: DbError) -> Self {
        Self::Failed(err.message)
    }
}

// ---------- the settings ----------

/// The settings of the drift review.
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ReviewConfig {
    pub enabled: bool,
    /// A System One model that chooses the cause of each change. Without one, the review cannot be on.
    pub decision_model: String,
    /// Any chat model that intact serves. It takes the changes of which the decision model was not sure; empty leaves
    /// them to a person.
    pub resolver_model: String,
    /// The confidence that the decision model needs to act alone.
    pub ack_confidence: f64,
}

/// What a caller asks of the review: the settings that it names, the others keep their value, and a pass now.
#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ReviewChange {
    pub enabled: Option<bool>,
    pub decision_model: Option<String>,
    pub resolver_model: Option<String>,
    pub ack_confidence: Option<f64>,
    #[serde(deserialize_with = "null_is_zero")]
    pub run: bool,
}

impl ReviewChange {
    pub fn has_settings(&self) -> bool {
        self.enabled.is_some() || self.decision_model.is_some() || self.resolver_model.is_some() || self.ack_confidence.is_some()
    }
}

impl Api {
    pub async fn setting(&self, key: &'static str) -> String {
        self.store.run(move |db| db.get_setting(key)).await.unwrap_or_default()
    }

    pub async fn review_config(&self) -> ReviewConfig {
        let mut c = ReviewConfig::default();
        let stored = self.setting(SETTING).await;
        if !stored.is_empty() {
            c = gojson::parse_as(stored.as_bytes()).unwrap_or_default();
        } else if self.setting(OLD_SETTING).await != "off" && !self.active_connections("typesafe").await.is_empty() {
            // The review of the first version: on, with Jev, and nothing else.
            c = ReviewConfig { enabled: true, decision_model: "typesafe/jev-latest".to_owned(), ..c };
        }
        if c.ack_confidence <= 0.0 {
            c.ack_confidence = DEFAULT_CONFIDENCE;
        }
        c.enabled &= !c.decision_model.is_empty();
        c
    }

    /// Whether intact serves the model, as a System One model or as a chat model.
    pub async fn serves(&self, model: &str, system_one: bool) -> bool {
        let (prov, _) = self.split_model(model).await;
        !prov.is_empty() && provider::lookup(prov).is_some_and(|p| (p.api == "typesafe") == system_one)
    }

    /// Refuses a model that intact cannot use in its role.
    async fn check_review_config(&self, c: &ReviewConfig) -> Result<(), &'static str> {
        if !c.decision_model.is_empty() && !self.serves(&c.decision_model, true).await {
            return Err("decisionModel: a System One model, <provider>/<model> of a TypeSafe provider (such as typesafe/jev-latest)");
        }
        if !c.resolver_model.is_empty() && !self.serves(&c.resolver_model, false).await {
            return Err("resolverModel: a chat model intact serves, <provider>/<model> (such as antigravity/gemini-3.8-flash)");
        }
        if c.enabled && c.decision_model.is_empty() {
            return Err("the review needs a decision model before it can be on");
        }
        if (0.5..=0.99).contains(&c.ack_confidence) { Ok(()) } else { Err("ackConfidence: 0.5 to 0.99") }
    }

    /// Changes the settings of the review.
    pub async fn update_review_config(&self, change: ReviewChange) -> Result<(), String> {
        let mut c = self.review_config().await;
        if let Some(model) = change.decision_model {
            c.decision_model = model.trim().to_owned();
        }
        if let Some(model) = change.resolver_model {
            c.resolver_model = model.trim().to_owned();
        }
        c.ack_confidence = change.ack_confidence.unwrap_or(c.ack_confidence);
        c.enabled = change.enabled.unwrap_or(c.enabled) && !c.decision_model.is_empty();
        self.check_review_config(&c).await?;
        self.store.run(move |db| db.set_setting(SETTING, &gojson::marshal_string(&c))).await.map_err(|err| err.message)
    }

    /// Whether an active account serves the model.
    pub async fn model_is_ready(&self, model: &str) -> bool {
        let (prov, _) = self.split_model(model).await;
        !prov.is_empty() && !self.active_connections(prov).await.is_empty()
    }

    pub async fn review_status(&self) -> Map<String, Value> {
        let c = self.review_config().await;
        let status = json!({
            "enabled": c.enabled, "decisionModel": c.decision_model, "resolverModel": c.resolver_model,
            "ackConfidence": float(c.ack_confidence), "ready": self.model_is_ready(&c.decision_model).await,
            "lastError": self.review.last_error(),
        });
        let Value::Object(status) = status else { unreachable!() };
        status
    }
}

// ---------- the causes ----------

/// The causes that the reviewer chooses between. The first three are benign.
const NEW_CLIENT: &str = "new_client_usage";
const DATA_NOISE: &str = "data_noise";
const OPTIONAL_FLAP: &str = "optional_field_flap";
const PROVIDER_CHANGE: &str = "provider_format_change";

fn is_benign(cause: &str) -> bool {
    matches!(cause, NEW_CLIENT | DATA_NOISE | OPTIONAL_FLAP)
}

fn review_questions() -> Value {
    json!({"cause": {
        "type": "choice", "instructions": "What most likely caused this recorded structure change?",
        "criteria": {
            NEW_CLIENT: "A client started using a feature or a new client began sending traffic (streaming, tools, tool calls, reasoning options, JSON schema keywords in tool definitions); the provider's API itself did not change",
            PROVIDER_CHANGE: "The provider changed the structure of its answer, or began requiring or rejecting something it did not before",
            DATA_NOISE: "The path lies inside user data or tool call arguments (values chosen by a tool or a user), not a field of the API",
            OPTIONAL_FLAP: "An optional field that some requests or answers carry and others do not, reported as removed then returned",
        },
    }})
}

/// What intact itself knows of a change, for the models.
struct Facts {
    all: Value,
    /// The answers that a provider refused since the change.
    failed: usize,
}

/// The facts that the recorded changes tell. `around` has the changes of the last two days.
fn change_facts(c: &ShapeChange, around: &[ShapeChange], failed: usize) -> Facts {
    const HOUR: SignedDuration = SignedDuration::from_hours(1);
    let at = parse_rfc3339(&c.at).unwrap_or(Timestamp::UNIX_EPOCH);
    let (mut burst, mut new_client, mut removed, mut returned) = (0, false, false, false);
    let mut first = c.at.as_str();
    for x in around.iter().filter(|x| x.provider == c.provider) {
        if parse_rfc3339(&x.at).is_some_and(|t| t.duration_since(at).abs() < HOUR) {
            burst += 1;
            let starts = matches!(x.path.as_str(), "stream" | "tools" | "messages[].tool_calls");
            new_client |= x.direction == "request" && x.kind == "added" && starts;
        }
        if x.path == c.path && x.direction == c.direction {
            removed |= x.kind == "removed";
            returned |= x.kind == "returned";
        }
        if !c.client.is_empty() && x.client == c.client && x.at.as_str() < first {
            first = &x.at;
        }
    }
    let first = parse_rfc3339(first).unwrap_or(Timestamp::UNIX_EPOCH);
    let inside = |part: &str| c.path.contains(part);
    let streamed = !c.event.is_empty() || inside("delta") || c.endpoint.contains("stream");
    let all = json!({
        "inside_tool_call_arguments": inside(".args") || inside(".arguments") || inside(".input."),
        "inside_tool_definition_schema": inside("tools[]") && inside("parameters"),
        "same_field_removed_and_returned_today": removed && (returned || c.kind == "returned"),
        "streamed_answer": c.direction == "response" && streamed,
        "a_client_started_streaming_or_tools_this_hour": new_client,
        "client": first_non_empty(&[&c.client, "unknown"]),
        "client_first_seen_within_an_hour": !c.client.is_empty() && at.duration_since(first) < HOUR,
        "other_changes_same_provider_same_hour": burst - 1,
        "failed_answers_since": failed,
    });
    Facts { all, failed }
}

/// Describes a change for the models.
fn describe_change(c: &ShapeChange, facts: &Facts) -> Value {
    json!({
        "what": "intact records when the JSON structure passing through it changes. direction=request is what a client sent to intact; direction=response is what the provider answered.",
        "provider": c.provider, "direction": c.direction, "endpoint": c.endpoint, "event": c.event, "path": c.path,
        "change": c.kind, "old_type": c.old_type, "new_type": c.new_type, "facts": facts.all, "sample_start": head(&c.sample, 200),
    })
}

/// What the decision model answered, for the resolver.
pub fn leaning(answer: &TypeSafeAnswer) -> Value {
    let probabilities: Map<_, _> = answer.probabilities.iter().map(|(cause, p)| (cause.clone(), float(*p))).collect();
    let probabilities = if probabilities.is_empty() { Value::Null } else { Value::Object(probabilities) };
    json!({"leaning": answer.choice, "confidence": float(answer.confidence.unwrap_or_default()), "probabilities": probabilities})
}

// ---------- the models ----------

const RESOLVER_PROMPT: &str = r#"You review structure changes that intact, an LLM gateway, records in the JSON passing through it. direction=request is what a client sent; direction=response is what the provider answered. A decision model already looked at this change but was not sure.

Choose the cause:
- new_client_usage: a client started using a feature or a new client began (streaming, tools, tool calls, reasoning options, JSON schema keywords); the provider's API did not change.
- data_noise: the path lies in user data or tool call arguments, not a field of the API.
- optional_field_flap: an optional field some documents carry and others do not.
- provider_format_change: the provider changed its answer, or began requiring or rejecting something.

No person will look after you: your action is final. Choose it:
- acknowledge: record the change as reviewed. Right for every harmless change, and for a provider's new answer field (intact passes answers through whole, so nothing breaks).
- blacklist: strip this request field before it reaches this provider. Only for a request field that the provider rejects, shown by answers failing since the change. Never for a field the client needs (model, messages, tools, stream).

Answer with one JSON object and nothing else: {"cause":"<one of the four>","action":"acknowledge"|"blacklist","reason":"<one short sentence>"}"#;

/// The verdict of a resolver: a cause, a final action and why.
#[derive(Default, Deserialize)]
#[serde(default)]
pub struct ResolverAnswer {
    #[serde(deserialize_with = "null_is_zero")]
    pub cause: String,
    #[serde(deserialize_with = "null_is_zero")]
    pub action: String,
    #[serde(deserialize_with = "null_is_zero")]
    pub reason: String,
}

/// What the text of a model says as a verdict, or the error that quotes its start.
pub fn no_verdict(model: &str, text: &str) -> String {
    format!("{model} answered no verdict: {text:.120}")
}

impl Api {
    /// Sends one request of a review through intact's own /v1, as a client would, and gives the body of a good answer.
    pub async fn ask_own(self: &Arc<Self>, ctx: &Ctx, limit: Duration, path: &str, model: &str, body: &Value) -> Result<Vec<u8>, String> {
        let mut r = Req::internal(ctx.clone().within(limit).by(Principal::job()), path, gojson::marshal(body));
        let mut w = Writer::memory();
        self.v1(&mut r, &mut w).await;
        if w.status() == 200 {
            return Ok(w.body().to_vec());
        }
        Err(format!("{model}: {} {}", w.status(), head(&String::from_utf8_lossy(w.body()), 200).trim()))
    }

    /// Asks a System One model.
    pub async fn ask_jev(
        self: &Arc<Self>,
        ctx: &Ctx,
        model: &str,
        state: &Value,
        questions: &Value,
    ) -> Result<BTreeMap<String, TypeSafeAnswer>, String> {
        #[derive(Deserialize)]
        struct Answers {
            answers: BTreeMap<String, Option<TypeSafeAnswer>>,
        }
        let body = json!({"model": model, "state": gojson::marshal_string(state), "questions": questions});
        let raw = self.ask_own(ctx, Duration::from_secs(60), "/v1/systemone", model, &body).await?;
        let found: Answers = gojson::parse_as(&raw).map_err(|_| "the decision model gave no answers")?;
        Ok(found.answers.into_iter().map(|(question, answer)| (question, answer.unwrap_or_default())).collect())
    }

    /// Asks a decision model for the cause of what it reads.
    pub async fn ask_cause(self: &Arc<Self>, ctx: &Ctx, model: &str, state: &Value, questions: &Value) -> Result<TypeSafeAnswer, String> {
        let cause = self.ask_jev(ctx, model, state, questions).await?.remove("cause").unwrap_or_default();
        if cause.choice.is_empty() { Err("the decision model chose no cause".to_owned()) } else { Ok(cause) }
    }

    /// Asks a chat model, and reads the JSON verdict out of its answer.
    pub async fn ask_resolver(self: &Arc<Self>, ctx: &Ctx, model: &str, prompt: &str, about: &Value) -> Result<ResolverAnswer, String> {
        let text = self.chat_once(ctx, model, prompt, &gojson::marshal_string(about)).await?;
        let verdict = json_part(&text).and_then(|part| gojson::parse_as::<ResolverAnswer>(part.as_bytes()).ok());
        verdict.filter(|v| !v.cause.is_empty()).ok_or_else(|| no_verdict(model, &text))
    }
}

// ---------- a change ----------

/// A drift path as the pattern of a field filter, as the Block button of the dashboard writes it: "messages[].x" is
/// "messages.*.x", and "{*}" is "*".
fn field_pattern(path: &str) -> String {
    path.replace("[]", ".*").replace("{*}", "*")
}

/// The last named segment of a field pattern, "" when it has none.
fn field_leaf(pattern: &str) -> &str {
    pattern.rsplit('.').find(|part| !matches!(*part, "*" | "")).unwrap_or("")
}

/// Whether a text names the field as a whole word.
fn names_field(text: &str, field: &str) -> bool {
    let (text, field) = (text.as_bytes(), field.as_bytes());
    let in_word = |at: Option<usize>| at.and_then(|at| text.get(at)).is_some_and(|b| matches!(b, b'_' | b'-') || b.is_ascii_alphanumeric());
    let mut found = text.windows(field.len().max(1)).enumerate().filter(|(_, window)| *window == field);
    found.any(|(at, _)| !in_word(at.checked_sub(1)) && !in_word(Some(at + field.len())))
}

impl Api {
    async fn review_facts(&self, c: &ShapeChange, around: &[ShapeChange]) -> Facts {
        let at = parse_rfc3339(&c.at).unwrap_or(Timestamp::UNIX_EPOCH);
        change_facts(c, around, self.refusals_since(&c.provider, &rfc3339(at)).await)
    }

    async fn set_shape_verdict(&self, id: i64, v: Verdict) -> Result<(), String> {
        self.store.run(move |db| db.set_shape_verdict(id, &v)).await.map_err(|err| err.message)
    }

    /// Judges one change and records the verdict: the one of the decision model when it is sure, the one of the
    /// resolver when it is not and one is set.
    async fn review_change(self: &Arc<Self>, ctx: &Ctx, cfg: &ReviewConfig, c: &ShapeChange, around: &[ShapeChange]) -> Result<(), String> {
        let facts = self.review_facts(c, around).await;
        let cause = self.ask_cause(ctx, &cfg.decision_model, &describe_change(c, &facts), &review_questions()).await?;
        let (conf, failed) = (cause.confidence.unwrap_or_default(), facts.failed > 0);
        let sure = conf >= cfg.ack_confidence;
        let ack = is_benign(&cause.choice) && sure && !failed;
        if !ack && !cfg.resolver_model.is_empty() {
            // The resolver settles everything that the decision model did not: nothing waits for a person.
            return self.resolve_change(ctx, cfg, c, &facts, &cause).await;
        }
        let note = match () {
            () if ack => "",
            () if failed => "answers failed since the change; no resolver is set",
            () if !sure => "the decision model was not sure; no resolver is set",
            () => "a likely provider change; no resolver is set",
        };
        let v = Verdict { cause: cause.choice, conf, by: cfg.decision_model.clone(), note: note.to_owned(), ack, resolved: false };
        self.set_shape_verdict(c.id, v).await
    }

    /// Asks the resolver to settle a change. Its action is final: the change is closed either way.
    async fn resolve_change(
        self: &Arc<Self>,
        ctx: &Ctx,
        cfg: &ReviewConfig,
        c: &ShapeChange,
        facts: &Facts,
        jev: &TypeSafeAnswer,
    ) -> Result<(), String> {
        let mut about = describe_change(c, facts);
        about["decision_model"] = leaning(jev);
        let out = self.ask_resolver(ctx, &cfg.resolver_model, RESOLVER_PROMPT, &about).await?;
        let conf = jev.confidence.unwrap_or_default();
        let mut v = Verdict { cause: out.cause, conf, by: cfg.resolver_model.clone(), note: out.reason, ack: true, resolved: true };
        if out.action == "blacklist" {
            if c.client_key_id.is_empty() {
                v.note = format!("{} ({})", v.note, self.auto_blacklist(c, facts).await).trim().to_owned();
            } else {
                v.note = "the owner must approve: the change was sent by a dashboard key, so its text can steer the model".to_owned();
            }
        }
        self.set_shape_verdict(c.id, v).await
    }

    /// Adds a field rule for a request field that a provider refuses, when the evidence holds: a request field that
    /// appeared or changed type, answers that failed since, and not a field that the request needs. Most request drift
    /// sits under messages, tools, input or contents, so the whole path is judged, never its first segment. It says
    /// what it did.
    async fn auto_blacklist(self: &Arc<Self>, c: &ShapeChange, facts: &Facts) -> String {
        if !c.client_key_id.is_empty() {
            return "not blacklisted: the owner must approve".to_owned();
        }
        let pattern = field_pattern(&c.path);
        if c.direction != "request" || !matches!(c.kind.as_str(), "added" | "type") {
            return "not blacklisted: only a new request field can be".to_owned();
        }
        if facts.failed == 0 {
            return "not blacklisted: no answer failed since".to_owned();
        }
        if essential_field(&pattern) {
            return format!("not blacklisted: the request needs {pattern}");
        }
        if !self.refusal_names(&c.provider, &c.at, field_leaf(&pattern)).await {
            return format!("not blacklisted: no refusal names {}", field_leaf(&pattern));
        }
        if self.filter_in_place(&c.provider, filter::FIELD, &pattern).await {
            return format!("already blacklisted {pattern}");
        }
        let rule = Filter {
            provider: c.provider.clone(),
            kind: filter::FIELD.to_owned(),
            pattern: pattern.clone(),
            note: format!("drift review: {} on {}", c.kind, c.endpoint),
            enabled: true,
            ..Filter::default()
        };
        if let Err(err) = self.put_filter(rule).await {
            return format!("blacklist failed: {err}");
        }
        let lines = vec![
            format!("Provider: {}", provider_name(&c.provider)),
            format!("Field {} on {}", c.kind, c.endpoint),
            format!("Refused requests since: {}", facts.failed),
        ];
        let m = NotifyMsg { title: format!("Drift: blacklisted {pattern}"), lines, path: "#/drift/all".to_owned(), ..NotifyMsg::default() };
        self.notify_and_wait(EVENT_DRIFT_ACTION, "", Duration::ZERO, m).await;
        format!("blacklisted {pattern}")
    }

    /// Whether a 400 since the change names the field. With every refusal or 429 of the provider as evidence, an
    /// account that was rate limited got each new field blacklisted.
    async fn refusal_names(&self, provider: &str, since: &str, field: &str) -> bool {
        if field.is_empty() {
            return false;
        }
        let filter =
            ErrorFilter { provider: provider.into(), since: since.into(), class: REJECTED.into(), limit: 5000, ..ErrorFilter::default() };
        let list = self.store.run_slow(move |db| db.list_upstream_errors(&filter)).await.unwrap_or_default();
        list.iter().any(|e| names_field(&e.message, field))
    }

    // ---------- a pass ----------

    /// Judges the drift changes and the contract findings that wait for a verdict, then gives the resolver the ones
    /// that were judged before one was set. It stops at the first failure of a model.
    pub async fn review_pending(self: &Arc<Self>, ctx: &Ctx) -> Result<usize, ReviewError> {
        let Ok(_alone) = self.review.run.try_lock() else { return Err(ReviewError::Running) };
        let cfg = self.review_config().await;
        if !cfg.enabled {
            return Ok(0);
        }
        if !self.model_is_ready(&cfg.decision_model).await {
            return Err(format!("no active account serves the decision model {}", cfg.decision_model).into());
        }
        Ok(self.review_drift(ctx, &cfg).await? + self.review_findings(ctx, &cfg).await?)
    }

    async fn review_drift(self: &Arc<Self>, ctx: &Ctx, cfg: &ReviewConfig) -> Result<usize, ReviewError> {
        let pending = self.store.run_slow(|db| db.unreviewed_shape_changes(REVIEW_BATCH)).await?;
        let mut unsure = Vec::new();
        if !cfg.resolver_model.is_empty() {
            unsure = self.store.run_slow(|db| db.unresolved_shape_changes(REVIEW_BATCH)).await.unwrap_or_default();
        }
        if pending.is_empty() && unsure.is_empty() {
            return Ok(0);
        }
        let since = rfc3339(Timestamp::now() - SignedDuration::from_hours(48));
        let around = self.store.run_slow(move |db| db.shape_changes_since(&since)).await.unwrap_or_default();
        for c in &pending {
            self.review_change(ctx, cfg, c, &around).await?;
        }
        for c in &unsure {
            let jev = TypeSafeAnswer { choice: c.verdict.clone(), confidence: Some(c.verdict_conf), ..TypeSafeAnswer::default() };
            self.resolve_change(ctx, cfg, c, &self.review_facts(c, &around).await, &jev).await?;
        }
        Ok(pending.len() + unsure.len())
    }

    pub async fn review_loop(self: Arc<Self>) {
        tokio::time::sleep(Duration::from_secs(90)).await;
        loop {
            if !self.review.is_paused() {
                self.review_once().await;
            }
            tokio::time::sleep(REVIEW_EVERY).await;
        }
    }

    /// Runs one pass and records a failure of the model. A pass that runs already is no failure, so it neither pauses
    /// nor alerts.
    async fn review_once(self: &Arc<Self>) {
        self.drift.flush().await;
        match self.review_pending(&Ctx::default()).await {
            Ok(0) | Err(ReviewError::Running) => {}
            Ok(judged) => {
                self.review.clear_error();
                log!("drift review: judged {judged} change(s)");
            }
            Err(ReviewError::Failed(err)) => {
                log!("drift review: {err}");
                let lines = vec![truncate(&err, 300)];
                let m =
                    NotifyMsg { title: "Drift review paused for 10 minutes".into(), lines, path: "#/drift".into(), ..NotifyMsg::default() };
                self.notify_and_wait(EVENT_REVIEW_PAUSED, "paused|drift", PAUSE_AGAIN, m).await;
                self.review.pause(&err);
            }
        }
    }

    /// The settings and the state of the review. POST takes settings, those left out keep their value, and
    /// {"run":true} to judge the waiting changes now.
    pub async fn drift_review(self: &Arc<Self>, r: &mut Req, w: &mut Writer) {
        let mut judged = None;
        if r.method == hyper::Method::POST {
            let Some(change) = read_object::<ReviewChange>(r, 4 << 10).await else { return w.error(400, "bad json").await };
            let run = change.run;
            if change.has_settings()
                && let Err(err) = self.update_review_config(change).await
            {
                return w.error(400, &err).await;
            }
            if run {
                match self.review_pending(&r.ctx).await {
                    Ok(n) => judged = Some(n),
                    Err(err) => return err.write(w).await,
                }
                self.review.resume();
            }
        }
        let mut status = self.review_status().await;
        if let Some(n) = judged {
            status.insert("judged".to_owned(), n.into());
        }
        w.json(&status).await;
    }
}

#[cfg(test)]
pub mod tests {
    use hyper::Method;
    use tokio::sync::Semaphore;

    use super::super::oauth::tests::{Seen as Request, api, connect, upstream};
    use super::*;
    use intact_store::{NotifyChannel, ShapeChangeFilter, UpstreamError};

    /// What a test server was sent: the path and the body.
    pub type Log = Arc<Mutex<Vec<(String, String)>>>;

    pub async fn server(answer: impl Fn(&Request) -> (u16, String) + Send + Sync + 'static) -> (String, Log) {
        let log = Log::default();
        let seen = log.clone();
        let url = upstream(move |request| {
            seen.lock().push((request.path.clone(), request.body.clone()));
            std::future::ready(answer(&request))
        });
        (url.await, log)
    }

    /// The answer of a chat model.
    pub fn chat(text: &str) -> (u16, String) {
        (200, json!({"choices": [{"message": {"content": text}}]}).to_string())
    }

    fn cause(choice: &str, confidence: f64) -> (u16, String) {
        let cause = json!({"type": "choice", "choice": choice, "confidence": float(confidence), "probabilities": {}});
        (200, json!({"answers": {"cause": cause}}).to_string())
    }

    /// The state that a decision model was asked about.
    pub fn state_of(body: &str) -> Value {
        let body: Value = serde_json::from_str(body).unwrap();
        serde_json::from_str(body["state"].as_str().unwrap()).unwrap()
    }

    /// A decision model with a cause and a confidence for each path.
    pub async fn jev(verdicts: &'static [(&'static str, &'static str, f64)]) -> (String, Log) {
        let of = |body: &str| {
            let path = state_of(body)["path"].as_str().unwrap().to_owned();
            verdicts.iter().find(|(p, ..)| *p == path).map(|(_, choice, conf)| cause(choice, *conf)).unwrap()
        };
        server(move |r| of(&r.body)).await
    }

    /// A resolver with an answer for each path.
    pub async fn resolver(answers: &'static [(&'static str, &'static str)]) -> (String, Log) {
        let of = |body: &str| {
            let body: Value = serde_json::from_str(body).unwrap();
            let state: Value = serde_json::from_str(body["messages"][1]["content"].as_str().unwrap()).unwrap();
            chat(&format!("Here you go:\n{}", answers.iter().find(|(p, _)| state["path"] == *p).unwrap().1))
        };
        server(move |r| of(&r.body)).await
    }

    /// A Telegram channel that takes every alert.
    pub async fn add_channel(api: &Api) {
        let config = [("botToken", "123:TOK"), ("chatId", "-100")].map(|(id, value)| (id.to_owned(), value.to_owned()));
        let c = NotifyChannel { kind: "telegram".into(), enabled: true, config: Some(config.into()), ..NotifyChannel::default() };
        api.store.run(move |db| db.save_notify_channel(c)).await.unwrap();
    }

    /// The texts that the Telegram channel was sent.
    pub fn alerts(log: &Log) -> Vec<String> {
        let text = |body: &str| url::form_urlencoded::parse(body.as_bytes()).find(|(name, _)| name == "text").unwrap().1.into_owned();
        log.lock().iter().map(|(_, body)| text(body)).collect()
    }

    /// The rules that a review installed.
    pub async fn review_filters(api: &Api) -> Vec<String> {
        let all = api.store.run(|db| db.list_filters()).await.unwrap();
        let reviewed = all.iter().filter(|f| f.note.starts_with("error review") || f.note.starts_with("drift review"));
        reviewed.map(|f| format!("{}:{}:{}", f.provider, f.kind, f.pattern)).collect()
    }

    pub async fn post(api: &Arc<Api>, route: &str, body: &str) -> (u16, String) {
        let mut r = Req::internal(Ctx::default().by(Principal::admin("test")), route, body.to_owned());
        assert_eq!(r.method, Method::POST);
        let mut w = Writer::memory();
        match route {
            "/drift/review" => api.drift_review(&mut r, &mut w).await,
            _ => api.error_review(&mut r, &mut w).await,
        }
        (w.status(), String::from_utf8(w.body().to_vec()).unwrap())
    }

    fn change(provider: &str, direction: &str, path: &str) -> ShapeChange {
        ShapeChange {
            at: rfc3339(Timestamp::now()),
            direction: direction.into(),
            provider: provider.into(),
            endpoint: "chat/completions".into(),
            path: path.into(),
            kind: "added".into(),
            ..ShapeChange::default()
        }
    }

    async fn add(api: &Api, c: ShapeChange) {
        api.store.run(move |db| db.add_shape_change(&c)).await.unwrap();
    }

    async fn changes(api: &Api) -> BTreeMap<String, ShapeChange> {
        let all = api.store.run(|db| db.list_shape_changes(&ShapeChangeFilter::default())).await.unwrap();
        all.into_iter().map(|c| (c.path.clone(), c)).collect()
    }

    pub async fn refuse(api: &Api, provider: &str, message: &str) {
        let e = UpstreamError {
            // After the changes: the times are kept to the second.
            at: rfc3339(Timestamp::now() + SignedDuration::from_secs(10)),
            provider: provider.into(),
            status: 400,
            class: REJECTED.into(),
            quota_left: -1.0,
            message: message.into(),
            ..UpstreamError::default()
        };
        api.store.run(move |db| db.add_upstream_error(&e)).await.unwrap();
    }

    #[test]
    fn the_facts_of_a_change() {
        let at = |hours: i64| rfc3339(Timestamp::from_second(1_900_000_000).unwrap() + SignedDuration::from_hours(hours));
        let base = |path: &str| ShapeChange { at: at(0), client: "hermes".into(), ..change("codex", "response", path) };
        let facts = |c: &ShapeChange, around: &[ShapeChange]| change_facts(c, around, 2).all;
        let c = base("choices[].delta.x");
        let around = [
            c.clone(),
            ShapeChange { at: at(-30), ..base("early") },
            ShapeChange { direction: "request".into(), ..base("stream") },
            ShapeChange { kind: "removed".into(), at: at(-5), ..c.clone() },
            ShapeChange { kind: "returned".into(), at: at(-4), ..c.clone() },
            // Another provider says nothing about this one.
            ShapeChange { provider: "groq".into(), at: at(-40), ..base("y") },
        ];
        let want = json!({
            "inside_tool_call_arguments": false, "inside_tool_definition_schema": false, "same_field_removed_and_returned_today": true,
            "streamed_answer": true, "a_client_started_streaming_or_tools_this_hour": true, "client": "hermes",
            "client_first_seen_within_an_hour": false, "other_changes_same_provider_same_hour": 1, "failed_answers_since": 2,
        });
        assert_eq!(facts(&c, &around), want);
        let alone = |c: ShapeChange| facts(&c, std::slice::from_ref(&c));
        assert_eq!(alone(c)["client_first_seen_within_an_hour"], true);
        let nobody = alone(ShapeChange { client: String::new(), direction: "request".into(), ..base("tools[].function.parameters.delta") });
        assert_eq!((&nobody["client"], &nobody["client_first_seen_within_an_hour"]), (&json!("unknown"), &json!(false)));
        assert_eq!((&nobody["inside_tool_definition_schema"], &nobody["streamed_answer"]), (&json!(true), &json!(false)));
        for path in ["parts[].args.{*}", "x.arguments", "a.input.b"] {
            assert_eq!(alone(base(path))["inside_tool_call_arguments"], true, "{path}");
        }
        assert_eq!(alone(ShapeChange { event: "done".into(), ..base("x") })["streamed_answer"], true);
        assert_eq!(alone(ShapeChange { endpoint: "m:streamGenerate".into(), ..base("x") })["streamed_answer"], true);
        assert_eq!(alone(base("x"))["streamed_answer"], false);
    }

    #[test]
    fn a_path_becomes_a_pattern() {
        for (path, pattern, leaf) in [
            ("messages[].content[].cache_control", "messages.*.content.*.cache_control", "cache_control"),
            ("tools[].input_schema.properties.{*}.encrypted", "tools.*.input_schema.properties.*.encrypted", "encrypted"),
            ("args.{*}", "args.*", "args"),
            ("{*}", "*", ""),
        ] {
            assert_eq!((field_pattern(path).as_str(), field_leaf(pattern)), (pattern, leaf));
        }
    }

    #[test]
    fn a_text_names_a_field_as_a_whole_word() {
        for (text, named) in [
            ("max_uses: Extra inputs", true),
            ("tools.0.max_uses", true),
            ("'max_uses'", true),
            ("max_uses_extra then max_uses", true),
            ("max_uses_extra", false),
            ("no-max_uses", false),
            ("xmax_uses", false),
            ("max_uses2", false),
            ("max", false),
            ("", false),
            ("émax_usesé", true),
        ] {
            assert_eq!(names_field(text, "max_uses"), named, "{text}");
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_confident_benign_change_is_acknowledged_alone() {
        const VERDICTS: &[(&str, &str, f64)] = &[
            ("stream", NEW_CLIENT, 0.9),
            ("choices[].delta", PROVIDER_CHANGE, 0.8),
            ("tools", NEW_CLIENT, 0.4),
            ("messages[].tool_calls", NEW_CLIENT, 0.9),
            ("response.parts[].args.{*}", DATA_NOISE, 0.7),
        ];
        let (url, log) = jev(VERDICTS).await;
        let api = api(&[("typesafe", &url)]).await;
        // Without an account of the decision model the review of the first version is not on.
        assert!(!api.review_config().await.enabled);
        connect(&api, "typesafe", "k").await;
        for c in [
            ShapeChange { client: "hermes".into(), sample: "s".repeat(300), ..change("codex", "request", "stream") },
            change("codex", "response", "choices[].delta"),
            change("codex", "request", "tools"),
            ShapeChange { client: "hermes".into(), ..change("github", "request", "messages[].tool_calls") },
            change("codex", "response", "response.parts[].args.{*}"),
        ] {
            add(&api, c).await;
        }
        // An answer of github failed after its change: no acknowledgement without a person.
        refuse(&api, "github", "no").await;
        assert_eq!(api.review_pending(&Ctx::default()).await, Ok(5));
        let all = changes(&api).await;
        for (path, verdict, acked, note) in [
            ("stream", NEW_CLIENT, true, ""),
            ("choices[].delta", PROVIDER_CHANGE, false, "a likely provider change; no resolver is set"),
            ("tools", NEW_CLIENT, false, "the decision model was not sure; no resolver is set"),
            ("messages[].tool_calls", NEW_CLIENT, false, "answers failed since the change; no resolver is set"),
            ("response.parts[].args.{*}", DATA_NOISE, true, ""),
        ] {
            let c = &all[path];
            assert_eq!((c.verdict.as_str(), c.acked, c.auto_acked, c.verdict_note.as_str()), (verdict, acked, acked, note), "{path}");
        }
        let states: Vec<_> = log.lock().iter().map(|(_, body)| state_of(body)).collect();
        let of = |path: &str| states.iter().find(|s| s["path"] == path).unwrap();
        assert_eq!(of("messages[].tool_calls")["facts"]["failed_answers_since"], 1);
        assert_eq!(of("stream")["sample_start"], "s".repeat(200));
        // Nothing is left to judge, and nothing is judged when the review is off.
        assert_eq!(api.review_pending(&Ctx::default()).await, Ok(0));
        assert_eq!(post(&api, "/drift/review", r#"{"enabled":false}"#).await.0, 200);
        add(&api, change("codex", "request", "stream_options")).await;
        assert_eq!(api.review_pending(&Ctx::default()).await, Ok(0));
        assert_eq!(log.lock().len(), 5);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn the_settings_name_models_that_can_do_the_work() {
        let api = api(&[]).await;
        for (body, status, part) in [
            (r#"{"decisionModel":"groq/llama"}"#, 400, "decisionModel: a System One model"),
            (r#"{"resolverModel":"typesafe/jev-latest"}"#, 400, "resolverModel: a chat model"),
            (r#"{"resolverModel":"nobody/x"}"#, 400, "resolverModel: a chat model"),
            (r#"{"decisionModel":"","enabled":true}"#, 200, r#""enabled":false"#),
            (r#"{"ackConfidence":0.2}"#, 400, "ackConfidence: 0.5 to 0.99"),
            (r#"{"ackConfidence":1}"#, 400, "ackConfidence: 0.5 to 0.99"),
            ("[]", 400, "bad json"),
            (
                r#"{"enabled":true,"decisionModel":" typesafe/jev-latest ","ackConfidence":0.7}"#,
                200,
                r#""ackConfidence":0.7,"decisionModel":"typesafe/jev-latest","enabled":true,"lastError":"","ready":false"#,
            ),
            // What a change leaves out keeps its value.
            (r#"{"resolverModel":"groq/llama"}"#, 200, r#""ackConfidence":0.7,"decisionModel":"typesafe/jev-latest","enabled":true"#),
            (r#"{"run":true}"#, 502, "no active account serves the decision model typesafe/jev-latest"),
        ] {
            let (got, text) = post(&api, "/drift/review", body).await;
            assert!(got == status && text.contains(part), "{body}: {got} {text}");
        }
    }

    const RESOLVED: &[(&str, &str)] = &[
        ("usage.cached", r#"{"cause":"optional_field_flap","action":"acknowledge","reason":"optional usage field"}"#),
        ("choices[].x_new", r#"{"cause":"provider_format_change","action":"acknowledge","reason":"a new answer field"}"#),
        ("anti_cheat", r#"{"cause":"new_client_usage","action":"blacklist","reason":"the provider rejects it"}"#),
        ("tools", r#"{"cause":"new_client_usage","action":"blacklist","reason":"try stripping"}"#),
        ("stream", r#"{"cause":"new_client_usage","action":"acknowledge","reason":"streaming client"}"#),
    ];
    const ON: &str = r#"{"enabled":true,"decisionModel":"typesafe/jev-latest","resolverModel":"groq/llama-3.3-70b"}"#;

    #[tokio::test(flavor = "current_thread")]
    async fn the_resolver_settles_everything_else() {
        const VERDICTS: &[(&str, &str, f64)] = &[
            ("usage.cached", OPTIONAL_FLAP, 0.4),
            ("choices[].x_new", PROVIDER_CHANGE, 0.9),
            ("anti_cheat", NEW_CLIENT, 0.8),
            ("tools", NEW_CLIENT, 0.3),
            ("stream", NEW_CLIENT, 0.95),
        ];
        let ((decision, _), (chat, asked), (telegram, sent)) =
            tokio::join!(jev(VERDICTS), resolver(RESOLVED), server(|_| (200, "{}".into())));
        let api = api(&[("typesafe", &decision), ("groq", &chat), ("telegram", &telegram)]).await;
        connect(&api, "typesafe", "k").await;
        connect(&api, "groq", "k").await;
        add_channel(&api).await;
        assert_eq!(post(&api, "/drift/review", ON).await.0, 200);
        for (direction, path) in [
            ("response", "usage.cached"),
            ("response", "choices[].x_new"),
            ("request", "anti_cheat"),
            ("request", "tools"),
            ("request", "stream"),
        ] {
            add(&api, change("codex", direction, path)).await;
        }
        refuse(&api, "codex", "anti_cheat: Extra inputs are not permitted").await;
        let (status, text) = post(&api, "/drift/review", r#"{"run":true}"#).await;
        assert!(status == 200 && text.contains(r#""judged":5"#), "{text}");
        let all = changes(&api).await;
        // Answers failed since, so the sure verdict on stream went to the resolver too.
        assert!(all.values().all(|c| c.acked && c.resolved && c.verdict_by == "groq/llama-3.3-70b"), "{all:?}");
        assert_eq!(all["tools"].verdict_note, "try stripping (not blacklisted: the request needs tools)");
        assert_eq!(all["anti_cheat"].verdict_note, "the provider rejects it (blacklisted anti_cheat)");
        assert_eq!((review_filters(&api).await, asked.lock().len()), (vec!["codex:field:anti_cheat".to_owned()], 5));
        let alerts = alerts(&sent);
        assert!(alerts.len() == 1 && alerts[0].starts_with("🛡 <b>Drift: blacklisted anti_cheat</b>"), "{alerts:?}");
        assert!(alerts[0].ends_with("Field added on chat/completions\nRefused requests since: 1"), "{alerts:?}");
    }

    /// The text of a key's request can steer the model, so its change installs nothing.
    #[tokio::test(flavor = "current_thread")]
    async fn a_change_of_a_key_waits_for_the_owner() {
        const VERDICTS: &[(&str, &str, f64)] = &[("anti_cheat", NEW_CLIENT, 0.4)];
        let ((decision, _), (chat, _)) = tokio::join!(jev(VERDICTS), resolver(RESOLVED));
        let api = api(&[("typesafe", &decision), ("groq", &chat)]).await;
        connect(&api, "typesafe", "k").await;
        connect(&api, "groq", "k").await;
        post(&api, "/drift/review", ON).await;
        let c = ShapeChange { client_key_id: "key1".into(), ..change("groq", "request", "anti_cheat") };
        add(&api, c.clone()).await;
        refuse(&api, "groq", "anti_cheat: Extra inputs are not permitted").await;
        assert_eq!(api.review_pending(&Ctx::default()).await, Ok(1));
        assert!(changes(&api).await["anti_cheat"].verdict_note.starts_with("the owner must approve"));
        let facts = Facts { all: Value::Null, failed: 1 };
        assert_eq!(api.auto_blacklist(&c, &facts).await, "not blacklisted: the owner must approve");
        assert!(review_filters(&api).await.is_empty());
        // The same change of nobody's key is acted on.
        let c = ShapeChange { client_key_id: String::new(), ..c };
        assert_eq!(api.auto_blacklist(&c, &facts).await, "blacklisted anti_cheat");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_blacklist_needs_the_evidence() {
        let api = api(&[]).await;
        for message in [
            "messages.1.content.0.cache_control: Extra inputs are not permitted; tools.0.input_schema.properties.q.encrypted: unknown keyword",
            "max_uses_extra: Extra inputs are not permitted",
        ] {
            refuse(&api, "codex", message).await;
        }
        let limited = UpstreamError {
            provider: "codex".into(),
            status: 429,
            class: super::super::errlog::FAKE_429.into(),
            message: "output_config".into(),
            ..UpstreamError::default()
        };
        api.store.run(move |db| db.add_upstream_error(&limited)).await.unwrap();
        let request = |path: &str| change("codex", "request", path);
        for (c, failed, want) in [
            (change("codex", "response", "x"), 1, "not blacklisted: only a new request field can be"),
            (ShapeChange { kind: "removed".into(), ..request("x") }, 1, "not blacklisted: only a new request field can be"),
            (request("x"), 0, "not blacklisted: no answer failed since"),
            (request("messages"), 1, "not blacklisted: the request needs messages"),
            (request("messages[].content"), 1, "not blacklisted: the request needs messages.*.content"),
            (request("tools[].name"), 1, "not blacklisted: the request needs tools.*.name"),
            (request("tools[].max_uses"), 1, "not blacklisted: no refusal names max_uses"),
            // A 429 says nothing against a field.
            (request("output_config"), 1, "not blacklisted: no refusal names output_config"),
            (request("messages[].content[].cache_control"), 1, "blacklisted messages.*.content.*.cache_control"),
            (request("messages[].content[].cache_control"), 1, "already blacklisted messages.*.content.*.cache_control"),
            (
                ShapeChange { kind: "type".into(), ..request("tools[].input_schema.properties.{*}.encrypted") },
                1,
                "blacklisted tools.*.input_schema.properties.*.encrypted",
            ),
        ] {
            assert_eq!(api.auto_blacklist(&c, &Facts { all: Value::Null, failed }).await, want, "{}", c.path);
        }
        let want = ["codex:field:messages.*.content.*.cache_control", "codex:field:tools.*.input_schema.properties.*.encrypted"];
        assert_eq!(review_filters(&api).await, want);
    }

    /// Two passes over the same changes would pay every model call twice. A busy pass is no failure of the model.
    #[tokio::test(flavor = "current_thread")]
    async fn one_pass_runs_at_a_time() {
        let (entered, release) = (Arc::new(Semaphore::new(0)), Arc::new(Semaphore::new(0)));
        let gates = (entered.clone(), release.clone());
        let decision = upstream(move |_| {
            let (entered, release) = gates.clone();
            async move {
                entered.add_permits(1);
                release.acquire().await.unwrap().forget();
                cause(DATA_NOISE, 0.9)
            }
        });
        let (telegram, sent) = server(|_| (200, "{}".into())).await;
        let api = api(&[("typesafe", &decision.await), ("telegram", &telegram)]).await;
        connect(&api, "typesafe", "k").await;
        add_channel(&api).await;
        for path in ["a_new", "b_new", "c_new"] {
            add(&api, change("codex", "request", path)).await;
        }
        let first = tokio::spawn({
            let api = api.clone();
            async move { api.review_pending(&Ctx::default()).await }
        });
        entered.acquire().await.unwrap().forget();
        assert_eq!(api.review_pending(&Ctx::default()).await, Err(ReviewError::Running));
        assert_eq!(post(&api, "/drift/review", r#"{"run":true}"#).await, (409, r#"{"error":"a review is already running"}"#.to_owned()));
        api.review_once().await;
        assert!(!api.review.is_paused() && api.review.last_error().is_empty() && alerts(&sent).is_empty());
        release.add_permits(3);
        assert_eq!(first.await.unwrap(), Ok(3));
        assert_eq!(entered.available_permits(), 2);
        // The lock is free again.
        assert_eq!(api.review_pending(&Ctx::default()).await, Ok(0));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_failed_model_pauses_the_review_and_alerts_once() {
        let ((decision, asked), (telegram, sent)) =
            tokio::join!(server(|_| (400, r#"{"error":{"message":"no credit"}}"#.into())), server(|_| (200, "{}".into())));
        let api = api(&[("typesafe", &decision), ("telegram", &telegram)]).await;
        connect(&api, "typesafe", "k").await;
        add_channel(&api).await;
        for path in ["a_new", "b_new"] {
            add(&api, change("codex", "request", path)).await;
        }
        api.review_once().await;
        // It stops at the first failure.
        assert!(asked.lock().len() == 1 && api.review.is_paused());
        let error = api.review.last_error();
        assert!(error.starts_with("typesafe/jev-latest: 400 ") && error.contains("no credit"), "{error}");
        api.review_once().await;
        let alerts = alerts(&sent);
        assert!(
            alerts.len() == 1 && alerts[0].starts_with("🛡 <b>Drift review paused for 10 minutes</b>\ntypesafe/jev-latest: 400"),
            "{alerts:?}"
        );
        assert_eq!(post(&api, "/drift/review", r#"{"run":true}"#).await.0, 502);
        assert!(api.review.is_paused());
        // A pass that works, asked for by a person, ends the pause.
        api.store.run(|db| db.ack_shape_changes(&[])).await.unwrap();
        assert_eq!(post(&api, "/drift/review", r#"{"run":true}"#).await.0, 200);
        assert!(!api.review.is_paused() && api.review.last_error().is_empty());
    }
}
