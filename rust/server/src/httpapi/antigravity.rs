//! Google Antigravity (Cloud Code Assist): the project of an account, its models, and the envelope around a
//! Gemini request, written as the Antigravity CLI writes it.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tokio::time::Instant;

use super::Api;
use super::catalog::provider_for;
use super::ctx::Ctx;
use intact_core::gojson::{self, Raw, null_is_zero, text};
use intact_core::net::Call;
use intact_core::util::{Mutex, sha256, uuid_of};
use intact_parts::provider;
use intact_store::Connection;
use intact_translate::Signatures;

/// The thought signature of each function call for an hour, so a follow-up turn can hand it back with the call.
#[derive(Default)]
pub struct SigStore(Mutex<HashMap<String, (String, Instant)>>);

const SIG_TTL: Duration = Duration::from_secs(3600);

impl Signatures for SigStore {
    fn get(&self, id: &str) -> Option<String> {
        let all = self.0.lock();
        all.get(id).filter(|(_, at)| at.elapsed() < SIG_TTL).map(|(sig, _)| sig.clone())
    }

    fn put(&self, id: &str, sig: &str) {
        let mut all = self.0.lock();
        if all.len() > 10_000 {
            all.retain(|_, (_, at)| at.elapsed() <= SIG_TTL);
        }
        all.insert(id.to_owned(), (sig.to_owned(), Instant::now()));
    }
}

/// What fetchAvailableModels says about one model. The CLI copies these values into every request, so intact
/// reads them instead of guessing.
struct Model {
    supports_thinking: bool,
    thinking_budget: i64,
    max_output_tokens: i64,
    id: String,
    provider: String,
}

/// One turn. Role comes before parts, as the CLI writes it.
#[derive(Serialize, Deserialize, Default)]
struct Content {
    #[serde(default, deserialize_with = "null_is_zero")]
    role: String,
    #[serde(default)]
    parts: Option<Vec<Raw>>,
}

fn is_tool_result(part: &Raw) -> bool {
    part.get().trim_start().starts_with(r#"{"functionResponse""#)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Request {
    contents: Vec<Content>,
    #[serde(skip_serializing_if = "Option::is_none")]
    system_instruction: Option<Raw>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tools: Option<Vec<Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    labels: Option<BTreeMap<&'static str, String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    generation_config: Option<Map<String, Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_config: Option<Raw>,
    session_id: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Envelope<'a> {
    project: String,
    request_id: String,
    request: Request,
    model: &'a str,
    user_agent: &'static str,
    request_type: &'static str,
}

fn code_assist(url: String, token: &str, body: &Value) -> Call {
    Call::post_json(url, body).header("User-Agent", provider::ANTIGRAVITY_USER_AGENT).bearer(token).attempts(2)
}

impl Api {
    /// The Cloud project of an account. Cloud Code Assist is asked once and the answer is kept in the metadata
    /// of the connection.
    pub async fn antigravity_project(&self, ctx: &Ctx, connection: &Connection, token: &str) -> Result<String, String> {
        if let Some(project) = connection.meta.get("projectId").filter(|p| !p.is_empty()) {
            return Ok(project.clone());
        }
        let url = format!("{}/v1internal:loadCodeAssist", self.antigravity_base(connection));
        let call = code_assist(url, token, &json!({"metadata": {"ideType": "ANTIGRAVITY"}}));
        let (status, raw) = ctx
            .run(async {
                let mut answer = call.send().await?;
                Ok((answer.status, answer.read_some(1 << 20).await.0))
            })
            .await?;
        if status != 200 {
            return Err(format!("loadCodeAssist: status {status}"));
        }
        let answer = gojson::parse(&raw).unwrap_or_default();
        let project = match &answer["cloudaicompanionProject"] {
            Value::String(id) => id.clone(),
            other => text(&other["id"]).to_owned(),
        };
        if project.is_empty() {
            return Err("loadCodeAssist: no project for this account".into());
        }
        let (id, meta) = (connection.id.clone(), BTreeMap::from([("projectId".to_owned(), project.clone())]));
        let _ = self.store.run(move |db| db.set_meta(&id, &meta)).await;
        Ok(project)
    }

    fn antigravity_base(&self, connection: &Connection) -> String {
        self.overridden(&connection.provider).unwrap_or_else(|| provider_for(connection).unwrap_or_default().base_url)
    }

    /// Looks a model up in the cached list of its provider.
    fn antigravity_model(&self, provider: &str, model: &str) -> Option<Model> {
        let entry = self.cat.get(provider)?;
        let all = gojson::parse(entry.raw.as_deref()?).ok()?;
        let m = all["models"].get(model)?;
        Some(Model {
            supports_thinking: m["supportsThinking"].as_bool().unwrap_or(false),
            thinking_budget: m["thinkingBudget"].as_i64().unwrap_or(0),
            max_output_tokens: m["maxOutputTokens"].as_i64().unwrap_or(0),
            id: text(&m["model"]).to_owned(),
            provider: text(&m["modelProvider"]).to_owned(),
        })
    }

    /// Wraps an inner Gemini request for Cloud Code Assist in the shape that the Antigravity CLI sends.
    pub async fn antigravity_envelope(
        &self,
        ctx: &Ctx,
        connection: &Connection,
        token: &str,
        model: &str,
        inner: &[u8],
    ) -> Result<Vec<u8>, String> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Inner {
            #[serde(default, deserialize_with = "null_is_zero")]
            contents: Vec<Content>,
            system_instruction: Option<Raw>,
            #[serde(default, deserialize_with = "null_is_zero")]
            tools: Vec<Value>,
            #[serde(default, deserialize_with = "null_is_zero")]
            generation_config: Map<String, Value>,
            tool_config: Option<Raw>,
        }
        let project = self.antigravity_project(ctx, connection, token).await?;
        let Inner { mut contents, system_instruction, mut tools, generation_config: mut generation, tool_config } =
            gojson::parse_as(inner)?;
        let info = self.antigravity_model(&connection.provider, model);
        if info.as_ref().is_some_and(|m| m.provider == "MODEL_PROVIDER_GOOGLE") {
            contents = split_function_responses(contents);
        }
        for tool in &mut tools {
            for function in tool.get_mut("functionDeclarations").and_then(Value::as_array_mut).into_iter().flatten() {
                if let Some(schema) = function.get_mut("parameters") {
                    upper_schema_types(schema);
                }
            }
        }
        if let Some(info) = &info {
            if info.max_output_tokens > 0 {
                generation.insert("maxOutputTokens".into(), info.max_output_tokens.into());
            }
            generation.remove("thinkingConfig");
            if info.supports_thinking {
                let mut thinking = json!({"includeThoughts": true});
                // 0 is a catalog without the field; Gemini refuses a zero budget with thoughts on.
                if info.thinking_budget != 0 {
                    thinking["thinkingBudget"] = info.thinking_budget.into();
                }
                generation.insert("thinkingConfig".into(), thinking);
            }
        }
        // A conversation is named by its first turn, so every step of it carries the same trajectory.
        let first = contents.first().map(gojson::marshal_string).unwrap_or_default();
        let trajectory = stable_uuid(&format!("antigravity-trajectory:{first}"));
        let model_turns = contents
            .iter()
            .filter(|c| c.role == "model" && c.parts.as_ref().and_then(|p| p.first()).is_some_and(|p| !is_tool_result(p)))
            .count();
        let labels = info.map(|info| {
            let claude = (info.provider == "MODEL_PROVIDER_ANTHROPIC").to_string();
            BTreeMap::from([
                ("last_step_index", (contents.len() as i64 - 1).to_string()),
                ("model_enum", info.id),
                ("request_id", format!("{trajectory}-{model_turns}")),
                ("trajectory_id", trajectory.clone()),
                ("used_claude", claude.clone()),
                ("used_claude_conservative", claude),
                ("used_non_gemini_model", (info.provider != "MODEL_PROVIDER_GOOGLE").to_string()),
            ])
        });
        // The upstream cache follows the account, not this id: one stable id per account only makes the account
        // look like one client.
        let hash = sha256(format!("antigravity:{}", connection.id).as_bytes());
        let session = u64::from_be_bytes(hash[..8].try_into().expect("8 bytes")) & 0x7fff_ffff_ffff_ffff;
        let request_id = format!(
            "agent/{}/{}/{trajectory}/{}",
            stable_uuid(&format!("antigravity-session:{}", connection.id)),
            jiff::Timestamp::now().as_millisecond(),
            contents.len()
        );
        let request = Request {
            contents,
            system_instruction,
            tools: (!tools.is_empty()).then_some(tools),
            labels,
            generation_config: (!generation.is_empty()).then_some(generation),
            tool_config,
            session_id: format!("-{session}"),
        };
        Ok(gojson::marshal(&Envelope { project, request_id, request, model, user_agent: "antigravity", request_type: "agent" }))
    }

    /// Lists the models of an account with fetchAvailableModels: the ids, and the answer as it came.
    pub async fn antigravity_models(self: &Arc<Self>, ctx: &Ctx, connection: &Connection) -> Option<(Vec<String>, Vec<u8>)> {
        let token = self.secret_for(ctx, &connection.id).await.ok()?;
        let project = self.antigravity_project(ctx, connection, &token).await.unwrap_or_default();
        let url = format!("{}/v1internal:fetchAvailableModels", self.antigravity_base(connection));
        let call = code_assist(url, &token, &json!({"project": project}));
        let raw = ctx
            .run(async {
                let mut answer = call.send().await?;
                if answer.status == 200 { answer.read(8 << 20).await } else { Err(String::new()) }
            })
            .await
            .ok()?;
        let answer = gojson::parse(&raw).ok()?;
        // Deprecated models stay listed but refuse calls (400); the value names the replacement, which is listed
        // on its own.
        let gone = |id: &str| answer["deprecatedModelIds"].get(id).is_some();
        let listed = answer["models"].as_object().into_iter().flatten();
        let mut ids: Vec<String> =
            listed.filter(|(id, m)| m["isInternal"].as_bool() != Some(true) && !gone(id)).map(|(id, _)| id.clone()).collect();
        ids.sort();
        Some((ids, raw))
    }
}

/// Moves tool results into turns of their own with the model role, as the CLI does for a Gemini model.
fn split_function_responses(contents: Vec<Content>) -> Vec<Content> {
    let mut out: Vec<Content> = Vec::with_capacity(contents.len());
    for content in contents {
        if content.role != "user" {
            out.push(content);
            continue;
        }
        let first = out.len();
        for part in content.parts.unwrap_or_default() {
            let role = if is_tool_result(&part) { "model" } else { "user" };
            if out.len() == first || out.last().is_none_or(|c| c.role != role) {
                out.push(Content { role: role.into(), parts: Some(Vec::new()) });
            }
            out.last_mut().and_then(|c| c.parts.as_mut()).expect("a turn was added").push(part);
        }
    }
    out
}

/// The hash of a text as a version 4 UUID.
fn stable_uuid(seed: &str) -> String {
    uuid_of(sha256(seed.as_bytes())[..16].try_into().expect("16 bytes"))
}

/// Writes schema types in upper case, as the CLI does.
fn upper_schema_types(schema: &mut Value) {
    let Some(schema) = schema.as_object_mut() else { return };
    if let Some(Value::String(kind)) = schema.get_mut("type") {
        *kind = kind.to_uppercase();
    }
    for property in schema.get_mut("properties").and_then(Value::as_object_mut).into_iter().flat_map(Map::values_mut) {
        upper_schema_types(property);
    }
    if let Some(items) = schema.get_mut("items") {
        upper_schema_types(items);
    }
    for key in ["anyOf", "oneOf", "allOf"] {
        for one in schema.get_mut(key).and_then(Value::as_array_mut).into_iter().flatten() {
            upper_schema_types(one);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_results_get_a_turn_of_their_own() {
        let turns: Vec<Content> = gojson::parse_as(br#"[{"role":"user","parts":[{"text":"a"},{"functionResponse":{}},{"functionResponse":{"n":1}},{"text":"b"}]},{"role":"model","parts":[{"text":"c"}]},{"role":"user","parts":[{"functionResponse":{}}]}]"#).unwrap();
        assert_eq!(
            gojson::marshal_string(&split_function_responses(turns)),
            r#"[{"role":"user","parts":[{"text":"a"}]},{"role":"model","parts":[{"functionResponse":{}},{"functionResponse":{"n":1}}]},{"role":"user","parts":[{"text":"b"}]},{"role":"model","parts":[{"text":"c"}]},{"role":"model","parts":[{"functionResponse":{}}]}]"#
        );
    }

    #[test]
    fn schema_types_are_upper_case_at_every_depth() {
        let mut schema = json!({"type": "object", "properties": {"type": {"type": "array", "items": {"anyOf": [{"type": "string"}]}}}, "enum": ["object"]});
        upper_schema_types(&mut schema);
        assert_eq!(
            schema,
            json!({"type": "OBJECT", "properties": {"type": {"type": "ARRAY", "items": {"anyOf": [{"type": "STRING"}]}}}, "enum": ["object"]})
        );
    }
}
