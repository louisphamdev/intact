//! The management API as tools for an agent: the Model Context Protocol over Streamable HTTP at /mcp, opened by the
//! same tokens as the rest of the API. A tool answers with the data of one management route.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use serde::de::DeserializeOwned;
use serde_json::value::to_raw_value;
use serde_json::{Map, Value, json};

use super::Api;
use super::catalog::provider_for;
use super::contracts::finding_json;
use super::ctx::Ctx;
use super::driftreview::ReviewChange;
use super::http::{Req, Writer};
use super::principal::Principal;
use super::provdefs::mask_def;
use intact_core::gojson::{self, Raw, marshal, marshal_string};
use intact_core::object;
use intact_parts::provider::Def;
use intact_store::{DbError, ERR_FILTER_NOT_FOUND, ERR_NOT_FOUND, ErrorFilter, Filter, ShapeChangeFilter};

const PROTOCOL: &str = "2025-06-18";
const INSTRUCTIONS: &str =
    "Manage intact: accounts, models, usage, and the request filters (blacklist) applied before a request reaches a provider.";

/// The tools that a dashboard key may not run: it is the inference key of a machine and not the operator. They change
/// settings, move or read a credential, or read what another client sent. The /api routes hold the same bar, but the
/// calls below reach the handlers without a principal, so the gate must be here.
const ADMIN_TOOLS: [&str; 17] = [
    "set_account_active",
    "set_models_active",
    "test_account",
    "set_model_policy",
    "put_provider_def",
    "delete_provider_def",
    "add_filter",
    "update_filter",
    "delete_filter",
    "ack_drift_changes",
    "drift_review",
    "error_review",
    "put_notify_channel",
    "test_notify_channel",
    "delete_notify_channel",
    "list_notify_channels",
    "get_error",
];

/// How long the quota of one account may take.
const QUOTA_LIMIT: Duration = Duration::from_secs(20);

/// A value of the wanted type. Null and nothing are the zero value, and another type is none.
fn typed<T: Default + DeserializeOwned>(v: Option<Value>) -> Option<T> {
    serde_json::from_value::<Option<T>>(v.unwrap_or_default()).ok().map(Option::unwrap_or_default)
}

/// The arguments of a call. One of another type reads as if it was left out.
#[derive(Clone)]
struct Args(Map<String, Value>);

impl Args {
    fn raw_text(&self, key: &str) -> Option<&str> {
        self.0.get(key)?.as_str()
    }

    fn text(&self, key: &str) -> String {
        self.raw_text(key).unwrap_or("").trim().to_owned()
    }

    fn flag(&self, key: &str) -> Option<bool> {
        self.0.get(key)?.as_bool()
    }

    fn number(&self, key: &str) -> Option<f64> {
        self.0.get(key)?.as_f64()
    }

    fn int(&self, key: &str) -> i64 {
        self.number(key).unwrap_or(0.0) as i64
    }

    /// The ids to acknowledge. One that is no integer is an error: without it the list could be empty, and an empty
    /// list acknowledges every change.
    fn change_ids(&self) -> Result<Vec<i64>, String> {
        let ids = match self.0.get("ids") {
            None | Some(Value::Null) => return Ok(Vec::new()),
            Some(Value::Array(ids)) => ids,
            Some(_) => return Err("ids must be a list of integers".into()),
        };
        let int = |id: &Value| {
            let whole = id.as_f64().filter(|n| n.fract() == 0.0).map(|n| n as i64);
            whole.ok_or_else(|| {
                let id = if id.is_null() { "<nil>".into() } else { id.as_str().map_or_else(|| marshal_string(id), str::to_owned) };
                format!("ids must be a list of integers, got {id}")
            })
        };
        ids.iter().map(int).collect()
    }
}

/// The name and the arguments of a tools/call.
fn read_call(params: &str) -> Option<(String, Args)> {
    let mut call: Map<String, Value> = typed(Some(gojson::parse(params.as_bytes()).ok()?))?;
    Some((typed(call.remove("name"))?, Args(typed(call.remove("arguments"))?)))
}

/// `json.MarshalIndent(v, "", "  ")` of a text without white space between its tokens.
fn indent(json: &str) -> String {
    let mut out = String::with_capacity(json.len() * 2);
    let line = |out: &mut String, depth: usize| {
        out.push('\n');
        out.extend(std::iter::repeat_n("  ", depth));
    };
    let (mut depth, mut quoted, mut escape) = (0, false, false);
    let mut chars = json.chars().peekable();
    while let Some(c) = chars.next() {
        if quoted {
            quoted = escape || c != '"';
            escape = !escape && c == '\\';
            out.push(c);
            continue;
        }
        if matches!(c, '}' | ']') {
            depth -= 1;
            line(&mut out, depth);
        }
        out.push(c);
        match c {
            '"' => quoted = true,
            ':' => out.push(' '),
            ',' => line(&mut out, depth),
            '{' | '[' => match chars.next_if(|c| matches!(c, '}' | ']')) {
                Some(end) => out.push(end),
                None => {
                    depth += 1;
                    line(&mut out, depth);
                }
            },
            _ => {}
        }
    }
    out
}

/// The value of a tool as MCP content. The model reads an error as the result of the tool, so it can correct itself.
fn tool_result(result: Result<Vec<u8>, String>) -> Value {
    let content = |text: &str| json!([{"type": "text", "text": text}]);
    match result {
        Ok(value) => json!({"content": content(&indent(&String::from_utf8_lossy(&value)))}),
        Err(err) if err == ERR_NOT_FOUND || err == ERR_FILTER_NOT_FOUND => json!({"isError": true, "content": content("not found")}),
        Err(err) => json!({"isError": true, "content": content(&err)}),
    }
}

fn reason(err: DbError) -> String {
    err.message
}

/// Whether a filter of a list lets a value through. An empty one lets all through.
fn fits(want: &str, have: &str) -> bool {
    want.is_empty() || want == have
}

impl Api {
    /// Answers one JSON-RPC message.
    pub async fn mcp(self: &Arc<Self>, r: &mut Req, w: &mut Writer) {
        let message = r.read_json::<Option<BTreeMap<String, Raw>>>(1 << 20).await.map(Option::unwrap_or_default);
        let field = |key: &str| message.as_ref()?.get(key).map(|raw| raw.get());
        let text = |key: &str| match field(key) {
            Some(raw) => gojson::parse_as::<Option<String>>(raw.as_bytes()).ok().map(Option::unwrap_or_default),
            None => Some(String::new()),
        };
        let (Some(_), Some(_), Some(method)) = (&message, text("jsonrpc"), text("method")) else {
            return w.json(&json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32700, "message": "parse error"}})).await;
        };
        // A notification has no id and gets no answer.
        let Some(id) = message.as_ref().and_then(|m| m.get("id")).filter(|id| id.get() != "null") else { return w.write_header(202) };
        match self.rpc(&r.ctx.principal, &method, field("params").unwrap_or("")).await {
            Ok(result) => w.json(&object! {"jsonrpc": "2.0", "id": id, "result": result}).await,
            Err((code, text)) => w.json(&object! {"jsonrpc": "2.0", "id": id, "error": json!({"code": code, "message": text})}).await,
        }
    }

    /// Refuses the stream from the server to the client, which intact does not offer.
    pub async fn mcp_get(self: &Arc<Self>, r: &mut Req, w: &mut Writer) {
        w.set("Allow", "POST");
        w.error(405, &format!("POST JSON-RPC messages to {}", r.path)).await;
    }

    async fn rpc(self: &Arc<Self>, p: &Principal, method: &str, params: &str) -> Result<Raw, (i64, String)> {
        let result = match method {
            "initialize" => {
                let params = gojson::parse(params.as_bytes()).unwrap_or_default();
                let version = params["protocolVersion"].as_str().filter(|v| !v.is_empty()).unwrap_or(PROTOCOL);
                json!({"protocolVersion": version, "capabilities": {"tools": {}}, "serverInfo": {"name": "intact", "version": "1"},
                    "instructions": INSTRUCTIONS})
            }
            "ping" => json!({}),
            "tools/list" => return Ok(object! {"tools": gojson::parse_as::<Raw>(TOOLS.as_bytes()).unwrap_or_default()}),
            "tools/call" => {
                let (name, args) = read_call(params).ok_or((-32602, "invalid params".to_owned()))?;
                if ADMIN_TOOLS.contains(&name.as_str()) && !p.admin {
                    tool_result(Err("this tool needs the master token, not a dashboard key".into()))
                } else {
                    match self.run_tool(p, &name, &args).await.transpose() {
                        Some(result) => tool_result(result),
                        None => return Err((-32602, format!("unknown tool {name}"))),
                    }
                }
            }
            _ => return Err((-32601, format!("method not found: {method}"))),
        };
        Ok(to_raw_value(&result).expect("a Value is JSON"))
    }

    /// The JSON of a tool's value. `None` when no tool has this name.
    async fn run_tool(self: &Arc<Self>, p: &Principal, name: &str, args: &Args) -> Result<Option<Vec<u8>>, String> {
        let ctx = Ctx::default();
        let [id, prov] = ["id", "provider"].map(|key| args.text(key));
        Ok(Some(match name {
            "list_providers" => marshal(&self.provider_summary().await),
            "list_accounts" => {
                let mut list = self.store.run(|db| db.list_connections()).await.map_err(reason)?;
                list.retain(|c| fits(&prov, &c.provider));
                marshal(&list)
            }
            "set_account_active" => {
                let active = args.flag("active").unwrap_or(false);
                let done = json!({"id": id, "active": active});
                self.store.run(move |db| db.set_active(&id, active)).await.map_err(reason)?;
                marshal(&done)
            }
            "list_models" => {
                let mut all = Vec::new();
                for known in self.active_providers().await.iter().filter(|known| fits(&prov, known)) {
                    all.extend(self.provider_models(&ctx, known).await.iter().map(|model| format!("{known}/{model}")));
                }
                marshal(&all)
            }
            "list_provider_models" => marshal(&self.model_rows(&ctx, &prov).await.map_err(reason)?),
            "set_models_active" => {
                let models = args.0.get("models").and_then(Value::as_array).into_iter().flatten();
                let models: Vec<String> = models.filter_map(Value::as_str).map(str::to_owned).collect();
                let active = args.flag("active").unwrap_or(false);
                let updated = self.store.run(move |db| db.set_models_active(&prov, &models, active)).await.map_err(reason)?;
                marshal(&json!({"updated": updated}))
            }
            "test_account" => marshal(&self.run_account_test(&ctx, &id, &args.text("model")).await.map_err(|(_, text)| text)?),
            "get_model_rankings" => {
                let rows = self.model_rows(&ctx, &prov).await.map_err(reason)?;
                let ids: Vec<String> = rows.into_iter().map(|row| row.model).collect();
                marshal(&object! {"meta": self.arena_meta(), "models": self.arena_for(&prov, &ids).await})
            }
            "set_model_policy" => {
                let [auto_test, only_free] = ["autoTest", "onlyFree"].map(|key| args.flag(key).unwrap_or(false));
                marshal(&self.update_policy(&prov, auto_test, only_free).await?)
            }
            "list_provider_defs" => {
                let mut defs = self.store.run(|db| db.provider_defs()).await.map_err(reason)?;
                // The operator reads the credentials, so an edit that is saved again never stores a mask.
                if !p.admin {
                    defs = defs.into_iter().map(mask_def).collect();
                }
                marshal(&defs)
            }
            "put_provider_def" => {
                let def: Option<Def> = gojson::parse_as(&gojson::marshal_plain(&args.0.get("def")))?;
                marshal(&self.save_def(def.unwrap_or_default()).await?)
            }
            "delete_provider_def" => {
                self.remove_def(&id).await?;
                marshal(&json!({"deleted": true}))
            }
            "list_filters" => {
                let mut list = self.store.run(|db| db.list_filters()).await.map_err(reason)?;
                list.retain(|f| fits(&prov, &f.provider));
                marshal(&list)
            }
            "add_filter" => {
                let [kind, pattern, note] = ["kind", "pattern", "note"].map(|key| args.text(key));
                let enabled = args.flag("enabled").unwrap_or(true);
                marshal(&self.put_filter(Filter { id: String::new(), provider: prov, kind, pattern, note, enabled }).await?)
            }
            "update_filter" => {
                let list = self.store.run(|db| db.list_filters()).await.map_err(reason)?;
                let mut f = list.into_iter().find(|f| f.id == id).ok_or(ERR_FILTER_NOT_FOUND)?;
                let fields = [("provider", &mut f.provider), ("kind", &mut f.kind), ("pattern", &mut f.pattern), ("note", &mut f.note)];
                for (key, field) in fields {
                    if let Some(text) = args.raw_text(key) {
                        text.clone_into(field);
                    }
                }
                f.enabled = args.flag("enabled").unwrap_or(f.enabled);
                marshal(&self.put_filter(f).await?)
            }
            "delete_filter" => {
                let done = json!({"deleted": id});
                self.store.run(move |db| db.delete_filter(&id)).await.map_err(reason)?;
                self.reload_filters().await;
                marshal(&done)
            }
            "list_errors" => {
                let [class, signature, since] = ["class", "signature", "since"].map(|key| args.text(key));
                let [status, limit] = ["status", "limit"].map(|key| args.int(key));
                let filter = ErrorFilter { provider: prov, class, signature, since, status, limit, full: false };
                marshal(&self.store.run(move |db| db.list_upstream_errors(&filter)).await.map_err(reason)?)
            }
            "get_error" => {
                let id = args.int("id");
                let found = self.store.run(move |db| db.get_upstream_error(id)).await.map_err(reason)?;
                marshal(&found.ok_or("sql: no rows in result set")?)
            }
            "error_stats" => {
                let filter = ErrorFilter { provider: prov, since: args.text("since"), ..ErrorFilter::default() };
                marshal(&self.error_groups(filter).await.map_err(reason)?)
            }
            "list_drift_changes" => {
                let (direction, unacked) = (args.text("direction"), args.flag("unacked").unwrap_or(false));
                let filter =
                    ShapeChangeFilter { provider: prov, direction, unacked, since_id: args.int("since"), limit: args.int("limit") };
                let mut list = self.store.run(move |db| db.list_shape_changes(&filter)).await.map_err(reason)?;
                if !p.admin {
                    list.iter_mut().for_each(|change| change.sample.clear());
                }
                marshal(&list)
            }
            "ack_drift_changes" => {
                let ids = args.change_ids()?;
                marshal(&json!({"acked": self.store.run(move |db| db.ack_shape_changes(&ids)).await.map_err(reason)?}))
            }
            "drift_review" => {
                let model = |key: &str| args.raw_text(key).map(str::to_owned);
                let change = ReviewChange {
                    enabled: args.flag("enabled"),
                    decision_model: model("decisionModel"),
                    resolver_model: model("resolverModel"),
                    ack_confidence: args.number("ackConfidence"),
                    run: false,
                };
                if change.has_settings() {
                    self.update_review_config(change).await?;
                }
                let mut judged = None;
                if args.flag("run") == Some(true) {
                    judged = Some(self.review_pending(&ctx).await.map_err(|err| err.to_string())?);
                    self.review.resume();
                }
                let mut status = self.review_status().await;
                if let Some(n) = judged {
                    status.insert("judged".into(), n.into());
                }
                marshal(&status)
            }
            "list_drift_fields" => {
                let fields = self.drift.fields(&args.text("direction"), &prov, &args.text("endpoint"));
                marshal(&(!fields.is_empty()).then_some(fields))
            }
            "get_quota" => {
                let mut all = Vec::new();
                for c in self.store.run(|db| db.list_connections()).await.map_err(reason)? {
                    if c.is_active && fits(&prov, &c.provider) && provider_for(&c).is_some() {
                        all.push(self.quota_for(&ctx.clone().within(QUOTA_LIMIT), &c, false).await);
                    }
                }
                marshal(&all)
            }
            "get_usage" => {
                let day = args.text("day");
                let mut rows = self.store.run(|db| db.usage()).await.map_err(reason)?;
                rows.retain(|row| fits(&day, &row.day));
                marshal(&rows)
            }
            "list_contracts" => marshal(&self.contracts_index(&args.text("model")).await),
            "get_contract" => match args.text("model") {
                model if model.is_empty() => return Err("model is required".into()),
                model => marshal(&self.contract_of(&model).await?),
            },
            "list_contract_findings" => {
                if !self.is_caller_trusted(p).await {
                    return Err("unauthorized: caller is not trusted to read contract findings".into());
                }
                let [model, status] = ["model", "status"].map(|key| args.text(key));
                let list = self.store.run(move |db| db.list_contract_findings(&status, 0, true)).await.map_err(reason)?;
                marshal(&list.iter().filter(|f| fits(&model, &f.model)).map(finding_json).collect::<Vec<_>>())
            }
            _ => return self.run_handler(name, args).await,
        }))
    }

    /// The tools that are a dashboard handler: its JSON, or its error message as the error.
    async fn run_handler(self: &Arc<Self>, name: &str, args: &Args) -> Result<Option<Vec<u8>>, String> {
        let mut body = args.clone();
        if let Some(n) = args.number("minErrors") {
            body.0.insert("minErrors".into(), json!(n as i64));
        }
        let mut r = Req::internal(Ctx::default(), "/", marshal(&body.0));
        r.vars = vec![("id", args.text("id"))];
        let mut w = Writer::memory();
        match name {
            "error_review" => self.error_review(&mut r, &mut w).await,
            "list_error_verdicts" => self.error_verdicts(&mut r, &mut w).await,
            "list_notify_channels" => self.notify_info(&mut r, &mut w).await,
            "put_notify_channel" => self.put_channel(&mut r, &mut w).await,
            "test_notify_channel" => self.test_channel(&mut r, &mut w).await,
            "delete_notify_channel" => self.delete_channel(&mut r, &mut w).await,
            _ => return Ok(None),
        }
        let answer = gojson::parse(w.body()).unwrap_or_default();
        if w.status() < 400 {
            return Ok(Some(marshal(&answer)));
        }
        Err(answer["error"].as_str().map_or_else(|| format!("status {}", w.status()), str::to_owned))
    }
}

/// The tools as tools/list names them. The names, the texts and the order of the keys are part of the interface.
const TOOLS: &str = r#"[
{"name": "list_providers",
 "description": "List the providers intact can call and how many accounts each has.",
 "inputSchema": {"properties": {}, "type": "object"}},
{"name": "list_accounts",
 "description": "List stored accounts (never their credentials), optionally for one provider.",
 "inputSchema": {"properties": {"provider": {"type": "string"}}, "type": "object"}},
{"name": "set_account_active",
 "description": "Turn an account on or off. An inactive account is skipped by /v1.",
 "inputSchema": {"properties": {"active": {"type": "boolean"}, "id": {"type": "string"}}, "required": ["id", "active"], "type": "object"}},
{"name": "list_models",
 "description": "List the models callable through /v1 as <provider>/<model>, optionally for one provider.",
 "inputSchema": {"properties": {"provider": {"type": "string"}}, "type": "object"}},
{"name": "list_provider_models",
 "description": "List a provider's models with their on/off switch and the last test.",
 "inputSchema": {"properties": {"provider": {"type": "string"}}, "required": ["provider"], "type": "object"}},
{"name": "set_models_active",
 "description": "Switch models of a provider on or off. A model switched off is not listed in /v1/models nor served.",
 "inputSchema": {"properties": {"active": {"type": "boolean"}, "models": {"items": {"type": "string"}, "type": "array"}, "provider": {"type": "string"}}, "required": ["provider", "models", "active"], "type": "object"}},
{"name": "test_account",
 "description": "Test one account (connection id) with a short call, on model or on the provider's model that last passed. TypeSafe accounts get a System One test with known answers.",
 "inputSchema": {"properties": {"id": {"type": "string"}, "model": {"type": "string"}}, "required": ["id"], "type": "object"}},
{"name": "get_model_rankings",
 "description": "How strong a provider's models are: each model's LMArena leaderboard entry (Elo-style rating from human votes, rank and tier S–D) on the overall, coding and webdev boards. Models not on the leaderboard are left out.",
 "inputSchema": {"properties": {"provider": {"type": "string"}}, "required": ["provider"], "type": "object"}},
{"name": "set_model_policy",
 "description": "Set how a provider's models are switched on. autoTest: fetch the list, test every model and keep on only those that answer (re-run every 6 hours and for new models). onlyFree: only models whose name contains free are on, and only they are tested. Without autoTest, new models start on.",
 "inputSchema": {"properties": {"autoTest": {"type": "boolean"}, "onlyFree": {"type": "boolean"}, "provider": {"type": "string"}}, "required": ["provider", "autoTest", "onlyFree"], "type": "object"}},
{"name": "list_provider_defs",
 "description": "List the declared providers (added from the dashboard, the API or MCP rather than built in), with their definition. A dashboard key reads the credentials masked.",
 "inputSchema": {"properties": {}, "type": "object"}},
{"name": "put_provider_def",
 "description": "Declare a provider, or replace a declared provider's definition. def: {id, name, kind: apikey|oauth-code|oauth-device, api: openai|anthropic|responses|typesafe, baseUrl, authHeader?, authPrefix?, headers?, modelsUrl? (or \"none\" with models), models?, quotaUrl? (read with the account's credential; answers {plan, windows}; {accountId} only when baseUrl has it too), replayReasoning? (send thinking back as reasoning_content on tool-call turns; for DeepSeek/Kimi thinking mode), testSystem? (system prompt of intact's own test calls, for a provider that admits only a coding client's prompt, such as \"You are Codex.\"), color?, icon?, oauth?: {authorizeUrl|deviceCodeUrl, tokenUrl, clientId, clientSecret?, scope?, redirectUri?, verifyUrl?, noPkce?, jsonToken?, extra?}}.",
 "inputSchema": {"properties": {"def": {"type": "object"}}, "required": ["def"], "type": "object"}},
{"name": "delete_provider_def",
 "description": "Delete a declared provider that has no account left.",
 "inputSchema": {"properties": {"id": {"type": "string"}}, "required": ["id"], "type": "object"}},
{"name": "list_filters",
 "description": "List the request filters (the blacklist), optionally for one provider scope.",
 "inputSchema": {"properties": {"provider": {"description": "provider id, or \"*\" for every provider", "type": "string"}}, "type": "object"}},
{"name": "add_filter",
 "description": "Add a request filter. It applies to the next request, no restart.",
 "inputSchema": {"properties": {"enabled": {"type": "boolean"}, "kind": {"description": "field: dot path into the body (* matches any key or item); schema: key removed at every depth of tool schemas; system: regex of system-prompt lines to remove; header: request header not sent", "enum": ["field", "schema", "system", "header"], "type": "string"}, "note": {"type": "string"}, "pattern": {"type": "string"}, "provider": {"description": "provider id, or \"*\" for every provider", "type": "string"}}, "required": ["kind", "pattern"], "type": "object"}},
{"name": "update_filter",
 "description": "Change a filter; fields left out keep their value.",
 "inputSchema": {"properties": {"enabled": {"type": "boolean"}, "id": {"type": "string"}, "kind": {"description": "field: dot path into the body (* matches any key or item); schema: key removed at every depth of tool schemas; system: regex of system-prompt lines to remove; header: request header not sent", "enum": ["field", "schema", "system", "header"], "type": "string"}, "note": {"type": "string"}, "pattern": {"type": "string"}, "provider": {"description": "provider id, or \"*\" for every provider", "type": "string"}}, "required": ["id"], "type": "object"}},
{"name": "delete_filter",
 "description": "Delete a request filter.",
 "inputSchema": {"properties": {"id": {"type": "string"}}, "required": ["id"], "type": "object"}},
{"name": "list_errors",
 "description": "List the errors providers answered, newest first: every failed attempt, also the ones intact failed over from. Class is network, timeout, auth, rejected, rate_limit, fake_rate_limit (a 429 answered at once while quota was left: the provider refused the content) or server. Bodies are left out; get_error has them.",
 "inputSchema": {"properties": {"class": {"type": "string"}, "limit": {"type": "integer"}, "provider": {"type": "string"}, "signature": {"type": "string"}, "since": {"description": "RFC 3339 time", "type": "string"}, "status": {"type": "integer"}}, "type": "object"}},
{"name": "get_error",
 "description": "One provider error with its headers, the answer's body and the request that was sent.",
 "inputSchema": {"properties": {"id": {"type": "integer"}}, "required": ["id"], "type": "object"}},
{"name": "error_stats",
 "description": "Provider errors grouped by signature (status and message with ids and numbers removed): count, classes, first and last time, models, median latency. Start an analysis here.",
 "inputSchema": {"properties": {"provider": {"type": "string"}, "since": {"description": "RFC 3339 time", "type": "string"}}, "type": "object"}},
{"name": "list_drift_changes",
 "description": "List structure changes seen in traffic: fields a client started or stopped sending (direction request), or a provider started or stopped answering (direction response). Use it to decide what to blacklist.",
 "inputSchema": {"properties": {"direction": {"enum": ["request", "response"], "type": "string"}, "limit": {"type": "integer"}, "provider": {"type": "string"}, "since": {"type": "integer"}, "unacked": {"type": "boolean"}}, "type": "object"}},
{"name": "ack_drift_changes",
 "description": "Mark structure changes as reviewed: the ids given, or all of them when ids is empty.",
 "inputSchema": {"properties": {"ids": {"items": {"type": "integer"}, "type": "array"}}, "type": "object"}},
{"name": "error_review",
 "description": "The error review: a chat model (such as antigravity/gemini-3.8-flash) reads each recurring group of refused requests, fake 429s and sign-in errors, and proposes blacklisting what the provider refuses, switching off a model the provider dropped or an account whose sign-in is revoked, or leaving it. intact replays the failing request to check a rule before keeping it. Without arguments, its state. enabled needs a model. run judges the groups due now.",
 "inputSchema": {"properties": {"enabled": {"type": "boolean"}, "minErrors": {"type": "integer"}, "model": {"type": "string"}, "replay": {"type": "boolean"}, "run": {"type": "boolean"}}, "type": "object"}},
{"name": "list_error_verdicts",
 "description": "The error review's verdicts, newest first: the group (provider and signature), the action, whether it was applied and checked by a replay, the rule, model or account acted on, and why.",
 "inputSchema": {"properties": {}, "type": "object"}},
{"name": "list_notify_channels",
 "description": "The alert channels (secrets masked), the channel types with their fields, and the events a channel can take.",
 "inputSchema": {"properties": {}, "type": "object"}},
{"name": "put_notify_channel",
 "description": "Create an alert channel, or replace one with its id. type is telegram (config botToken, chatId, threadId for a forum topic, link) or webhook (config url, secret, link). events: the events it takes, empty for all. A secret left empty keeps the stored one.",
 "inputSchema": {"properties": {"config": {"type": "object"}, "enabled": {"type": "boolean"}, "events": {"items": {"type": "string"}, "type": "array"}, "id": {"type": "string"}, "name": {"type": "string"}, "type": {"type": "string"}}, "required": ["type"], "type": "object"}},
{"name": "test_notify_channel",
 "description": "Send a test alert to one channel.",
 "inputSchema": {"properties": {"id": {"type": "string"}}, "required": ["id"], "type": "object"}},
{"name": "delete_notify_channel",
 "description": "Delete an alert channel.",
 "inputSchema": {"properties": {"id": {"type": "string"}}, "required": ["id"], "type": "object"}},
{"name": "drift_review",
 "description": "The drift review: a System One decision model (such as typesafe/jev-latest) judges each structure change's cause and acknowledges the benign ones it is sure of; a resolver chat model (such as antigravity/gemini-3.8-flash), when set, settles every other change on its own: acknowledge, or blacklist a request field a provider refuses. Without arguments, its state. enabled needs a decisionModel. run judges the waiting changes now.",
 "inputSchema": {"properties": {"ackConfidence": {"type": "number"}, "decisionModel": {"type": "string"}, "enabled": {"type": "boolean"}, "resolverModel": {"type": "string"}, "run": {"type": "boolean"}}, "type": "object"}},
{"name": "list_drift_fields",
 "description": "List the field paths learned for a provider and direction, with their type and how often they were seen.",
 "inputSchema": {"properties": {"direction": {"enum": ["request", "response"], "type": "string"}, "endpoint": {"type": "string"}, "provider": {"type": "string"}}, "type": "object"}},
{"name": "get_quota",
 "description": "Read each active account's quota (rolling windows, resets, weekly and monthly pools, per-model shares) from the provider, or from the rate-limit headers of its last answer. The refresh parameter is ignored.",
 "inputSchema": {"properties": {"provider": {"type": "string"}, "refresh": {"type": "boolean"}}, "type": "object"}},
{"name": "get_usage",
 "description": "Daily token totals per account and model, optionally for one day (YYYY-MM-DD).",
 "inputSchema": {"properties": {"day": {"type": "string"}}, "type": "object"}},
{"name": "list_contracts",
 "description": "List model and tool contract indexes with contract version hash, last sample, and open finding counts.",
 "inputSchema": {"properties": {"model": {"type": "string"}}, "type": "object"}},
{"name": "get_contract",
 "description": "Get the learned contract of a model and the golden contract of each tool. Never returns hash or string lengths.",
 "inputSchema": {"properties": {"model": {"type": "string"}}, "required": ["model"], "type": "object"}},
{"name": "list_contract_findings",
 "description": "List contract discrepancies and findings with evidence. Trusted callers only.",
 "inputSchema": {"properties": {"model": {"type": "string"}, "status": {"type": "string"}}, "type": "object"}}
]"#;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::httpapi::oauth::tests::api;
    use intact_store::ShapeChange;

    /// The status and the body of the answer to one message.
    async fn send(api: &Arc<Api>, p: Principal, message: impl Into<bytes::Bytes>) -> (u16, String) {
        let (mut r, mut w) = (Req::internal(Ctx::default().by(p), "/mcp", message), Writer::memory());
        api.mcp(&mut r, &mut w).await;
        (w.status(), String::from_utf8(w.body().to_vec()).unwrap())
    }

    /// The text of a tool's answer, and whether it is an error.
    async fn call(api: &Arc<Api>, p: Principal, tool: &str, args: Value) -> (String, bool) {
        let message = marshal(&json!({"id": 1, "method": "tools/call", "params": {"name": tool, "arguments": args}}));
        let answer: Value = serde_json::from_str(&send(api, p, message).await.1).unwrap();
        (answer["result"]["content"][0]["text"].as_str().unwrap().to_owned(), answer["result"]["isError"] == true)
    }

    fn admin() -> Principal {
        Principal::admin("env")
    }

    #[tokio::test]
    async fn a_message_gets_the_answer_of_its_kind() {
        let api = api(&[]).await;
        let parse_error = r#"{"error":{"code":-32700,"message":"parse error"},"id":null,"jsonrpc":"2.0"}"#;
        let too_long = format!(r#"{{"id":1,"method":"ping","x":"{}"}}"#, "a".repeat(1 << 20));
        for (message, status, want) in [
            (
                r#"{"id":{ "b":1.0, "a":"<" },"method":"ping"} and more"#,
                200,
                r#"{"id":{"b":1.0,"a":"\u003c"},"jsonrpc":"2.0","result":{}}"#,
            ),
            (r#"{"method":"notifications/initialized"}"#, 202, ""),
            (r#"{"id":null,"method":"ping"}"#, 202, ""),
            ("null", 202, ""),
            ("[]", 200, parse_error),
            ("", 200, parse_error),
            (r#"{"id":1,"method":5}"#, 200, parse_error),
            (r#"{"id":1,"jsonrpc":2,"method":"ping"}"#, 200, parse_error),
            (&too_long, 200, parse_error),
            (r#"{"id":1,"method":"x"}"#, 200, r#"{"error":{"code":-32601,"message":"method not found: x"},"id":1,"jsonrpc":"2.0"}"#),
            (r#"{"id":1,"method":"tools/call"}"#, 200, r#"{"error":{"code":-32602,"message":"invalid params"},"id":1,"jsonrpc":"2.0"}"#),
            (
                r#"{"id":1,"method":"tools/call","params":{"name":"x"}}"#,
                200,
                r#"{"error":{"code":-32602,"message":"unknown tool x"},"id":1,"jsonrpc":"2.0"}"#,
            ),
        ] {
            let (got_status, got) = send(&api, admin(), message.to_owned()).await;
            assert_eq!((got_status, got.trim_end()), (status, want), "{:.60}", message);
        }
        let hello = send(&api, admin(), r#"{"id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05"}}"#).await.1;
        assert!(hello.contains(r#""protocolVersion":"2024-11-05","serverInfo":{"name":"intact""#), "{hello}");
        assert!(send(&api, admin(), r#"{"id":1,"method":"initialize"}"#).await.1.contains(PROTOCOL));
    }

    #[tokio::test]
    async fn every_tool_of_the_list_exists() {
        let api = api(&[]).await;
        let tools: Value = serde_json::from_str(TOOLS).unwrap();
        let names: Vec<&str> = tools.as_array().unwrap().iter().map(|tool| tool["name"].as_str().unwrap()).collect();
        assert!(ADMIN_TOOLS.iter().all(|name| names.contains(name)));
        for name in names {
            let ran = api.run_tool(&admin(), name, &Args(Map::new())).await;
            assert!(!matches!(ran, Ok(None)), "{name}");
        }
        assert!(matches!(api.run_tool(&admin(), "nope", &Args(Map::new())).await, Ok(None)));
    }

    /// The same as `POST /drift/review`: a run that worked ends the pause, a run that failed does not.
    #[tokio::test]
    async fn a_drift_review_that_works_ends_the_pause() {
        let api = api(&[]).await;
        api.review.pause("no credit");
        for (enabled, failed) in [(true, true), (false, false)] {
            let config = format!(r#"{{"enabled":{enabled},"decisionModel":"typesafe/jev-latest","ackConfidence":0.6}}"#);
            api.store.run(move |db| db.set_setting("drift-review-config", &config)).await.unwrap();
            let (text, is_error) = call(&api, admin(), "drift_review", json!({"run": true})).await;
            assert_eq!((is_error, api.review.is_paused()), (failed, failed), "{text}");
            assert!(failed || text.contains(r#""judged": 0"#) && text.contains(r#""lastError": """#), "{text}");
        }
    }

    #[tokio::test]
    async fn a_dashboard_key_reads_without_secrets_and_changes_nothing() {
        let (api, key) = (api(&[]).await, || Principal { key_id: "k".into(), name: "laptop".into(), ..Principal::default() });
        for tool in ADMIN_TOOLS {
            let refused = ("this tool needs the master token, not a dashboard key".to_owned(), true);
            assert_eq!(call(&api, key(), tool, json!({})).await, refused, "{tool}");
        }
        let change = ShapeChange { direction: "request".into(), provider: "p".into(), sample: "private".into(), ..ShapeChange::default() };
        api.store.run(move |db| db.add_shape_change(&change)).await.unwrap();
        let def = json!({"id": "mine", "name": "M", "kind": "apikey", "api": "openai", "baseUrl": "https://example.com/v1", "headers": {"X-Key": "private"}});
        assert!(!call(&api, admin(), "put_provider_def", json!({"def": def})).await.1);
        for tool in ["list_drift_changes", "list_provider_defs"] {
            assert!(call(&api, admin(), tool, json!({})).await.0.contains("private"), "{tool}");
            assert!(!call(&api, key(), tool, json!({})).await.0.contains("private"), "{tool}");
        }
        assert!(call(&api, key(), "list_contract_findings", json!({})).await.1);
    }

    #[tokio::test]
    async fn a_filter_is_added_changed_and_deleted() {
        let api = api(&[]).await;
        let (saved, _) =
            call(&api, admin(), "add_filter", json!({"provider": "groq", "kind": "field", "pattern": " reasoning_effort "})).await;
        let id = serde_json::from_str::<Value>(&saved).unwrap()["id"].clone();
        let change = json!({"id": id, "note": " n ", "pattern": 5, "enabled": false});
        let want = format!(
            "{{\n  \"id\": {id},\n  \"provider\": \"groq\",\n  \"kind\": \"field\",\n  \"pattern\": \"reasoning_effort\",\n  \"note\": \" n \",\n  \"enabled\": false\n}}"
        );
        assert_eq!(call(&api, admin(), "update_filter", change).await, (want, false));
        assert!(!call(&api, admin(), "delete_filter", json!({"id": id})).await.1);
        for tool in ["update_filter", "delete_filter"] {
            assert_eq!(call(&api, admin(), tool, json!({"id": id})).await, ("not found".to_owned(), true));
        }
    }

    #[test]
    fn an_id_that_is_no_integer_never_acknowledges_every_change() {
        let read = |ids: Value| Args(json!({"ids": ids}).as_object().unwrap().clone()).change_ids();
        assert_eq!(read(gojson::parse(b"[1,2.0]").unwrap()), Ok(vec![1, 2]));
        assert_eq!(read(json!(null)), Ok(vec![]));
        for (ids, got) in [
            (json!([1, "a"]), ", got a"),
            (json!([1.5]), ", got 1.5"),
            (json!([null]), ", got <nil>"),
            (json!([true]), ", got true"),
            (json!(5), ""),
        ] {
            assert_eq!(read(ids), Err(format!("ids must be a list of integers{got}")));
        }
    }

    #[test]
    fn a_text_is_indented_as_go_does_it() {
        let text = r#"{"a":[],"b":{},"c":[1,{"d":"x, \"{y}\\"}]}"#;
        let want = "{\n  \"a\": [],\n  \"b\": {},\n  \"c\": [\n    1,\n    {\n      \"d\": \"x, \\\"{y}\\\\\"\n    }\n  ]\n}";
        assert_eq!(indent(text), want);
        assert_eq!(indent("[]"), "[]");
    }
}
