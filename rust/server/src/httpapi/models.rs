//! The model lists of the dashboard, and the tests of a model and of an account.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use serde_json::{Value, json};
use tokio::time::Instant;

use super::Api;
use super::ctx::Ctx;
use super::http::{Req, Writer};
use super::principal::Principal;
use super::profiles::read_object;
use intact_core::gojson::{self, text};
use intact_core::util::{Mutex, head, rfc3339};
use intact_parts::provider;
use intact_store::{DbError, ProviderModel};

const TEST_TIMEOUT: Duration = Duration::from_secs(90);

/// Travels with a model test.
#[derive(Default)]
pub struct TestRun {
    /// The one account to use, or "".
    pub pin: String,
    /// The account that was tried last.
    pub used: Mutex<String>,
}

/// The outcome of one model test.
#[derive(Clone, Default, Debug, Serialize)]
pub struct ModelTest {
    pub ok: bool,
    pub status: u16,
    pub ms: i64,
    pub message: String,
    /// The connection that answered.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub account: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub model: String,
    /// The switch of the model after the test, when the test set it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active: Option<bool>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct ModelsBody {
    models: Option<Vec<String>>,
    active: Option<bool>,
    model: Option<String>,
    /// Pins a test to one connection id.
    account: Option<String>,
}

/// Whether a refusal asks for a tools array, as a tool-call-only model answers a plain prompt.
fn needs_tools(message: &str) -> bool {
    let m = message.to_lowercase();
    m.contains("tools") && ["require", "non-empty", "must"].iter().any(|word| m.contains(word))
}

/// The result of a chat test call: whether the model answered, and what to show of it.
fn read_answer(status: u16, raw: &[u8]) -> (bool, String) {
    let d = gojson::parse(raw).unwrap_or_default();
    let choice = &d["choices"][0]["message"];
    if status == 200 && d["choices"].as_array().is_some_and(|c| !c.is_empty()) {
        let mut message = text(&choice["content"]).trim().to_owned();
        if message.is_empty() && choice["tool_calls"].as_array().is_some_and(|c| !c.is_empty()) {
            message = "(tool call)".into();
        }
        if message.is_empty() && !text(&choice["reasoning_content"]).is_empty() {
            message = "(reasoning only)".into();
        }
        return (true, message);
    }
    let error = d.get("error").and_then(|_| gojson::top_level_value(raw, "error"));
    let message = match error {
        Some(at) => match text(&d["error"]["message"]) {
            "" => String::from_utf8_lossy(&raw[at]).trim_matches('"').to_owned(),
            message => message.to_owned(),
        },
        None => String::from_utf8_lossy(raw).trim().to_owned(),
    };
    (false, message)
}

fn account_test_key(id: &str) -> String {
    format!("account-test:{id}")
}

impl Api {
    /// Sends a test through the /v1 path that a client uses, so translation and failover are tested too.
    pub async fn test_call(self: &Arc<Self>, ctx: &Ctx, path: &str, body: Vec<u8>) -> (u16, i64, Vec<u8>) {
        let mut r = Req::internal(ctx.clone().within(TEST_TIMEOUT).by(Principal::job()), path, body);
        let mut w = Writer::memory();
        let start = Instant::now();
        self.v1(&mut r, &mut w).await;
        (w.status(), start.elapsed().as_millis() as i64, w.body().to_vec())
    }

    /// Tests one model, on the account `pin` when set, else on any account of the provider as a client call would.
    pub async fn run_model_test(self: &Arc<Self>, ctx: &Ctx, prov: &str, model: &str, pin: &str) -> ModelTest {
        let run = Arc::new(TestRun { pin: pin.to_owned(), used: Mutex::new(String::new()) });
        let mut ctx = ctx.clone();
        ctx.test = Some(Arc::clone(&run));
        let mut result = if provider::lookup(prov).is_some_and(|p| p.api == "typesafe") {
            self.run_typesafe_test(&ctx, prov, model).await
        } else {
            let first = self.chat_test(&ctx, prov, model, false).await;
            if !first.ok && first.status == 400 && needs_tools(&first.message) {
                self.chat_test(&ctx, prov, model, true).await
            } else {
                first
            }
        };
        result.account = run.used.lock().clone();
        result.model = model.to_owned();
        result
    }

    async fn chat_test(self: &Arc<Self>, ctx: &Ctx, prov: &str, model: &str, with_tool: bool) -> ModelTest {
        let mut messages = vec![json!({"role": "user", "content": "Reply with the single word OK."})];
        if let Some(p) = provider::lookup(prov).filter(|p| !p.test_system.is_empty()) {
            messages.insert(0, json!({"role": "system", "content": p.test_system}));
        }
        let mut body = json!({"model": format!("{prov}/{model}"), "max_tokens": 64, "messages": messages});
        if with_tool {
            // For a model that only answers with a tool call.
            body["tools"] = json!([{"type": "function", "function": {"name": "ok", "description": "Say OK.",
                "parameters": {"type": "object", "properties": {}}}}]);
        }
        let (status, ms, raw) = self.test_call(ctx, "/v1/chat/completions", gojson::marshal(&body)).await;
        let (ok, mut message) = read_answer(status, &raw);
        message.truncate(head(&message, 300).len());
        ModelTest { ok, status, ms, message, ..ModelTest::default() }
    }

    /// The model table, for MCP and the API.
    pub async fn model_rows(self: &Arc<Self>, ctx: &Ctx, prov: &str) -> Result<Vec<ProviderModel>, DbError> {
        self.catalog_ids(ctx, prov).await;
        let id = prov.to_owned();
        self.store.run(move |db| db.list_models(&id)).await
    }

    /// The model of an account test: one that passed last, else the first one that is on.
    async fn account_test_model(self: &Arc<Self>, ctx: &Ctx, prov: &str) -> String {
        let rows = self.model_rows(ctx, prov).await.unwrap_or_default();
        let found = rows.iter().find(|m| m.active && m.test_ok).or_else(|| rows.iter().find(|m| m.active)).or_else(|| rows.first());
        found.map_or_else(String::new, |m| m.model.clone())
    }

    /// Tests one account and keeps the result, which is served with the account. The error carries its status.
    pub async fn run_account_test(self: &Arc<Self>, ctx: &Ctx, id: &str, model: &str) -> Result<Value, (u16, String)> {
        let Some(conn) = self.connection(id).await else { return Err((404, "no such account".into())) };
        let model = if model.is_empty() { self.account_test_model(ctx, &conn.provider).await } else { model.to_owned() };
        if model.is_empty() {
            return Err((400, "the provider lists no model to test".into()));
        }
        let res = self.run_model_test(ctx, &conn.provider, &model, &conn.id).await;
        let saved = json!({"ok": res.ok, "status": res.status, "ms": res.ms, "message": res.message,
            "model": model, "at": rfc3339(jiff::Timestamp::now())});
        let (key, raw) = (account_test_key(id), gojson::marshal_string(&saved));
        let _ = self.store.run(move |db| db.set_setting(&key, &raw)).await;
        Ok(saved)
    }

    /// {"model":"…"}, or no body for the model that intact picks.
    pub async fn test_account(self: &Arc<Self>, r: &mut Req, w: &mut Writer) {
        let model = read_object::<ModelsBody>(r, 1 << 16).await.and_then(|b| b.model).unwrap_or_default();
        match self.run_account_test(&r.ctx, r.var("id"), &model).await {
            Ok(saved) => w.json(&saved).await,
            Err((status, message)) => w.error(status, &message).await,
        }
    }

    /// The last test of every account, by connection id.
    pub async fn account_tests(self: &Arc<Self>, _: &mut Req, w: &mut Writer) {
        let out = self
            .store
            .run(|db| {
                let connections = db.list_connections().unwrap_or_default();
                let stored = connections.into_iter().filter_map(|c| {
                    let raw = db.get_setting(&account_test_key(&c.id)).ok()?;
                    Some((c.id, RawValue::from_string(raw).ok()?))
                });
                stored.collect::<BTreeMap<_, _>>()
            })
            .await;
        w.json(&out).await;
    }

    /// The models of a provider with their switch and last test, and the policy of the provider.
    pub async fn provider_model_table(self: &Arc<Self>, r: &mut Req, w: &mut Writer) {
        let prov = r.var("id").to_owned();
        if r.query_value("refresh") == "1" {
            self.refresh_catalog(&r.ctx, &prov).await;
        } else {
            self.catalog_ids(&r.ctx, &prov).await;
        }
        let id = prov.clone();
        let Ok(list) = self.store.run(move |db| db.list_models(&id)).await else { return w.error(500, "cannot read models").await };
        let entry = self.cat.get(&prov);
        let ids: Vec<String> = list.iter().map(|m| m.model.clone()).collect();
        let variants: BTreeMap<&String, Vec<String>> = entry.iter().flat_map(|e| &e.groups).map(|(base, g)| (base, g.levels())).collect();
        // Go has a zero time for a provider that it never read, and a nil map for one that says nothing.
        let fetched_at = entry.as_ref().map_or_else(|| "0001-01-01T00:00:00Z".to_owned(), |e| rfc3339(e.read_at));
        let info = entry.as_ref().map(|e| &e.info).filter(|info| !info.is_empty());
        let arena = self.arena_for(&prov, &ids).await;
        let policy = self.model_policy(&prov).await;
        let out = intact_core::object! {
            "models": list, "ok": entry.as_ref().is_some_and(|e| e.ok), "fetchedAt": fetched_at, "variants": variants, "info": info,
            "arena": arena, "arenaMeta": self.arena_meta(), "policy": policy, "running": self.auto.is_running(&prov)
        };
        w.json(&out).await;
    }

    /// The last list answer of the provider, as it came.
    pub async fn provider_models_raw(self: &Arc<Self>, r: &mut Req, w: &mut Writer) {
        let prov = r.var("id");
        self.catalog_ids(&r.ctx, prov).await;
        let Some(raw) = self.cat.get(prov).and_then(|e| e.raw.clone()) else {
            return w.error(404, "no list answer from this provider").await;
        };
        w.set("Content-Type", "application/json");
        let _ = w.write(&raw).await;
    }

    async fn read_models(r: &mut Req, w: &mut Writer) -> Option<ModelsBody> {
        let body = read_object::<ModelsBody>(r, 4 << 20).await;
        if body.is_none() {
            w.error(400, "bad json").await;
        }
        body
    }

    /// {"models":[…],"active":bool}
    pub async fn set_models_active(self: &Arc<Self>, r: &mut Req, w: &mut Writer) {
        let Some(b) = Self::read_models(r, w).await else { return };
        let (prov, models, active) = (r.var("id").to_owned(), b.models.unwrap_or_default(), b.active.unwrap_or_default());
        match self.store.run(move |db| db.set_models_active(&prov, &models, active)).await {
            Ok(n) => w.json(&json!({"updated": n})).await,
            Err(_) => w.error(500, "cannot update models").await,
        }
    }

    /// {"models":[…]}
    pub async fn delete_models(self: &Arc<Self>, r: &mut Req, w: &mut Writer) {
        let Some(b) = Self::read_models(r, w).await else { return };
        let (prov, models) = (r.var("id").to_owned(), b.models.unwrap_or_default());
        match self.store.run(move |db| db.delete_models(&prov, &models)).await {
            Ok(n) => w.json(&json!({"deleted": n})).await,
            Err(_) => w.error(500, "cannot delete models").await,
        }
    }

    /// {"model":"…","account":"…"}: tests one model and records the outcome.
    pub async fn test_model(self: &Arc<Self>, r: &mut Req, w: &mut Writer) {
        let Some(b) = Self::read_models(r, w).await else { return };
        let (model, account) = (b.model.unwrap_or_default(), b.account.unwrap_or_default());
        if model.is_empty() {
            return w.error(400, "model is required").await;
        }
        let prov = r.var("id").to_owned();
        let mut res = self.run_model_test(&r.ctx, &prov, &model, &account).await;
        let (id, name, record) = (prov.clone(), model.clone(), res.clone());
        let _ = self.store.run(move |db| db.record_model_test(&id, &name, record.ok, record.ms, &record.message, &record.account)).await;
        // Under auto test, a test decides the switch whoever runs it.
        let policy = self.model_policy(&prov).await;
        if policy.auto_test {
            let on = res.ok && policy.wanted(&model);
            let _ = self.store.run(move |db| db.set_models_active(&prov, &[model], on)).await;
            res.active = Some(on);
        }
        w.json(&res).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_test_answer_is_read_in_each_shape() {
        for (status, raw, ok, want) in [
            (200, r#"{"choices":[{"message":{"content":" OK "}}]}"#, true, "OK"),
            (200, r#"{"choices":[{"message":{"content":null,"tool_calls":[{}]}}]}"#, true, "(tool call)"),
            (200, r#"{"choices":[{"message":{"reasoning_content":"hm"}}]}"#, true, "(reasoning only)"),
            (200, r#"{"choices":[]}"#, false, r#"{"choices":[]}"#),
            (400, r#"{"error":{"message":"no"}}"#, false, "no"),
            (500, r#"{"error":"down"}"#, false, "down"),
            (500, r#"{"error":{"code":1}}"#, false, r#"{"code":1}"#),
            (500, r#"{"error":null}"#, false, "null"),
            (502, " bad gateway\n", false, "bad gateway"),
        ] {
            assert_eq!(read_answer(status, raw.as_bytes()), (ok, want.to_owned()), "{raw}");
        }
        assert!(needs_tools("Tools are Required") && needs_tools("`tools` must be non-empty") && !needs_tools("tools not supported"));
    }
}
