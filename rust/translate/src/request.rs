//! Requests between the two shapes intact serves at /v1: OpenAI Chat Completions and Anthropic Messages. This is used
//! only when the caller's shape differs from the provider's: a request that already matches is forwarded untouched.
//!
//! A number keeps its text and a schema is carried as it is, so a value that needs no conversion stays the same.

use std::collections::HashSet;

use intact_core::gojson::{self, text};
use intact_core::util;
use serde_json::{Value, json};

use crate::common::{AnthropicOptions, HubOptions, decode, fields, holds, list, list_or_null, num, object, take, take_list, take_text};
use crate::response::tool_id;
use crate::toolnames::ToolNames;

/// Fills Anthropic's required max_tokens when an OpenAI caller sends none.
pub const DEFAULT_MAX_TOKENS: i64 = 8192;

/// Whether a request asks for a streamed answer.
pub fn stream(body: &[u8]) -> bool {
    fields(body, &["stream"])["stream"] == true
}

// ---------- OpenAI Chat Completions to Anthropic Messages ----------

/// Converts a Chat Completions request to a Messages request for a model with these options.
pub fn openai_to_anthropic_for(body: &[u8], options: AnthropicOptions) -> Result<Vec<u8>, String> {
    let mut input = decode(body)?;
    let mut system = Vec::new();
    let mut messages = Vec::new();
    for mut message in take_list(&mut input, "messages") {
        let mut blocks = content_to_blocks(take(&mut message, "content"));
        match text(&message["role"]) {
            "system" | "developer" => system.extend(blocks.into_iter().filter(|b| b["type"] == "text")),
            "user" => append(&mut messages, "user", "content", blocks),
            "assistant" => {
                for mut call in take_list(&mut message, "tool_calls") {
                    let mut function = take(&mut call, "function");
                    blocks.push(object([
                        ("type", "tool_use".into()),
                        ("id", tool_id(text(&call["id"])).into()),
                        ("input", parse_args(text(&function["arguments"]))),
                        ("name", take(&mut function, "name")),
                    ]));
                }
                append(&mut messages, "assistant", "content", blocks);
            }
            "tool" => {
                let mut result = json!({"type": "tool_result", "tool_use_id": tool_id(text(&message["tool_call_id"]))});
                if !blocks.is_empty() {
                    result["content"] = blocks.into();
                }
                append(&mut messages, "user", "content", vec![result]);
            }
            role => return Err(format!("unsupported message role {}", util::quote(role))),
        }
    }
    let after_tool_result = messages.last().is_some_and(|m| list(&m["content"]).iter().any(|b| b["type"] == "tool_result"));
    let mut out = object([("model", take(&mut input, "model")), ("messages", list_or_null(messages))]);
    if !system.is_empty() {
        out["system"] = system.into();
    }

    let asked = ["max_tokens", "max_completion_tokens"].into_iter().map(|key| take(&mut input, key)).find(|v| !v.is_null());
    let max_tokens = asked.as_ref().map_or(DEFAULT_MAX_TOKENS, num);
    out["max_tokens"] = asked.unwrap_or_else(|| DEFAULT_MAX_TOKENS.into());

    let choice = tool_choice(&input["tool_choice"]);
    let forced = choice.as_ref().is_some_and(|c| c["type"] == "any" || c["type"] == "tool");
    let asked_effort = text(&input["reasoning_effort"]);
    let mut keep = &["temperature", "top_p", "stream"][..];
    let mut effort = None;
    if options.adaptive {
        keep = &["stream"];
        effort = anthropic_effort(asked_effort);
        // The unsigned tool-loop rule below is only for budget thinking: adaptive on such a history answered 200.
        if effort.is_some() && !forced {
            out["thinking"] = json!({"type": "adaptive"});
        }
    } else if !forced && !after_tool_result {
        // The translated history carries no signed thinking block, and Anthropic refuses budget thinking on a turn
        // that continues a tool loop without one.
        if let Some(budget) = thinking_budget(asked_effort, max_tokens) {
            out["thinking"] = json!({"type": "enabled", "budget_tokens": budget});
            // Anthropic refuses temperature and top_p while thinking is enabled.
            keep = &["stream"];
        }
    }
    copy_fields(&mut input, &mut out, keep);
    match take(&mut input, "stop") {
        Value::String(stop) => out["stop_sequences"] = vec![Value::String(stop)].into(),
        Value::Array(all) => out["stop_sequences"] = all.into(),
        _ => {}
    }
    if let Some(user) = take_text(&mut input, "user") {
        out["metadata"] = json!({"user_id": user});
    }
    // Anthropic has no JSON mode without a schema.
    if let Some(schema) = input.pointer_mut("/response_format/json_schema/schema").filter(|s| s.is_object()) {
        out["output_config"]["format"] = object([("type", "json_schema".into()), ("schema", schema.take())]);
    }
    if let Some(effort) = effort {
        out["output_config"]["effort"] = effort.into();
    }
    let tools = take_list(&mut input, "tools");
    if !tools.is_empty() {
        out["tools"] = list_or_null(tools.into_iter().filter_map(anthropic_tool).collect());
    }
    if let Some(mut choice) = choice {
        if input["parallel_tool_calls"] == false {
            choice["disable_parallel_tool_use"] = true.into();
        }
        out["tool_choice"] = choice;
    }
    Ok(gojson::marshal(&out))
}

fn anthropic_tool(mut tool: Value) -> Option<Value> {
    let mut function = take(&mut tool, "function");
    if !function.is_object() {
        return None;
    }
    let mut schema = take(&mut function, "parameters");
    if schema.is_null() {
        schema = json!({"type": "object", "properties": {}});
    }
    let mut out = object([("name", take(&mut function, "name")), ("input_schema", schema)]);
    if let Some(description) = take_text(&mut function, "description") {
        out["description"] = description.into();
    }
    Some(out)
}

/// Copies the fields that are there, also a null one.
fn copy_fields(from: &mut Value, to: &mut Value, keys: &[&str]) {
    for key in keys {
        if let Some(value) = from.get_mut(key) {
            to[key] = value.take();
        }
    }
}

/// Adds content under a role, and merges it into the last message when that has the same role: Anthropic and Gemini
/// expect the roles to alternate, and an OpenAI conversation puts each tool result in a message of its own.
pub(crate) fn append(messages: &mut Vec<Value>, role: &str, key: &str, mut content: Vec<Value>) {
    if content.is_empty() {
        return;
    }
    match messages.last_mut().filter(|last| last["role"] == role).and_then(|last| last[key].as_array_mut()) {
        Some(all) => all.append(&mut content),
        None => messages.push(object([("role", role.into()), (key, content.into())])),
    }
}

/// Turns OpenAI message content (a string or a list of parts) into Anthropic content blocks.
fn content_to_blocks(content: Value) -> Vec<Value> {
    let block = |text: String| object([("type", "text".into()), ("text", text.into())]);
    match content {
        Value::String(text) if !text.is_empty() => vec![block(text)],
        Value::Array(parts) => (parts.into_iter())
            .filter_map(|mut part| match text(&part["type"]) {
                "text" | "input_text" => take_text(&mut part, "text").map(block),
                "image_url" => image_block(image_address(&part)),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    }
}

/// The address in an `image_url` part, which some callers write without the object around it.
pub(crate) fn image_address(part: &Value) -> &str {
    let image = &part["image_url"];
    util::first_non_empty(&[text(&image["url"]), text(image)])
}

/// Converts the address of an image, either a data: URL or a web URL.
fn image_block(url: &str) -> Option<Value> {
    if let Some(rest) = url.strip_prefix("data:") {
        let (meta, data) = rest.split_once(',')?;
        let media = meta.strip_suffix(";base64")?;
        return Some(json!({"type": "image", "source": {"type": "base64", "media_type": media, "data": data}}));
    }
    (!url.is_empty()).then(|| json!({"type": "image", "source": {"type": "url", "url": url}}))
}

/// Reads the arguments of a tool call. Anthropic wants an object: an empty or broken string becomes an empty object
/// rather than a failed request.
pub(crate) fn parse_args(text: &str) -> Value {
    decode(text.as_bytes()).unwrap_or_else(|_| json!({}))
}

/// Writes a tool input as call arguments, which a provider reads as an object: JSON text that holds an object is used
/// as it is, not encoded a second time, and no input is "{}".
pub(crate) fn args_text(input: Value) -> String {
    match input {
        Value::Null => "{}".into(),
        Value::String(text) if gojson::parse(text.as_bytes()).is_ok_and(|v| v.is_object()) => text,
        input => gojson::marshal_string(&input),
    }
}

/// The budget thresholds of docs/routing.md, and Anthropic's smallest accepted budget. Both translators use them, so
/// a request that crosses from one shape to the other and back keeps its reasoning level.
const LOW_BUDGET: i64 = 1500;
const MEDIUM_BUDGET: i64 = 6000;
const MIN_THINKING_BUDGET: i64 = 1024;

/// The Anthropic output_config.effort level for a chat reasoning_effort. `None` asks for nothing.
fn anthropic_effort(effort: &str) -> Option<&'static str> {
    Some(match effort.to_lowercase().as_str() {
        "" | "none" => return None,
        "minimal" | "low" => "low",
        "high" => "high",
        "xhigh" => "xhigh",
        "max" => "max",
        _ => "medium",
    })
}

/// Turns an OpenAI reasoning_effort into an Anthropic thinking budget. `None` when the caller asked for no reasoning,
/// or when max_tokens is too small to hold a budget and still leave room for an answer.
fn thinking_budget(effort: &str, max_tokens: i64) -> Option<i64> {
    let (share, ceiling) = match effort {
        "" | "none" => return None,
        "minimal" | "low" => (0.2, LOW_BUDGET),
        "high" | "xhigh" | "max" => (0.8, i64::MAX),
        _ => (0.5, MEDIUM_BUDGET),
    };
    let budget = ((share * max_tokens as f64) as i64).min(ceiling).max(MIN_THINKING_BUDGET);
    (budget < max_tokens).then_some(budget)
}

/// The other direction: the nearest OpenAI reasoning_effort for a budget.
fn effort_for_budget(budget: i64) -> &'static str {
    if budget <= LOW_BUDGET {
        "low"
    } else if budget <= MEDIUM_BUDGET {
        "medium"
    } else {
        "high"
    }
}

/// Maps Anthropic's output_config.effort, which adaptive thinking reads. OpenAI's scale ends at high.
fn adaptive_effort(effort: &str) -> &'static str {
    match effort {
        "low" => "low",
        "medium" => "medium",
        _ => "high",
    }
}

fn tool_choice(choice: &Value) -> Option<Value> {
    match choice {
        Value::String(choice) => match choice.as_str() {
            "auto" => Some(json!({"type": "auto"})),
            "none" => Some(json!({"type": "none"})),
            "required" => Some(json!({"type": "any"})),
            _ => None,
        },
        _ => Some(text(&choice["function"]["name"])).filter(|name| !name.is_empty()).map(|name| json!({"type": "tool", "name": name})),
    }
}

// ---------- Anthropic Messages to OpenAI Chat Completions ----------

/// The names of the tools a Messages request declares, without the ones no provider runs as a function tool: a server
/// tool carries a dated type and no input_schema, so it is never a rename target.
pub fn anthropic_tool_names(body: &[u8]) -> Vec<String> {
    // Tools can come in a message too. Only then the messages are read.
    let mut input = if holds(body, "tool_addition") { decode(body).unwrap_or_default() } else { fields(body, &["tools"]) };
    let tools = take_tools(&mut input).into_iter().filter(|tool| !tool["input_schema"].is_null());
    tools.filter_map(|mut tool| take_text(&mut tool, "name")).collect()
}

/// Converts a Messages request to a Chat Completions request. `names` translates the tool names to the vocabulary that
/// the provider is going to read. The default is for a provider that takes the names the caller sent.
pub fn anthropic_to_openai_for(body: &[u8], names: &ToolNames, options: HubOptions) -> Result<Vec<u8>, String> {
    let mut input = decode(body)?;
    let tools = take_tools(&mut input);
    let mut messages = Vec::new();
    let system = match take(&mut input, "system") {
        Value::String(text) => text,
        Value::Array(blocks) => join_text(&blocks),
        _ => String::new(),
    };
    if !system.is_empty() {
        messages.push(object([("role", "system".into()), ("content", system.into())]));
    }
    for mut message in take_list(&mut input, "messages") {
        let content = take(&mut message, "content");
        let role = text(&message["role"]);
        let Value::Array(blocks) = content else {
            messages.push(object([("role", role.into()), ("content", text_or_empty(content))]));
            continue;
        };
        convert_blocks(blocks, role, names, options, &mut messages)?;
    }
    let mut out = object([("model", take(&mut input, "model")), ("messages", list_or_null(messages))]);

    copy_fields(&mut input, &mut out, &["max_tokens", "temperature", "top_p"]);
    let thinking = &input["thinking"];
    match text(&thinking["type"]) {
        "enabled" => out["reasoning_effort"] = effort_for_budget(num(&thinking["budget_tokens"])).into(),
        "adaptive" => out["reasoning_effort"] = adaptive_effort(text(&input["output_config"]["effort"])).into(),
        _ => {}
    }
    if let Some(stream) = input["stream"].as_bool() {
        out["stream"] = stream.into();
        if stream {
            // The usage of a stream arrives only when asked for.
            out["stream_options"] = json!({"include_usage": true});
        }
    }
    let stop = take_list(&mut input, "stop_sequences");
    if !stop.is_empty() {
        out["stop"] = stop.into();
    }
    if let Some(user) = Some(text(&input["metadata"]["user_id"])).filter(|user| !user.is_empty()) {
        out["user"] = user.into();
    }
    let mut format = input.get_mut("output_config").map_or(Value::Null, |config| take(config, "format"));
    if !format.is_object() {
        format = take(&mut input, "output_format"); // the field that output_config.format replaced
    }
    if format["type"] == "json_schema" && format["schema"].is_object() {
        let schema = object([("name", "response".into()), ("schema", format["schema"].take())]);
        out["response_format"] = object([("type", "json_schema".into()), ("json_schema", schema)]);
    }

    let mut seen = HashSet::new();
    let functions: Vec<_> = (tools.into_iter())
        .filter(|tool| text(&tool["name"]).is_empty() || seen.insert(text(&tool["name"]).to_owned()))
        .filter_map(|tool| chat_tool(tool, names))
        .collect();
    // A tool_choice with no function tool left (only server tools) would be refused upstream, so it goes with them.
    if !functions.is_empty() {
        out["tools"] = functions.into();
        let choice = &input["tool_choice"];
        match text(&choice["type"]) {
            "auto" => out["tool_choice"] = "auto".into(),
            "any" => out["tool_choice"] = "required".into(),
            "none" => out["tool_choice"] = "none".into(),
            "tool" => out["tool_choice"] = json!({"type": "function", "function": {"name": names.to_provider(text(&choice["name"]))}}),
            _ => {}
        }
        if choice["disable_parallel_tool_use"] == true {
            out["parallel_tool_calls"] = false.into();
        }
    }
    Ok(gojson::marshal(&out))
}

/// Adds the messages for one turn: each tool result is a message of its own, before the text of the turn.
fn convert_blocks(blocks: Vec<Value>, role: &str, names: &ToolNames, options: HubOptions, messages: &mut Vec<Value>) -> Result<(), String> {
    let (mut parts, mut calls, mut thinking) = (Vec::new(), Vec::new(), String::new());
    for mut block in blocks {
        match text(&block["type"]) {
            "thinking" => {
                let thought = text(&block["thinking"]);
                if !thought.trim().is_empty() {
                    if !thinking.is_empty() {
                        thinking.push_str("\n\n");
                    }
                    thinking.push_str(thought);
                }
            }
            "text" => parts.push(object([("type", "text".into()), ("text", take(&mut block, "text"))])),
            "image" => {
                let source = &block["source"];
                parts.push(image_part(source).ok_or_else(|| {
                    format!("an image source of type {} is not supported by this provider", util::quote(text(&source["type"])))
                })?);
            }
            "document" => return Err("document blocks are not supported by this provider".into()),
            "tool_use" => {
                let function = json!({"name": names.to_provider(text(&block["name"])), "arguments": args_text(take(&mut block, "input"))});
                calls.push(object([("id", take(&mut block, "id")), ("type", "function".into()), ("function", function)]));
            }
            "tool_result" => {
                let content = take(&mut block, "content");
                let images: Vec<_> =
                    list(&content).iter().filter(|p| p["type"] == "image").filter_map(|p| image_part(&p["source"])).collect();
                let mut content = match content {
                    Value::Array(all) => join_text(&all).into(),
                    content => text_or_empty(content),
                };
                if block["is_error"] == true {
                    content = format!("Error: {}", text(&content)).into();
                }
                messages.push(object([("role", "tool".into()), ("tool_call_id", take(&mut block, "tool_use_id")), ("content", content)]));
                // A tool message carries text only, so its images follow it as a user turn instead of being lost.
                if !images.is_empty() {
                    messages.push(object([("role", "user".into()), ("content", images.into())]));
                }
            }
            // tool_addition is carried in tools[] by take_tools.
            _ => {}
        }
    }
    if role != "assistant" {
        if !parts.is_empty() {
            // Every OpenAI-compatible server accepts a plain string. Content with an image stays a list.
            let content = if parts.iter().all(|p| p["type"] == "text") { join_text(&parts).into() } else { parts.into() };
            messages.push(object([("role", role.into()), ("content", content)]));
        }
        return Ok(());
    }
    if parts.is_empty() && calls.is_empty() {
        return Ok(());
    }
    let content = if parts.is_empty() { Value::Null } else { join_text(&parts).into() };
    let mut message = object([("role", "assistant".into()), ("content", content)]);
    if !calls.is_empty() {
        message["tool_calls"] = calls.into();
        if options.replay_reasoning && !thinking.is_empty() {
            message["reasoning_content"] = thinking.into();
        }
    }
    messages.push(message);
    Ok(())
}

fn text_or_empty(content: Value) -> Value {
    if content.is_string() { content } else { "".into() }
}

fn chat_tool(mut tool: Value, names: &ToolNames) -> Option<Value> {
    let schema = take(&mut tool, "input_schema");
    if schema.is_null() {
        return None; // a server tool (web search, …) has no OpenAI counterpart
    }
    let mut function = object([("name", names.to_provider(text(&tool["name"])).into()), ("parameters", schema)]);
    if let Some(description) = take_text(&mut tool, "description") {
        function["description"] = description.into();
    }
    if tool["strict"].is_boolean() {
        function["strict"] = take(&mut tool, "strict");
    }
    Some(object([("type", "function".into()), ("function", function)]))
}

/// The chat part for an Anthropic image source. `None` when a chat provider cannot read it.
fn image_part(source: &Value) -> Option<Value> {
    let url = match text(&source["type"]) {
        "base64" => format!("data:{};base64,{}", text(&source["media_type"]), text(&source["data"])),
        "url" => text(&source["url"]).to_owned(),
        _ => return None,
    };
    (!url.is_empty()).then(|| object([("type", "image_url".into()), ("image_url", object([("url", url.into())]))]))
}

/// The text of a list of blocks, one line feed between two of them. A plain string in the list counts as text.
pub(crate) fn join_text(blocks: &[Value]) -> String {
    let mut out = String::new();
    for block in blocks {
        if let Value::String(text) = block {
            out.push_str(text);
        } else if block["type"] == "text" {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(text(&block["text"]));
        }
    }
    out
}

/// Moves the declared tools out of a Messages request: the ones in `tools`, then the ones that the inline-tools beta of
/// Claude Code declares inside the messages (and a system array) as `tool_addition` blocks. Only Anthropic's own API
/// reads those blocks. A `tool_reference` names a tool already declared, so it adds nothing.
fn take_tools(input: &mut Value) -> Vec<Value> {
    fn items<'a>(owner: &'a mut Value, key: &str) -> impl Iterator<Item = &'a mut Value> {
        owner.get_mut(key).and_then(Value::as_array_mut).into_iter().flatten()
    }
    let mut tools = take_list(input, "tools");
    let mut scan = |owner: &mut Value, key| {
        for block in items(owner, key).filter(|b| b["type"] == "tool_addition" && b["tool"]["type"] == "tool_definition") {
            tools.push(take(&mut block["tool"], "definition"));
        }
    };
    scan(input, "system");
    items(input, "messages").for_each(|message| scan(message, "content"));
    tools
}
