//! What the model list of a provider says of each model: its thinking and its limits.

use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;
use serde_json::{Map, Value};

use super::variants::Groups;
use intact_core::gojson::{self, num, text};
use intact_core::util::first_non_empty;

#[derive(Clone, Default, Debug, PartialEq, Serialize)]
pub struct ModelInfo {
    /// `None` when the provider says nothing about it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking: Option<bool>,
    /// The model cannot answer without thinking.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub always: bool,
    /// Anthropic takes the thinking of this model only as {type: adaptive}.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub adaptive: bool,
    /// The levels that a request may ask for, as the provider names them.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub efforts: Vec<String>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub default: String,
    /// The provider serves it only on a paid plan.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub paid: bool,
    /// Token limits: the whole window, the prompt, the answer. 0 is unknown.
    #[serde(skip_serializing_if = "is_zero")]
    pub context: i64,
    #[serde(skip_serializing_if = "is_zero")]
    pub input: i64,
    #[serde(skip_serializing_if = "is_zero")]
    pub output: i64,
    /// The window that the client is advised to compress at, below `context` for a model that publishes both.
    #[serde(skip_serializing_if = "is_zero")]
    pub compact: i64,
}

fn is_zero(n: &i64) -> bool {
    *n == 0
}

pub type Infos = BTreeMap<String, ModelInfo>;

type Item = Map<String, Value>;

/// The objects of an array or null. `None` where Go cannot read it into a `[]map[string]any`.
fn objects(value: &Value) -> Option<Vec<Item>> {
    match value {
        Value::Null => Some(Vec::new()),
        Value::Array(all) => all.iter().map(object).collect(),
        _ => None,
    }
}

fn object(value: &Value) -> Option<Item> {
    match value {
        Value::Null => Some(Item::new()),
        Value::Object(o) => Some(o.clone()),
        _ => None,
    }
}

/// The entries of a list answer by their model id. `None` when the answer is no object of a known shape.
fn listed(raw: &[u8]) -> Option<BTreeMap<String, Item>> {
    let top = object(&gojson::parse(raw).ok()?)?;
    let field = |name: &str| top.get(name).unwrap_or(&Value::Null);
    let (data, result) = (objects(field("data"))?, objects(field("result"))?);
    let mut items = BTreeMap::new();
    let mut add = |names: &[&str], item: &Item| {
        let id = first_non_empty(&names.iter().map(|n| text(item.get(*n).unwrap_or(&Value::Null))).collect::<Vec<_>>()).to_owned();
        if !id.is_empty() {
            items.insert(id, item.clone());
        }
    };
    data.iter().for_each(|m| add(&["id", "slug", "name"], m));
    // Cloudflare: id is a UUID, the model is its name.
    result.iter().for_each(|m| add(&["name"], m));
    if let Some(models) = top.get("models") {
        if let Some(list) = objects(models) {
            list.iter().for_each(|m| add(&["slug", "id", "name"], m));
        } else if let Value::Object(by_id) = models
            && let Some(all) = by_id.iter().map(|(id, m)| Some((id.clone(), object(m)?))).collect::<Option<Vec<_>>>()
        {
            items.extend(all);
        }
    }
    Some(items)
}

/// What a model list answer says of the thinking and the limits of each model. Each provider says it its own way:
///
/// - Anthropic: capabilities.thinking.supported, capabilities.effort.<level>.supported
/// - Codex: supported_reasoning_levels[].effort, default_reasoning_level
/// - Copilot: capabilities.supports.reasoning_effort, adaptive_thinking, max_thinking_budget
/// - OpenRouter: supported_parameters has "reasoning" / "reasoning_effort", reasoning.mandatory
/// - Groq: supported_features has "reasoning"
/// - Antigravity: models.<id>.supportsThinking
/// - Cloudflare: properties reasoning, reasoning_effort{supported_efforts, default_effort, mandatory}
///
/// When a provider says it of any model, a model that it says nothing of is marked as not thinking. A provider that
/// never says leaves every model unknown.
pub fn model_infos(raw: &[u8]) -> Infos {
    let items = listed(raw).unwrap_or_default();
    let (mut out, mut said) = (Infos::new(), BTreeSet::new());
    for (id, m) in &items {
        let (mut info, speaks) = read_info(m);
        [info.context, info.input, info.output, info.compact] = read_limits(m);
        if speaks {
            said.insert(id);
        }
        if speaks || [info.context, info.input, info.output, info.compact].iter().any(|n| *n > 0) {
            out.insert(id.clone(), info);
        }
    }
    // Limits alone say nothing of thinking, so thinking stays unknown.
    if !said.is_empty() {
        for id in items.keys().filter(|id| !said.contains(id)) {
            out.entry(id.clone()).or_default().thinking = Some(false);
        }
    }
    out
}

/// A count given as a number or as a numeric string.
fn token_count(v: &Value) -> i64 {
    match v {
        // Go on amd64 turns a number out of range into the smallest one.
        Value::Number(_) => Some(num(v)).filter(|n| n.abs() < 9.2e18).map_or(0, |n| n as i64),
        Value::String(s) => s.parse().unwrap_or_else(|e: std::num::ParseIntError| match e.kind() {
            std::num::IntErrorKind::PosOverflow => i64::MAX,
            _ => 0,
        }),
        _ => 0,
    }
}

/// The objects of a list whose "type" is "text" (schema_version 2.4, InternLM / tokenplan).
fn text_modes<'a>(m: &'a Item, key: &str) -> impl Iterator<Item = &'a Value> {
    m.get(key).and_then(Value::as_array).into_iter().flatten().filter(|mode| mode["type"] == "text")
}

/// The token limits under the field names of each provider: context, input, output and the threshold to compact
/// at. The first field found wins.
///
/// Codex publishes two windows: the whole one (max_context_window) and the smaller one that its client compresses
/// at (context_window). The whole one is the context length, the smaller one the recommended threshold.
fn read_limits(m: &Item) -> [i64; 4] {
    fn pick(dst: &mut i64, v: &Value) {
        let n = token_count(v);
        if n > 0 && *dst == 0 {
            *dst = n;
        }
    }
    let field = |name: &str| m.get(name).unwrap_or(&Value::Null);
    let (mut context, mut input, mut output, mut compact) = (0, 0, 0, 0);
    let limits = &field("capabilities")["limits"];
    pick(&mut context, &limits["max_context_window_tokens"]);
    pick(&mut input, &limits["max_prompt_tokens"]);
    pick(&mut output, &limits["max_output_tokens"]);
    let limit = field("limit");
    pick(&mut context, &limit["context"]);
    pick(&mut input, &limit["input"]);
    pick(&mut output, &limit["output"]);
    let top = field("top_provider");
    pick(&mut context, &top["context_length"]);
    pick(&mut output, &top["max_completion_tokens"]);
    for k in ["max_context_window", "context_length", "context_window", "maxTokens"] {
        pick(&mut context, field(k));
    }
    let window = token_count(field("context_window"));
    if window > 0 && context > window {
        compact = window;
    }
    for k in ["max_input_tokens", "inputTokenLimit"] {
        pick(&mut input, field(k));
    }
    for k in ["max_tokens", "max_completion_tokens", "maxOutputTokens", "outputTokenLimit"] {
        pick(&mut output, field(k));
    }
    for p in field("properties").as_array().into_iter().flatten() {
        if p["property_id"] == "context_window" {
            pick(&mut context, &p["value"]);
        }
    }
    for mode in text_modes(m, "input_modalities") {
        pick(&mut context, &mode["supported_inputs"]["max_context_length"]["value"]);
    }
    for mode in text_modes(m, "output_modalities") {
        pick(&mut output, &mode["max_length"]["value"]);
        pick(&mut output, &mode["supported_parameters"]["max_tokens"]["max"]);
    }
    [context, input, output, compact]
}

const EFFORT_ORDER: [&str; 8] = ["none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra"];

/// The strings of a list, in lower case, the known levels first and in their order.
fn strings(v: &Value) -> Vec<String> {
    let mut out: Vec<String> = v.as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_lowercase).collect();
    out.sort_by_key(|e| EFFORT_ORDER.iter().position(|level| level == e).unwrap_or(EFFORT_ORDER.len()));
    out
}

fn thinks(info: &mut ModelInfo, said: &mut bool, value: bool) {
    *said = true;
    if info.thinking.is_none() || value {
        info.thinking = Some(value);
    }
}

fn add_effort(info: &mut ModelInfo, effort: &str) {
    if !effort.is_empty() && !info.efforts.iter().any(|e| e == effort) {
        info.efforts.push(effort.to_owned());
    }
}

/// What an entry says of thinking, and whether it says anything.
fn read_info(m: &Item) -> (ModelInfo, bool) {
    let (mut info, mut said) = (ModelInfo::default(), false);
    let field = |name: &str| m.get(name).unwrap_or(&Value::Null);
    let caps = field("capabilities");
    // Anthropic.
    if let Some(t) = caps["thinking"].as_object() {
        thinks(&mut info, &mut said, t.get("supported") == Some(&Value::Bool(true)));
        if let Some(types) = t.get("types").filter(|v| v.is_object()) {
            info.adaptive = types["adaptive"]["supported"] == true && types["enabled"]["supported"] != true;
        }
    }
    let effort = &caps["effort"];
    if effort["supported"] == true {
        for level in EFFORT_ORDER {
            if effort[level]["supported"] == true {
                add_effort(&mut info, level);
            }
        }
    }
    // OpenCode (capabilities.reasoning).
    let reasoning = &caps["reasoning"];
    if reasoning.is_object() {
        if let Some(supported) = reasoning["supported"].as_bool() {
            thinks(&mut info, &mut said, supported);
        }
        for e in strings(&reasoning["effort"]) {
            add_effort(&mut info, &e);
        }
        let default = &reasoning["default"];
        if default["type"] == "effort" && info.default.is_empty() {
            info.default = text(&default["value"]).to_owned();
        }
    }
    // Copilot.
    let supports = &caps["supports"];
    if supports.is_object() {
        for e in strings(&supports["reasoning_effort"]) {
            add_effort(&mut info, &e);
        }
        let value = !info.efforts.is_empty() || supports["adaptive_thinking"] == true || num(&supports["max_thinking_budget"]) > 0.0;
        thinks(&mut info, &mut said, value);
    }
    // Codex.
    if let Some(levels) = field("supported_reasoning_levels").as_array() {
        for level in levels.iter().filter(|l| l.is_object()) {
            add_effort(&mut info, text(&level["effort"]));
        }
        thinks(&mut info, &mut said, !levels.is_empty());
        info.default = text(field("default_reasoning_level")).to_owned();
    }
    // OpenRouter.
    if field("supported_parameters").is_array() {
        let params = strings(field("supported_parameters"));
        let has = |name: &str| params.iter().any(|p| p == name);
        thinks(&mut info, &mut said, has("reasoning") || has("include_reasoning"));
        if has("reasoning_effort") && info.efforts.is_empty() {
            info.efforts = ["low", "medium", "high"].map(String::from).to_vec();
        }
        if field("reasoning")["mandatory"] == true {
            info.always = true;
        }
    }
    // schema_version 2.4 (InternLM / tokenplan).
    for mode in text_modes(m, "output_modalities") {
        if mode["supported_parameters"].as_object().is_some_and(|p| p.contains_key("reasoning")) {
            thinks(&mut info, &mut said, true);
        }
    }
    // Groq.
    if field("supported_features").is_array() {
        let value = strings(field("supported_features")).iter().any(|f| f == "reasoning");
        thinks(&mut info, &mut said, value);
    }
    // Antigravity.
    if let Some(value) = field("supportsThinking").as_bool() {
        thinks(&mut info, &mut said, value);
    }
    // Cloudflare: properties [{property_id, value}].
    if let Some(properties) = field("properties").as_array() {
        let mut reasons = false;
        for p in properties {
            let value = &p["value"];
            match text(&p["property_id"]) {
                "reasoning" => reasons |= text(value) == "true",
                "reasoning_effort" => {
                    reasons = true;
                    if value.is_object() {
                        for e in strings(&value["supported_efforts"]) {
                            add_effort(&mut info, &e);
                        }
                        info.default = text(&value["default_effort"]).to_owned();
                        info.always = value["mandatory"] == true;
                    }
                }
                "require_workers_paid" => info.paid = text(value) == "true",
                _ => {}
            }
        }
        thinks(&mut info, &mut said, reasons);
    }
    (info, said)
}

/// Merges what a list says of the variants of a model into the model. An empty result stays empty.
pub fn fold_infos(mut infos: Infos, groups: &Groups) -> Infos {
    if infos.is_empty() {
        return infos;
    }
    for (base, group) in groups {
        let mut merged = ModelInfo::default();
        let levels = group.levels();
        for level in &levels {
            let id = group.ids.get(level).map_or("", String::as_str);
            let Some(i) = infos.remove(id) else { continue };
            if let Some(thinking) = i.thinking
                && (merged.thinking.is_none() || thinking)
            {
                merged.thinking = i.thinking;
            }
            merged.context = merged.context.max(i.context);
            merged.input = merged.input.max(i.input);
            merged.output = merged.output.max(i.output);
            // The smallest threshold wins: compressing later than a variant allows would overrun its window.
            if i.compact > 0 && (merged.compact == 0 || i.compact < merged.compact) {
                merged.compact = i.compact;
            }
        }
        (merged.efforts, merged.default) = (levels, group.default.clone());
        infos.insert(base.clone(), merged);
    }
    infos
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::httpapi::variants::group_variants;

    #[test]
    fn each_provider_says_it_its_own_way() {
        let cases = [
            (
                "anthropic",
                r#"{"data":[{"id":"c","capabilities":{"thinking":{"supported":true},"effort":{"supported":true,"low":{"supported":true},"max":{"supported":true},"xhigh":{"supported":false}}}}]}"#,
                r#"{"c":{"thinking":true,"efforts":["low","max"]}}"#,
            ),
            (
                "adaptive",
                r#"{"data":[{"id":"o","capabilities":{"thinking":{"supported":true,"types":{"enabled":{"supported":false},"adaptive":{"supported":true}}}}},{"id":"s","capabilities":{"thinking":{"supported":true,"types":{"enabled":{"supported":true},"adaptive":{"supported":true}}}}}]}"#,
                r#"{"o":{"thinking":true,"adaptive":true},"s":{"thinking":true}}"#,
            ),
            (
                "codex",
                r#"{"models":[{"slug":"g","supported_reasoning_levels":[{"effort":"low"},{"effort":"high"}],"default_reasoning_level":"low"}]}"#,
                r#"{"g":{"thinking":true,"efforts":["low","high"],"default":"low"}}"#,
            ),
            (
                "copilot",
                r#"{"data":[{"id":"a","capabilities":{"supports":{"reasoning_effort":["high","low"]}}},{"id":"b","capabilities":{"supports":{"tool_calls":true}}},{"id":"h","capabilities":{"supports":{"max_thinking_budget":32000}}}]}"#,
                r#"{"a":{"thinking":true,"efforts":["low","high"]},"b":{"thinking":false},"h":{"thinking":true}}"#,
            ),
            (
                "openrouter",
                r#"{"data":[{"id":"r","supported_parameters":["reasoning","reasoning_effort"],"reasoning":{"mandatory":true}},{"id":"n","supported_parameters":["tools"]}]}"#,
                r#"{"n":{"thinking":false},"r":{"thinking":true,"always":true,"efforts":["low","medium","high"]}}"#,
            ),
            (
                "groq",
                r#"{"data":[{"id":"q","supported_features":["tools","reasoning"]},{"id":"l","supported_features":["json_mode"]},{"id":"w"}]}"#,
                r#"{"l":{"thinking":false},"q":{"thinking":true},"w":{"thinking":false}}"#,
            ),
            (
                "antigravity",
                r#"{"models":{"x-high":{"supportsThinking":true},"x-low":{"supportsThinking":true},"img":{}}}"#,
                r#"{"img":{"thinking":false},"x":{"thinking":true,"efforts":["high","low"],"default":"high"}}"#,
            ),
            ("nvidia", r#"{"data":[{"id":"m","owned_by":"x"}]}"#, r#"null"#),
            (
                "cloudflare",
                r#"{"result":[{"id":"0b1c-uuid","name":"@cf/a","properties":[{"property_id":"reasoning","value":"true"},{"property_id":"reasoning_effort","value":{"supported_efforts":["high","low"],"default_effort":"low","mandatory":true}},{"property_id":"require_workers_paid","value":"true"}]},{"name":"@cf/b","properties":[{"property_id":"context_window","value":"8000"}]}]}"#,
                r#"{"@cf/a":{"thinking":true,"always":true,"efforts":["low","high"],"default":"low","paid":true},"@cf/b":{"thinking":false,"context":8000}}"#,
            ),
            (
                "intern-ai",
                r#"{"data":[{"id":"m-6","schema_version":"2.4","input_modalities":[{"type":"text","supported_inputs":{"max_context_length":{"value":1048576}}}],"output_modalities":[{"type":"text","max_length":{"value":1048576},"supported_parameters":{"reasoning":{"type":"boolean"}}}]}]}"#,
                r#"{"m-6":{"thinking":true,"context":1048576,"output":1048576}}"#,
            ),
            (
                "copilot",
                r#"{"data":[{"id":"a","capabilities":{"limits":{"max_context_window_tokens":200000,"max_prompt_tokens":128000,"max_output_tokens":16000},"supports":{"tool_calls":true}}}]}"#,
                r#"{"a":{"thinking":false,"context":200000,"input":128000,"output":16000}}"#,
            ),
            (
                "anthropic",
                r#"{"data":[{"id":"c","max_input_tokens":1000000,"max_tokens":128000,"capabilities":{"thinking":{"supported":true}}}]}"#,
                r#"{"c":{"thinking":true,"input":1000000,"output":128000}}"#,
            ),
            (
                "openrouter",
                r#"{"data":[{"id":"r","context_length":262144,"top_provider":{"context_length":262144,"max_completion_tokens":32768},"supported_parameters":["reasoning"]}]}"#,
                r#"{"r":{"thinking":true,"context":262144,"output":32768}}"#,
            ),
            (
                "antigravity",
                r#"{"models":{"x-high":{"supportsThinking":true,"maxTokens":1048576,"maxOutputTokens":65535},"x-low":{"supportsThinking":true,"maxTokens":1048576,"maxOutputTokens":65535}}}"#,
                r#"{"x":{"thinking":true,"efforts":["high","low"],"default":"high","context":1048576,"output":65535}}"#,
            ),
            ("limits only", r#"{"data":[{"id":"z","context_length":8192}]}"#, r#"{"z":{"context":8192}}"#),
            (
                "codex max_context_window",
                r#"{"models":[{"slug":"gpt-6-astra","context_window":272000,"max_context_window":872000}]}"#,
                r#"{"gpt-6-astra":{"context":872000,"compact":272000}}"#,
            ),
            ("codex one window", r#"{"models":[{"slug":"gpt-5.4","context_window":272000}]}"#, r#"{"gpt-5.4":{"context":272000}}"#),
        ];
        for (name, raw, want) in cases {
            let mut infos = model_infos(raw.as_bytes());
            if name == "antigravity" {
                let ids: &[&str] = if raw.contains("img") { &["x-high", "x-low", "img"] } else { &["x-high", "x-low"] };
                infos = fold_infos(infos, &group_variants(&ids.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>()).1);
            }
            let got = if infos.is_empty() { "null".into() } else { gojson::marshal_string(&infos) };
            assert_eq!(got, want, "{name}");
        }
        assert!(model_infos(br#"[{"id":"a","context_length":1}]"#).is_empty());
        assert!(model_infos(br#"{"data":[1],"result":[{"name":"a","context_length":1}]}"#).is_empty());
    }
}
