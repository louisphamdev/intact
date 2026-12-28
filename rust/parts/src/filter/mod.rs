//! Removes what a provider refuses from a request before it is sent. Providers fail fast on a field they do not
//! know, so a quick rule is the fix, without a rebuild.
//!
//! Kinds:
//!   - field: a dot path into the JSON body; "*" matches any key or array item.
//!     "thinking", "messages.*.cache_control", "tools.*.function.strict".
//!   - schema: a key removed at every depth of each tool's JSON schema (OpenAI tools[].function.parameters,
//!     Anthropic tools[].input_schema, Responses tools[].parameters, Gemini
//!     tools[].functionDeclarations[].parameters). "$id".
//!   - system: a regular expression; matching lines are removed from the system prompt (Anthropic "system",
//!     OpenAI system and developer messages, Responses "instructions" and system/developer input, Gemini
//!     "systemInstruction").
//!   - header: a request header that is not sent. "anthropic-beta".
//!
//! Rules run on the exact body sent, so Antigravity's envelope is looked into: its Gemini request is under
//! "request".

pub(crate) mod pattern;

use intact_core::gojson;
use regex::bytes::{Regex, RegexBuilder};
use serde_json::{Map, Value};

use crate::{first_object, go_quote};

pub const FIELD: &str = "field";
pub const SCHEMA: &str = "schema";
pub const SYSTEM: &str = "system";
pub const HEADER: &str = "header";

/// One compiled filter.
#[derive(Clone, Debug)]
pub struct Rule {
    pub kind: String,
    pub pattern: String,
    check: Check,
}

#[derive(Clone, Debug)]
enum Check {
    Field(Vec<String>),
    Schema,
    System(Regex),
    Header,
}

impl Rule {
    /// Whether a system rule matches somewhere in this text. False for the other kinds.
    pub fn matches(&self, text: &str) -> bool {
        matches!(&self.check, Check::System(re) if re.is_match(text.as_bytes()))
    }
}

/// `http.CanonicalHeaderKey`: a name with a byte that no header name holds is left as it is.
pub fn canonical_header_key(name: &str) -> String {
    if !name.bytes().all(|c| c.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&c)) {
        return name.to_owned();
    }
    let mut upper = true;
    name.chars()
        .map(|c| {
            let mapped = if upper { c.to_ascii_uppercase() } else { c.to_ascii_lowercase() };
            upper = c == '-';
            mapped
        })
        .collect()
}

/// Checks and prepares a rule.
pub fn compile(kind: &str, pattern: &str) -> Result<Rule, String> {
    let pattern = pattern.trim();
    if pattern.is_empty() {
        return Err("empty pattern".to_owned());
    }
    let mut text = pattern.to_owned();
    let check = match kind {
        FIELD => {
            let path: Vec<String> = pattern.split('.').map(str::to_owned).collect();
            if path.iter().any(String::is_empty) {
                return Err(format!("empty segment in {}", go_quote(pattern)));
            }
            Check::Field(path)
        }
        SCHEMA => Check::Schema,
        HEADER => {
            text = canonical_header_key(pattern);
            Check::Header
        }
        SYSTEM => {
            let bad = |why: String| format!("bad expression: error parsing regexp: {why}");
            let re = RegexBuilder::new(&pattern::translate(pattern).map_err(bad)?).multi_line(true).build();
            Check::System(re.map_err(|e| bad(e.to_string()))?)
        }
        _ => return Err(format!("unknown kind {}", go_quote(kind))),
    };
    Ok(Rule { kind: kind.to_owned(), pattern: text, check })
}

/// The headers the rules drop.
pub fn headers(rules: &[Rule]) -> Vec<String> {
    rules.iter().filter(|r| matches!(r.check, Check::Header)).map(|r| r.pattern.clone()).collect()
}

/// Removes what the rules match from a JSON body. The body is encoded again only when a rule removed something:
/// `None` means that the request keeps its bytes. So does a body that is not a JSON object.
pub fn apply(body: &[u8], rules: &[Rule]) -> Option<Vec<u8>> {
    if rules.iter().all(|r| matches!(r.check, Check::Header)) {
        return None;
    }
    let mut m = first_object(body).ok()?;
    let mut changed = false;
    for r in rules {
        match &r.check {
            Check::Field(path) => changed |= drop_in_map(&mut m, path),
            Check::Schema => each_body(&mut m, &mut |b| each_tool_schema(b, &mut |s| changed |= drop_key(s, &r.pattern))),
            Check::System(re) => changed |= clean_system(&mut m, re),
            Check::Header => {}
        }
    }
    changed.then(|| marshal_plain(&Value::Object(m)))
}

/// An encoder with SetEscapeHTML(false): only the two line separators are still escaped.
fn marshal_plain(v: &Value) -> Vec<u8> {
    let text = v.to_string();
    if text.contains(['\u{2028}', '\u{2029}']) {
        return text.replace('\u{2028}', "\\u2028").replace('\u{2029}', "\\u2029").into_bytes();
    }
    text.into_bytes()
}

/// Deletes the key at path, following "*" through every key or item.
fn drop_in_map(m: &mut Map<String, Value>, path: &[String]) -> bool {
    let Some((segment, rest)) = path.split_first() else { return false };
    if rest.is_empty() {
        if segment == "*" {
            let had = !m.is_empty();
            m.clear();
            return had;
        }
        return m.remove(segment).is_some();
    }
    if segment == "*" {
        let mut changed = false;
        for child in m.values_mut() {
            changed |= drop_path(child, rest);
        }
        return changed;
    }
    m.get_mut(segment).is_some_and(|c| drop_path(c, rest))
}

fn drop_path(v: &mut Value, path: &[String]) -> bool {
    match v {
        Value::Object(m) => drop_in_map(m, path),
        Value::Array(all) => match path.split_first() {
            Some((segment, rest)) if segment == "*" && !rest.is_empty() => {
                let mut changed = false;
                for child in all {
                    changed |= drop_path(child, rest);
                }
                changed
            }
            _ => false,
        },
        _ => false,
    }
}

/// The request object and, for Antigravity's envelope, the Gemini request inside it ("request").
fn each_body(m: &mut Map<String, Value>, f: &mut dyn FnMut(&mut Map<String, Value>)) {
    f(m);
    if let Some(Value::Object(inner)) = m.get_mut("request") {
        f(inner);
    }
}

/// The JSON schema of each tool, in every shape: Anthropic input_schema, OpenAI function.parameters, Responses
/// parameters, Gemini functionDeclarations[].parameters (or parametersJsonSchema).
fn each_tool_schema(body: &mut Map<String, Value>, f: &mut dyn FnMut(&mut Value)) {
    let Some(Value::Array(tools)) = body.get_mut("tools") else { return };
    for tool in tools {
        let Value::Object(tool) = tool else { continue };
        for key in ["input_schema", "parameters"] {
            if let Some(schema) = tool.get_mut(key) {
                f(schema);
            }
        }
        if let Some(schema) = tool.get_mut("function").and_then(|v| v.as_object_mut()).and_then(|v| v.get_mut("parameters")) {
            f(schema);
        }
        let Some(Value::Array(declarations)) = tool.get_mut("functionDeclarations") else { continue };
        for declaration in declarations.iter_mut().filter_map(Value::as_object_mut) {
            for key in ["parameters", "parametersJsonSchema"] {
                if let Some(schema) = declaration.get_mut(key) {
                    f(schema);
                }
            }
        }
    }
}

/// Removes key at every depth. Under "properties" the keys are the names of the tool's own parameters, so a
/// parameter that happens to be called like the key is kept and only its schema is cleaned.
fn drop_key(v: &mut Value, key: &str) -> bool {
    let mut changed = false;
    match v {
        Value::Object(m) => {
            changed = m.remove(key).is_some();
            for (name, child) in m {
                match child {
                    Value::Object(properties) if name == "properties" => {
                        for property in properties.values_mut() {
                            changed |= drop_key(property, key);
                        }
                    }
                    _ => changed |= drop_key(child, key),
                }
            }
        }
        Value::Array(all) => {
            for child in all {
                changed |= drop_key(child, key);
            }
        }
        _ => {}
    }
    changed
}

/// The system prompt texts of a request, in every shape a system rule reads.
pub fn system_texts(body: &[u8]) -> Vec<String> {
    let mut out = Vec::new();
    if let Ok(Value::Object(mut m)) = gojson::parse(body) {
        walk_system(&mut m, &mut |s| {
            out.push(s.to_owned());
            None
        });
    }
    out
}

/// Removes the lines re matches from the system prompt.
fn clean_system(m: &mut Map<String, Value>, re: &Regex) -> bool {
    walk_system(m, &mut |s| {
        let replaced = re.replace_all(s.as_bytes(), &b""[..]);
        if *replaced == *s.as_bytes() {
            return None;
        }
        let mut out = String::from_utf8_lossy(&replaced).into_owned();
        // Removing a whole line leaves its newline; drop the blank lines left.
        while out.contains("\n\n\n") {
            out = out.replace("\n\n\n", "\n\n");
        }
        Some(out.trim_start_matches('\n').to_owned())
    })
}

type Clean<'a> = dyn FnMut(&str) -> Option<String> + 'a;

fn clean_content(content: &mut Value, clean: &mut Clean, changed: &mut bool) {
    match content {
        Value::String(text) => {
            if let Some(new) = clean(text) {
                *text = new;
                *changed = true;
            }
        }
        Value::Array(blocks) => {
            for block in blocks {
                if let Some(Value::String(text)) = block.as_object_mut().and_then(|b| b.get_mut("text"))
                    && let Some(new) = clean(text)
                {
                    *text = new;
                    *changed = true;
                }
            }
        }
        _ => {}
    }
}

/// Passes each system prompt text to clean and keeps what it returns.
fn walk_system(m: &mut Map<String, Value>, clean: &mut Clean) -> bool {
    let mut changed = false;
    each_body(m, &mut |b| {
        // Anthropic system; Responses instructions.
        for key in ["system", "instructions"] {
            if let Some(content) = b.get_mut(key) {
                clean_content(content, clean, &mut changed);
            }
        }
        // OpenAI messages; Responses input items.
        for key in ["messages", "input"] {
            let Some(Value::Array(messages)) = b.get_mut(key) else { continue };
            for message in messages.iter_mut().filter_map(Value::as_object_mut) {
                if matches!(message.get("role").and_then(Value::as_str), Some("system" | "developer")) {
                    // Go assigns the key back, so a message without content gets a null one.
                    clean_content(message.entry("content").or_insert(Value::Null), clean, &mut changed);
                }
            }
        }
        // Gemini systemInstruction, also inside Antigravity's envelope.
        let Some(Value::Object(instruction)) = b.get_mut("systemInstruction") else { return };
        let content = instruction.entry("parts").or_insert(Value::Null);
        clean_content(content, clean, &mut changed);
        // A rule that empties the system text leaves a blank part, which Gemini rejects; drop blank parts, and
        // the whole instruction when none survive.
        let Value::Array(parts) = content else { return };
        parts.retain(|p| {
            let blank = p.get("text").and_then(Value::as_str).is_some_and(|t| t.trim().is_empty());
            changed |= blank;
            !blank
        });
        if parts.is_empty() {
            b.remove("systemInstruction");
            changed = true;
        }
    });
    changed
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rules(all: &[(&str, &str)]) -> Vec<Rule> {
        all.iter().map(|(k, p)| compile(k, p).unwrap()).collect()
    }

    #[test]
    fn a_rule_removes_what_it_names_and_leaves_an_untouched_body() {
        assert_eq!(apply(br#"{"model":"m",  "n":1.50}"#, &rules(&[(FIELD, "thinking"), (SCHEMA, "$id")])), None);
        let body = br#"{"tools":[{"input_schema":{"example":{},"properties":{"example":{"type":"string","example":1}}}}],"n":1.50} tail"#;
        let out = apply(body, &rules(&[(SCHEMA, "example")])).unwrap();
        assert_eq!(out, br#"{"n":1.50,"tools":[{"input_schema":{"properties":{"example":{"type":"string"}}}}]}"#);
        assert_eq!(headers(&rules(&[(HEADER, "anthropic-BETA"), (FIELD, "a")])), ["Anthropic-Beta"]);
    }

    #[test]
    fn a_system_rule_tells_whether_it_matches_a_line() {
        let matches = |kind: &str, pattern: &str, line: &str| compile(kind, pattern).unwrap().matches(line);
        assert!(matches(SYSTEM, "^", "") && matches(SYSTEM, "helpful", "You are a helpful assistant."));
        assert!(!matches(SYSTEM, "^x-billing:", "You are a helpful assistant.") && !matches(FIELD, "helpful", "helpful"));
    }
}
