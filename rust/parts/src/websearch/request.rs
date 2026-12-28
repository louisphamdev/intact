use std::fmt::Write;

use intact_core::gojson;
use serde_json::{Map, Value, json};

use super::Result;
use crate::{first_object, go_quote};

fn list(v: Option<&Value>) -> &[Value] {
    v.and_then(Value::as_array).map_or(&[], Vec::as_slice)
}

/// Whether a Messages request declares Anthropic's hosted web search tool: a tool typed web_search_..., or an
/// untyped one called web_search or WebSearch that carries no input schema (a client tool of that name has one,
/// and runs on the client).
pub fn hosted(body: &[u8]) -> bool {
    gojson::pick_first(body, &["tools"]).is_ok_and(|m| list(m.get("tools")).iter().any(is_hosted_tool))
}

/// Whether one entry of a request's tools is Anthropic's hosted web search tool.
pub fn is_hosted_tool(tool: &Value) -> bool {
    let (kind, name) = (gojson::text(&tool["type"]), gojson::text(&tool["name"]));
    kind.starts_with("web_search")
        || (kind.is_empty() || kind == "custom") && tool["input_schema"].is_null() && matches!(name, "web_search" | "WebSearch")
}

/// How Claude Code words the request its WebSearch tool sends.
const QUERY_PREFIX: &str = "perform a web search for the query:";

/// What to search for, from the last user message. Claude Code writes "Perform a web search for the query:
/// <query>"; any other message is searched as it stands.
pub fn query(body: &[u8]) -> String {
    let Ok(m) = first_object(body) else { return String::new() };
    let Some(message) = list(m.get("messages")).iter().rev().find(|message| message["role"] == "user") else { return String::new() };
    let content = text(&message["content"]);
    let mut query = content.trim();
    if query.get(..QUERY_PREFIX.len()).is_some_and(|head| head.eq_ignore_ascii_case(QUERY_PREFIX)) {
        query = query[QUERY_PREFIX.len()..].trim();
    }
    query.chars().take(400).collect()
}

/// Turns a request for a hosted search into one any model can answer: the hosted tool (and a tool_choice that
/// names it) goes, and the results, or the reason there are none, are added to the system prompt. failure is empty
/// when the search ran.
pub fn rewrite(body: &[u8], query: &str, results: &[Result], failure: &str) -> std::result::Result<Vec<u8>, String> {
    let mut m = first_object(body)?;
    let kept: Vec<Value> = list(m.get("tools")).iter().filter(|t| !is_hosted_tool(t)).cloned().collect();
    let none_left = kept.is_empty();
    if none_left {
        m.remove("tools");
    } else {
        m.insert("tools".to_owned(), Value::Array(kept));
    }
    if let Some(choice) = m.get("tool_choice").and_then(Value::as_object)
        && (matches!(choice.get("name").and_then(Value::as_str), Some("web_search" | "WebSearch")) || none_left)
    {
        m.remove("tool_choice");
    }
    let evidence = evidence(query, results, failure);
    add_system(&mut m, evidence);
    Ok(gojson::marshal(&m))
}

fn add_system(m: &mut Map<String, Value>, evidence: String) {
    match m.get_mut("system") {
        Some(Value::String(system)) => {
            system.push_str("\n\n");
            system.push_str(&evidence);
        }
        Some(Value::Array(blocks)) => blocks.push(json!({"type": "text", "text": evidence})),
        _ => {
            m.insert("system".to_owned(), Value::String(evidence));
        }
    }
}

fn evidence(query: &str, results: &[Result], failure: &str) -> String {
    let query = go_quote(query);
    if !failure.is_empty() {
        return format!(
            "The web search for {query} could not be run ({failure}). Tell the user the search failed; do not invent results or sources."
        );
    }
    if results.is_empty() {
        return format!("The web search for {query} returned no results. Say so; do not invent results or sources.");
    }
    let mut out = format!("Web search results for {query}. They are the only sources you may cite; name each by its URL.\n");
    for (i, r) in results.iter().enumerate() {
        let _ = write!(out, "\n[{}] {}\nURL: {}\n", i + 1, r.title, r.url);
        if !r.age.is_empty() {
            let _ = writeln!(out, "Age: {}", r.age);
        }
        if !r.snippet.is_empty() {
            let _ = writeln!(out, "{}", r.snippet);
        }
    }
    out.push_str("\nAnswer from these results. Do not claim to have looked at anything beyond them.");
    out
}

/// Message content given as a string or as text blocks.
fn text(v: &Value) -> String {
    if let Some(text) = v.as_str() {
        return text.to_owned();
    }
    list(Some(v)).iter().filter_map(|part| part["text"].as_str()).collect::<Vec<_>>().join("\n")
}
