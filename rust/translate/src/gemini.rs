//! Google's generateContent shape, which Antigravity (Cloud Code Assist, v1internal) carries inside its own envelope.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

use intact_core::gojson::{self, text};
use intact_core::{log, util};
use serde_json::{Map, Value, json};

use crate::common::{Stream, decode, fields, list, new_id, now, num, object, take, take_list, take_text};
use crate::request::{append, args_text, image_address, parse_args};
use crate::responses::content_text;
use crate::responses_client::heal_tool_pairs;
use crate::stream::{Chunks, Converter, Handler, Pairs, write_data, write_error};
use crate::toolnames::ToolNames;

/// The value Google documents for a function call replayed without the signature the model gave it, for example in a
/// history written by another model. The model then skips the check of the signature.
pub const DUMMY_THOUGHT_SIGNATURE: &str = "skip_thought_signature_validator";

/// Antigravity's output cap. A larger value is refused.
pub const MAX_GEMINI_OUTPUT_TOKENS: i64 = 64000;

/// Keeps the thought signature of a function call by its id, so a later turn can return it with the call.
pub trait Signatures: Send + Sync {
    fn get(&self, call_id: &str) -> Option<String>;
    fn put(&self, call_id: &str, signature: &str);
}

/// Converts a Chat Completions request to the inner Gemini request (contents, systemInstruction, generationConfig,
/// tools). `names` translates the tool names to the ones Gemini is trained on.
pub fn openai_to_gemini(body: &[u8], signatures: &dyn Signatures, names: &ToolNames) -> Result<Vec<u8>, String> {
    let mut input = decode(body)?;
    let (system, contents) = contents(take_list(&mut input, "messages"), signatures);
    let mut out = object([("contents", contents.into())]);
    if !system.is_empty() {
        out["systemInstruction"] = json!({"role": "user", "parts": [{"text": system.join("\n\n")}]});
    }
    let config = generation_config(&mut input);
    if !config.is_empty() {
        out["generationConfig"] = config.into();
    }

    let tools = take_list(&mut input, "tools");
    let declared = declared_names(&tools, names);
    let mut seen = HashSet::new();
    let mut declarations = Vec::new();
    for mut tool in tools {
        let mut function = take(&mut tool, "function");
        // The declaration goes out under the name Gemini is trained on, so the model answers with a name intact can map
        // back. The caller's schema travels with it, so no argument key moves.
        let Some(name) = declared.get(text(&function["name"])).filter(|name| seen.insert(name.as_str())) else { continue };
        let schema = clean_gemini_schema(take(&mut function, "parameters"));
        let mut declaration = object([("name", name.as_str().into()), ("parameters", schema)]);
        if let Some(description) = take_text(&mut function, "description") {
            declaration["description"] = description.into();
        }
        declarations.push(declaration);
    }
    if !declarations.is_empty() {
        out["tools"] = vec![object([("functionDeclarations", declarations.into())])].into();
        // No toolConfig leaves Gemini on its default, as the Antigravity CLI does.
        if let Some(config) = calling_config(&input["tool_choice"], &declared) {
            out["toolConfig"] = json!({"functionCallingConfig": config});
        }
    }
    Ok(gojson::marshal(&out))
}

/// The system texts and the turns of a conversation.
fn contents(messages: Vec<Value>, signatures: &dyn Signatures) -> (Vec<String>, Vec<Value>) {
    let (mut system, mut contents) = (Vec::new(), Vec::new());
    let mut called = HashMap::new(); // the id of a tool call to the name of its function
    // Gemini refuses a call with no response after it, and a response that names no call.
    for mut message in heal_tool_pairs(messages.into_iter().filter(Value::is_object).collect()) {
        match text(&message["role"]) {
            "system" | "developer" => system.extend(Some(content_text(&message["content"])).filter(|t| !t.is_empty())),
            "user" => append(&mut contents, "user", "parts", user_parts(take(&mut message, "content"))),
            "assistant" => {
                let said = content_text(&message["content"]);
                let mut parts = if said.is_empty() { Vec::new() } else { vec![text_part(said)] };
                for (i, call) in list(&message["tool_calls"]).iter().enumerate() {
                    let (id, function) = (text(&call["id"]), &call["function"]);
                    // The name must match the declared one, or Gemini rejects the call: a function named "get weather"
                    // is declared as "get_weather", so the call and its response use that form too.
                    let name = gemini_name(text(&function["name"]));
                    let args = parse_args(text(&function["arguments"]));
                    let mut part = object([("functionCall", object([("args", args), ("id", id.into()), ("name", name.as_str().into())]))]);
                    // The first call of a turn carries the signature of the turn.
                    let signature = signatures.get(id).filter(|s| !s.is_empty());
                    if let Some(signature) = signature.or_else(|| (i == 0).then(|| DUMMY_THOUGHT_SIGNATURE.into())) {
                        part["thoughtSignature"] = signature.into();
                    }
                    parts.push(part);
                    called.insert(id.to_owned(), name);
                }
                append(&mut contents, "model", "parts", parts);
            }
            "tool" => {
                let id = text(&message["tool_call_id"]);
                let name = called.get(id).map_or("", String::as_str);
                // The Antigravity CLI hands a tool result back as its text under "output".
                let output = content_text(&message["content"]);
                let part = json!({"functionResponse": {"id": id, "name": name, "response": {"output": output}}});
                append(&mut contents, "user", "parts", vec![part]);
            }
            _ => {}
        }
    }
    if contents.first().is_none_or(|first| first["role"] != "user") {
        contents.insert(0, json!({"role": "user", "parts": [{"text": "..."}]}));
    }
    (system, contents)
}

fn generation_config(input: &mut Value) -> Map<String, Value> {
    let mut config = Map::new();
    for (key, name) in [("temperature", "temperature"), ("top_p", "topP")] {
        config.extend(input.get_mut(key).map(|v| (name.to_owned(), v.take())));
    }
    let mut max_output = num(&input["max_tokens"]);
    if max_output == 0 {
        max_output = num(&input["max_completion_tokens"]);
    }
    max_output = max_output.min(MAX_GEMINI_OUTPUT_TOKENS);
    match take(input, "stop") {
        Value::String(stop) => _ = config.insert("stopSequences".into(), vec![Value::String(stop)].into()),
        Value::Array(all) => _ = config.insert("stopSequences".into(), all.into()),
        _ => {}
    }
    let effort = text(&input["reasoning_effort"]);
    if !effort.is_empty() && !text(&input["model"]).to_lowercase().contains("claude") {
        // Thinking spends output tokens, so the least limit leaves room for the answer.
        let (level, least) = match effort {
            "none" | "minimal" => ("minimal", 4096),
            "low" => ("low", 8192),
            "high" | "xhigh" | "max" => ("high", MAX_GEMINI_OUTPUT_TOKENS),
            _ => ("medium", 16384),
        };
        config.insert("thinkingConfig".into(), json!({"thinkingLevel": level, "includeThoughts": level != "minimal"}));
        max_output = max_output.max(least);
    }
    if max_output > 0 {
        config.insert("maxOutputTokens".into(), max_output.into());
    }
    if matches!(text(&input["response_format"]["type"]), "json_schema" | "json_object") {
        config.insert("responseMimeType".into(), "application/json".into());
        if let Some(schema) = input.pointer_mut("/response_format/json_schema/schema").filter(|s| s.is_object()) {
            config.insert("responseSchema".into(), clean_gemini_schema(schema.take()));
        }
    }
    config
}

fn calling_config(choice: &Value, declared: &HashMap<String, String>) -> Option<Value> {
    match choice {
        Value::String(choice) if choice == "required" => Some(json!({"mode": "ANY"})),
        Value::String(choice) if choice == "none" => Some(json!({"mode": "NONE"})),
        _ => {
            // The object form names one tool. Without allowedFunctionNames the model stays free to answer in text.
            let wanted = text(&choice["function"]["name"]);
            let name = declared.get(wanted);
            if name.is_none() && !wanted.is_empty() {
                static LAST: AtomicI64 = AtomicI64::new(0);
                forced_miss(wanted, &LAST, now()).into_iter().for_each(|line| log!("{line}"));
            }
            name.map(|name| json!({"mode": "ANY", "allowedFunctionNames": [name]}))
        }
    }
}

/// The log line for a forced tool without a declaration, at most one in a minute. `last` is the time of the one before.
/// Nothing is kept per name, so the names of a caller cost no memory.
fn forced_miss(wanted: &str, last: &AtomicI64, now: i64) -> Option<String> {
    let before = last.load(Ordering::Relaxed);
    // A clock that went backwards logs too, rather than to silence the log until it catches up.
    if (0..60).contains(&(now - before)) || last.compare_exchange(before, now, Ordering::Relaxed, Ordering::Relaxed).is_err() {
        return None;
    }
    let shown = match util::head(wanted, 64) {
        head if head.len() < wanted.len() => format!("{} ({} bytes)", util::quote(&format!("{head}…")), wanted.len()),
        whole => util::quote(whole),
    };
    Some(format!("gemini: forced tool {shown} has no declaration, so the request goes out unforced"))
}

/// A function name that Gemini accepts: [a-zA-Z_][a-zA-Z0-9_.:-]{0,63}.
fn gemini_name(name: &str) -> String {
    let allowed = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | ':' | '-');
    let mut name: String = name.chars().map(|c| if allowed(c) { c } else { '_' }).collect();
    if name.starts_with(|c: char| c != '_' && !c.is_ascii_alphabetic()) {
        name.insert(0, '_');
    }
    name.truncate(64);
    name
}

/// Maps back, for a Chat Completions caller, each declared tool name that had to change for Gemini.
pub fn gemini_cut_names(body: &[u8]) -> ToolNames {
    let input = fields(body, &["tools"]);
    let declared = declared_names(list(&input["tools"]), &ToolNames::default());
    ToolNames::back(declared.into_iter().filter(|(own, sent)| own != sent).map(|(own, sent)| (sent, own)).collect())
}

/// Maps each tool name of the caller to the name of its Gemini declaration. A Gemini name belongs to the first tool that
/// produces it, even when that tool's name is unchanged: a later tool whose name cuts to it gets no entry, so it is
/// neither declared, forced nor mapped back.
fn declared_names(tools: &[Value], names: &ToolNames) -> HashMap<String, String> {
    let mut declared = HashMap::new();
    let mut claimed = HashSet::new();
    for tool in tools {
        let own = text(&tool["function"]["name"]);
        let sent = gemini_name(&names.to_provider(own));
        if !sent.is_empty() && claimed.insert(sent.clone()) {
            declared.insert(own.to_owned(), sent);
        }
    }
    declared
}

fn text_part(text: String) -> Value {
    object([("text", text.into())])
}

/// Converts OpenAI user content to Gemini parts.
fn user_parts(content: Value) -> Vec<Value> {
    match content {
        Value::String(text) if !text.is_empty() => vec![text_part(text)],
        Value::Array(parts) => (parts.into_iter())
            .filter_map(|mut part| match text(&part["type"]) {
                "text" | "input_text" => take_text(&mut part, "text").map(text_part),
                "image_url" => {
                    let url = image_address(&part);
                    if let Some(rest) = url.strip_prefix("data:") {
                        let (meta, data) = rest.split_once(',')?;
                        let mime = meta.strip_suffix(";base64").unwrap_or(meta);
                        return Some(json!({"inlineData": {"mimeType": mime, "data": data}}));
                    }
                    (!url.is_empty()).then(|| json!({"fileData": {"fileUri": url, "mimeType": "image/*"}}))
                }
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    }
}

// ---------- schemas ----------

/// The JSON Schema keywords that the Gemini schema has no field for. One of them anywhere rejects the whole request.
#[rustfmt::skip]
fn has_no_field(key: &str) -> bool {
    key.starts_with("x-") || matches!(key,
        "anyOf" | "oneOf" | "allOf"
        | "minLength" | "maxLength" | "exclusiveMinimum" | "exclusiveMaximum" | "minItems" | "maxItems"
        | "format" | "multipleOf" | "uniqueItems" | "contains" | "unevaluatedProperties" | "unevaluatedItems" | "contentSchema"
        | "prefixItems" | "additionalItems" | "default" | "examples" | "$schema" | "$defs" | "definitions" | "$ref" | "$comment" | "$id"
        | "deprecated" | "readOnly" | "writeOnly" | "additionalProperties" | "propertyNames" | "patternProperties" | "enumDescriptions"
        | "not" | "dependencies" | "dependentSchemas" | "dependentRequired" | "title" | "optional" | "if" | "then" | "else"
        | "contentMediaType" | "contentEncoding" | "strict" | "encrypted" | "cache_control" | "example" | "discriminator")
}

/// Rewrites a JSON Schema into the subset Gemini accepts: const becomes enum, anyOf and oneOf keep their best branch,
/// allOf is merged, a type list keeps its first non-null type, and unsupported keywords go.
pub fn clean_gemini_schema(schema: Value) -> Value {
    match schema {
        Value::Object(schema) => clean(schema).into(),
        _ => json!({"type": "object", "properties": {"reason": {"type": "string"}}, "required": ["reason"]}),
    }
}

fn clean(mut schema: Map<String, Value>) -> Map<String, Value> {
    // The combinators are folded into the schema itself first.
    for key in ["anyOf", "oneOf"] {
        for (key, value) in schema.get_mut(key).and_then(best_branch).unwrap_or_default() {
            schema.entry(key).or_insert(value);
        }
    }
    let branches = schema.get_mut("allOf").and_then(Value::as_array_mut).map(std::mem::take).unwrap_or_default();
    for (key, value) in branches.into_iter().filter_map(into_object).flatten() {
        if key != "properties" {
            schema.entry(key).or_insert(value);
            continue;
        }
        let mut all = schema.remove("properties").and_then(into_object).unwrap_or_default();
        all.extend(into_object(value).unwrap_or_default());
        schema.insert(key, all.into());
    }

    let mut out = Map::new();
    for (key, value) in schema {
        let value = match (key.as_str(), value) {
            (key, _) if has_no_field(key) => continue,
            ("const", value) => {
                out.insert("enum".into(), vec![stringify(value)].into());
                continue;
            }
            // An empty enum must not become "enum": null, which Gemini rejects.
            ("enum", Value::Array(all)) => match all.into_iter().filter(|v| !v.is_null()).map(stringify).collect::<Vec<_>>() {
                all if all.is_empty() => continue,
                all => all.into(),
            },
            ("enum", _) => continue,
            ("type", Value::Array(all)) => match all.into_iter().find(|t| t != "null") {
                Some(kind) => kind,
                None => continue,
            },
            ("properties", Value::Object(all)) => {
                let schemas = all.into_iter().filter_map(|(name, schema)| Some((name, clean(into_object(schema)?).into())));
                schemas.collect::<Map<_, _>>().into()
            }
            ("properties", _) => json!({}),
            ("items", Value::Object(schema)) => clean(schema).into(),
            ("items", Value::Array(all)) => match all.into_iter().next() {
                Some(first) => clean(into_object(first).unwrap_or_default()).into(),
                None => continue,
            },
            ("items", _) => continue,
            (_, value) => value,
        };
        out.insert(key, value);
    }
    complete(&mut out);
    out
}

/// Adds what Gemini asks for: a type, the items of an array and at least one property of an object.
fn complete(schema: &mut Map<String, Value>) {
    let has = |schema: &Map<String, Value>, key: &str| schema.get(key).is_some_and(|v| !v.is_null());
    if !has(schema, "type") && has(schema, "properties") {
        schema.insert("type".into(), "object".into());
    }
    if has(schema, "enum") {
        schema.insert("type".into(), "string".into());
    }
    match schema.get("type").map_or("", text) {
        "array" if !has(schema, "items") => _ = schema.insert("items".into(), json!({"type": "string"})),
        "object" => {
            let mut required = schema.remove("required");
            match schema.get("properties").and_then(Value::as_object).filter(|all| !all.is_empty()) {
                None => {
                    schema.insert("properties".into(), json!({"reason": {"type": "string"}}));
                    required = Some(json!(["reason"]));
                }
                Some(properties) => {
                    if let Some(Value::Array(all)) = &mut required {
                        all.retain(|name| properties.contains_key(text(name)));
                        required = required.filter(|all| !list(all).is_empty());
                    }
                }
            }
            schema.extend(required.map(|all| ("required".to_owned(), all)));
        }
        _ => {}
    }
}

fn into_object(value: Value) -> Option<Map<String, Value>> {
    match value {
        Value::Object(fields) => Some(fields),
        _ => None,
    }
}

/// Prefers an object branch, then an array, then any non-null one. The first of equals wins.
fn best_branch(branches: &mut Value) -> Option<Map<String, Value>> {
    let rank = |branch: &Value| match text(&branch["type"]) {
        "object" => 3,
        "array" => 2,
        "null" => 0,
        _ => 1,
    };
    let branches = branches.as_array_mut()?.iter_mut().rev().filter(|b| b.is_object());
    branches.max_by_key(|b| rank(b))?.as_object_mut().map(std::mem::take)
}

fn stringify(value: Value) -> Value {
    if value.is_string() { value } else { gojson::marshal_string(&value).into() }
}

// ---------- the answer ----------

/// Reads a Gemini (or Antigravity-wrapped) event stream and writes Chat Completions chunks. The thought signatures of
/// function calls are recorded, so the next turn can send them back. `names` maps the names Gemini answers with back to
/// the ones the caller declared.
pub fn gemini_stream_to_openai(signatures: Arc<dyn Signatures>, names: Arc<ToolNames>) -> impl Stream + Send {
    Converter::new(GeminiStream {
        signatures,
        names,
        chunks: Chunks::new(),
        started: false,
        failed: false,
        calls: 0,
        finish: "",
        pending_signature: String::new(),
        usage: Value::Null,
    })
}

struct GeminiStream {
    signatures: Arc<dyn Signatures>,
    names: Arc<ToolNames>,
    chunks: Chunks,
    started: bool,
    /// An error chunk is the last one: no finish reason or `[DONE]` may follow it.
    failed: bool,
    calls: usize,
    finish: &'static str,
    pending_signature: String,
    usage: Value,
}

impl GeminiStream {
    fn fail(&mut self, out: &mut Vec<u8>, message: &str, kind: &str) -> bool {
        self.failed = true;
        write_data(out, &Pairs([("error", Pairs([("message", message), ("type", kind)]))]));
        false
    }

    fn part(&mut self, mut part: Value, out: &mut Vec<u8>) {
        let mut signature = take_text(&mut part, "thoughtSignature").unwrap_or_default();
        if !part["functionCall"].is_null() {
            let call = &mut part["functionCall"];
            let id = take_text(call, "id").unwrap_or_else(|| new_id("call_"));
            let pending = std::mem::take(&mut self.pending_signature);
            if signature.is_empty() {
                signature = pending;
            }
            if !signature.is_empty() {
                self.signatures.put(&id, &signature);
            }
            let function = json!({"name": self.names.to_client(text(&call["name"])), "arguments": args_text(take(call, "args"))});
            let call = json!({"index": self.calls, "id": id, "type": "function", "function": function});
            self.chunks.delta(out, "tool_calls", &[call]);
            self.calls += 1;
            return;
        }
        let key = if part["thought"] == true { "reasoning_content" } else { "content" };
        if let Some(said) = take_text(&mut part, "text") {
            self.chunks.delta(out, key, &said);
        }
        if !signature.is_empty() {
            self.pending_signature = signature;
        }
    }
}

impl Handler for GeminiStream {
    fn event(&mut self, _: &str, data: &[u8], out: &mut Vec<u8>) -> bool {
        let Ok(mut event) = decode(data) else { return true };
        let error = &event["error"];
        if error.is_object() {
            return self.fail(out, text(&error["message"]), text(&error["status"]));
        }
        let mut answer = if event["response"].is_object() { event["response"].take() } else { event };
        if !self.started {
            self.started = true;
            if let Some(id) = take_text(&mut answer, "responseId") {
                self.chunks.id = format!("chatcmpl-{id}");
            }
            self.chunks.model = text(&answer["modelVersion"]).into();
            self.chunks.start(out);
        }
        if answer["usageMetadata"].is_object() {
            self.usage = answer["usageMetadata"].take();
        }
        let mut candidate = take_list(&mut answer, "candidates").into_iter().next().unwrap_or_default();
        let mut content = take(&mut candidate, "content");
        for part in take_list(&mut content, "parts") {
            self.part(part, out);
        }
        if !text(&answer["promptFeedback"]["blockReason"]).is_empty() {
            self.finish = "content_filter";
        }
        match text(&candidate["finishReason"]) {
            "" => {}
            "MALFORMED_FUNCTION_CALL" => {
                let why = text(&candidate["finishMessage"]);
                let message = format!("the model made a function call Gemini could not parse (MALFORMED_FUNCTION_CALL): {why}");
                return self.fail(out, &message, "api_error");
            }
            "MAX_TOKENS" => self.finish = "length",
            "SAFETY" | "RECITATION" | "BLOCKLIST" | "PROHIBITED_CONTENT" | "SPII" => self.finish = "content_filter",
            _ => self.finish = "stop",
        }
        true
    }

    fn end(&mut self, error: Option<&str>, out: &mut Vec<u8>) {
        if let Some(error) = error {
            // A truncated stream must not close as a clean answer.
            return write_error(out, &format!("upstream stream ended early: {error}"));
        }
        if self.failed {
            return;
        }
        if self.finish.is_empty() {
            // Gemini closes every answer with a finishReason. Without one the stream was cut.
            return write_error(out, "upstream stream ended without a finish reason");
        }
        let reason = if self.finish == "stop" && self.calls > 0 { "tool_calls" } else { self.finish };
        let usage = self.usage.is_object().then(|| chat_usage(&self.usage));
        self.chunks.finish(out, reason, usage.as_ref());
    }
}

fn chat_usage(usage: &Value) -> Value {
    let prompt = num(&usage["promptTokenCount"]);
    let thoughts = num(&usage["thoughtsTokenCount"]);
    let completion = num(&usage["candidatesTokenCount"]).wrapping_add(thoughts);
    let mut out = json!({"prompt_tokens": prompt, "completion_tokens": completion, "total_tokens": prompt.wrapping_add(completion)});
    let cached = num(&usage["cachedContentTokenCount"]);
    if cached > 0 {
        out["prompt_tokens_details"] = json!({"cached_tokens": cached});
    }
    if thoughts > 0 {
        out["completion_tokens_details"] = json!({"reasoning_tokens": thoughts});
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_forced_tool_without_a_declaration_is_logged_once_in_a_minute() {
        let last = AtomicI64::new(0);
        for (wanted, now, want) in [
            ("x\ny".to_owned(), 1000, Some(r#""x\ny""#.to_owned())),
            ("x".to_owned(), 1059, None),
            ("b".repeat(64), 1060, Some(format!("\"{}\"", "b".repeat(64)))),
            // A clock that went back, and a name that is cut.
            ("b".repeat(1 << 20), 1000, Some(format!("\"{}…\" (1048576 bytes)", "b".repeat(64)))),
        ] {
            let want = want.map(|name| format!("gemini: forced tool {name} has no declaration, so the request goes out unforced"));
            assert_eq!(forced_miss(&wanted, &last, now), want);
        }
    }
}
