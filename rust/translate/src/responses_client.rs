//! A caller with the Responses API (the Codex CLI) on a chat provider. Chat providers know only function tools, so the
//! Responses tool kinds are flattened here and restored on the way back, see `responses_answer`.

use std::collections::{HashMap, HashSet, VecDeque};

use intact_core::gojson::{self, marshal_string, text};
use serde_json::{Value, json};

use crate::common::{HubOptions, decode, fields, holds, list, new_id, take};
use crate::compaction::expand_gateway_compactions;
use crate::request::join_text;
use crate::response::clean_tool_text;
use crate::responses::content_text;
use crate::toolnames::{MAX_TOOL_NAME, ToolNames};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolKind {
    Function,
    Custom,
    LocalShell,
}

/// The Responses tool behind one flattened chat tool name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolMeta {
    pub kind: ToolKind,
    pub name: String,
    pub namespace: String,
}

/// The chat tool names of a request, with the Responses tools the caller declared.
pub type ToolMetas = HashMap<String, ToolMeta>;

fn custom_tool_params() -> Value {
    json!({
        "type": "object",
        "properties": {"input": {"type": "string", "description": "The raw freeform tool input (not JSON-encoded)."}},
        "required": ["input"],
        "additionalProperties": false,
    })
}

fn local_shell_params() -> Value {
    json!({
        "type": "object",
        "properties": {
            "command": {"type": "array", "items": {"type": "string"}, "description": r#"Command and arguments, e.g. ["bash", "-lc", "ls -la"]."#},
            "workdir": {"type": "string", "description": "Working directory for the command."},
            "timeout_ms": {"type": "number", "description": "Timeout in milliseconds."},
        },
        "required": ["command"],
    })
}

/// Answers a call whose result the history does not hold. A chat provider refuses a tool call without an answer.
pub(crate) const MISSING_TOOL_RESULT: &str = "[no result: the tool call was interrupted]";

/// The chat name of a Responses tool: chat names allow [A-Za-z0-9_-] and 64 characters.
fn chat_tool_name(tool: &Value, namespace: &str) -> String {
    let name = text(&tool["name"]);
    let mut name = if namespace.is_empty() { clean_tool_text(name) } else { clean_tool_text(&format!("{namespace}__{name}")) };
    name.truncate(MAX_TOOL_NAME);
    name
}

fn custom_tool_description(tool: &Value) -> String {
    let mut out = text(&tool["description"]).to_owned();
    if !out.is_empty() {
        out.push_str("\n\n");
    }
    out.push_str(
        r#"This is a FREEFORM tool: pass the raw input text in the "input" string argument, exactly as the tool expects it (do not wrap it in JSON)."#,
    );
    let format = &tool["format"];
    let definition = text(&format["definition"]);
    if text(&format["type"]) == "grammar" && !definition.is_empty() {
        out.push_str(&format!("\nThe input must match this {} grammar:\n{definition}", text(&format["syntax"])));
    }
    out
}

/// Flattens a tool output: a string, or a list of content items.
fn output_text(output: &Value) -> String {
    let part = |part: &Value| match part {
        Value::String(part) => Some(part.clone()),
        Value::Object(_) => Some(match (&part["text"], text(&part["type"])) {
            (Value::String(text), _) => text.clone(),
            (_, "input_image") => "[image]".to_owned(),
            // The file's bytes are base64. As text they cost millions of tokens.
            (_, "input_file") => format!("[file: {}]", text(&part["filename"])),
            _ => marshal_string(part),
        }),
        _ => None,
    };
    match output {
        Value::String(output) => output.clone(),
        Value::Array(parts) => parts.iter().filter_map(part).collect::<Vec<_>>().join("\n"),
        Value::Null => String::new(),
        other => marshal_string(other),
    }
}

/// The images of a tool output as chat parts.
fn output_images(output: &Value) -> Vec<Value> {
    list(output).iter().filter(|part| text(&part["type"]) == "input_image").filter_map(image_part).collect()
}

fn image_part(part: &Value) -> Option<Value> {
    let image = &part["image_url"];
    let url = [text(image), text(&image["url"]), text(&part["url"])].into_iter().find(|url| !url.is_empty())?;
    Some(json!({"type": "image_url", "image_url": {"url": url}}))
}

/// The parts of a request that declare tools. The input is read only when it does.
fn with_tools(body: &[u8]) -> Value {
    if holds(body, "additional_tools") { decode(body).unwrap_or_default() } else { fields(body, &["tools"]) }
}

/// The tools a chat provider can run, once per chat name: those of the request and of its additional_tools items.
/// Hosted tools (web_search, tool_search, …) run at OpenAI only.
fn chat_tools(request: &Value) -> Vec<(String, ToolMeta, &Value)> {
    fn add<'a>(tool: &'a Value, namespace: &str, seen: &mut HashSet<String>, out: &mut Vec<(String, ToolMeta, &'a Value)>) {
        let own_name = text(&tool["name"]);
        let (kind, name) = match text(&tool["type"]) {
            "namespace" => return list(&tool["tools"]).iter().for_each(|inner| add(inner, own_name, seen, out)),
            "function" | "custom" if own_name.is_empty() => return,
            "function" => (ToolKind::Function, chat_tool_name(tool, namespace)),
            "custom" => (ToolKind::Custom, chat_tool_name(tool, namespace)),
            "local_shell" => (ToolKind::LocalShell, "local_shell".to_owned()),
            _ => return,
        };
        if seen.insert(name.clone()) {
            let meta = match kind {
                ToolKind::LocalShell => ToolMeta { kind, name: name.clone(), namespace: String::new() },
                _ => ToolMeta { kind, name: own_name.to_owned(), namespace: namespace.to_owned() },
            };
            out.push((name, meta, tool));
        }
    }
    let more = list(&request["input"]).iter().filter(|item| text(&item["type"]) == "additional_tools");
    let (mut seen, mut out) = (HashSet::new(), Vec::new());
    for tool in list(&request["tools"]).iter().chain(more.flat_map(|item| list(&item["tools"]))) {
        add(tool, "", &mut seen, &mut out);
    }
    out
}

/// The function tool names a Responses request declares. The custom tools and the harness's own local_shell are not
/// renamed, so neither is a target of a rename.
pub fn responses_tool_names(body: &[u8]) -> Vec<String> {
    let request = with_tools(body);
    chat_tools(&request).into_iter().filter(|(_, meta, _)| meta.kind == ToolKind::Function).map(|(name, ..)| name).collect()
}

/// Maps each chat tool name that `responses_to_openai` declares to the Responses tool the caller declared. `vocab` is the
/// translation the request goes out with, so the key is the name the provider answers with.
pub fn responses_tools(body: &[u8], vocab: &ToolNames) -> ToolMetas {
    let request = with_tools(body);
    chat_tools(&request).into_iter().map(|(name, meta, _)| (provider_name(name, meta.kind, vocab), meta)).collect()
}

/// A custom tool carries a grammar written for its name, and local_shell is the harness's own: neither is renamed.
fn provider_name(name: String, kind: ToolKind, vocab: &ToolNames) -> String {
    if kind == ToolKind::Function { vocab.to_provider(&name) } else { name }
}

/// The chat turns of a Responses input, while they are built.
#[derive(Default)]
struct Turns {
    system: Vec<String>,
    msgs: Vec<Value>,
    /// The summary text of the reasoning items since the last call or turn.
    reasoning: String,
    replay_reasoning: bool,
}

impl Turns {
    fn say(&mut self, role: &str, said: String) {
        if said.is_empty() {
            return;
        }
        if let Some(last) = self.msgs.last_mut()
            && text(&last["role"]) == role
            && last["tool_calls"].is_null()
            && let Some(Value::String(content)) = last.get_mut("content")
        {
            content.push('\n');
            content.push_str(&said);
            return;
        }
        self.msgs.push(json!({"role": role, "content": said}));
    }

    /// Parallel calls come as separate items. A chat provider wants them in one assistant turn, answered right after it.
    fn call(&mut self, item: &Value, name: String, args: String) {
        let call = json!({"id": call_id(item), "type": "function", "function": {"name": name, "arguments": args}});
        if self.msgs.last().is_none_or(|last| text(&last["role"]) != "assistant") {
            self.msgs.push(json!({"role": "assistant", "content": null}));
        }
        let Some(turn) = self.msgs.last_mut() else { return };
        match &mut turn["tool_calls"] {
            Value::Array(calls) => calls.push(call),
            calls => *calls = json!([call]),
        }
        if self.replay_reasoning && !self.reasoning.is_empty() {
            let reasoning = std::mem::take(&mut self.reasoning);
            turn["reasoning_content"] = match text(&turn["reasoning_content"]) {
                "" => reasoning.into(),
                before => format!("{before}\n\n{reasoning}").into(),
            };
        }
    }

    fn item(&mut self, item: &Value, vocab: &ToolNames) {
        if let Value::String(said) = item {
            self.reasoning.clear();
            return self.say("user", said.clone());
        }
        match text(&item["type"]) {
            "message" => self.message(item),
            "" if !item["role"].is_null() => self.message(item),
            "function_call" => {
                let args = Some(text(&item["arguments"])).filter(|args| !args.is_empty()).unwrap_or("{}");
                self.call(item, vocab.to_provider(&chat_tool_name(item, text(&item["namespace"]))), args.to_owned());
            }
            "custom_tool_call" => {
                let args = marshal_string(&json!({"input": output_text(&item["input"])}));
                self.call(item, chat_tool_name(item, text(&item["namespace"])), args);
            }
            "local_shell_call" => {
                let action = &item["action"];
                let mut args = json!({"command": action["command"]});
                if args["command"].is_null() {
                    args["command"] = json!([]);
                }
                for (from, to) in [("working_directory", "workdir"), ("timeout_ms", "timeout_ms")] {
                    if !action[from].is_null() {
                        args[to] = action[from].clone();
                    }
                }
                self.call(item, "local_shell".to_owned(), marshal_string(&args));
            }
            "function_call_output" | "custom_tool_call_output" | "local_shell_call_output" => {
                self.reasoning.clear();
                let mut content = output_text(&item["output"]);
                // An interrupted tool run is an error result, as is_error is on the Messages route.
                if text(&item["status"]) == "incomplete" {
                    content.insert_str(0, "Error: ");
                }
                self.msgs.push(json!({"role": "tool", "tool_call_id": call_id(item), "content": content}));
                // A tool message carries text only, so its images follow it as a user turn.
                let images = output_images(&item["output"]);
                if !images.is_empty() {
                    self.msgs.push(json!({"role": "user", "content": images}));
                }
            }
            // The encrypted state of a reasoning item is OpenAI's own and no other provider reads it. Only its summary
            // goes on, as reasoning_content.
            "reasoning" => {
                for part in list(&item["summary"]).iter().map(|part| text(&part["text"])).filter(|part| !part.trim().is_empty()) {
                    if !self.reasoning.is_empty() {
                        self.reasoning.push_str("\n\n");
                    }
                    self.reasoning.push_str(part);
                }
            }
            // The items of hosted tools ran at OpenAI.
            _ => {}
        }
    }

    fn message(&mut self, item: &Value) {
        let (parts, all_text) = chat_parts(&item["content"]);
        let role = match text(&item["role"]) {
            "system" | "developer" => {
                self.system.extend(Some(join_text(&parts)).filter(|text| !text.is_empty()));
                return;
            }
            "assistant" => "assistant",
            _ => {
                self.reasoning.clear();
                "user"
            }
        };
        if all_text {
            self.say(role, join_text(&parts));
        } else if !parts.is_empty() {
            self.msgs.push(json!({"role": role, "content": parts}));
        }
    }
}

fn call_id(item: &Value) -> &str {
    match text(&item["call_id"]) {
        "" => text(&item["id"]),
        id => id,
    }
}

/// Converts a Responses request to a Chat Completions request. `vocab` translates the function tool names to the
/// vocabulary the provider is going to read.
pub fn responses_to_openai(body: &[u8], vocab: &ToolNames) -> Result<Vec<u8>, String> {
    responses_to_openai_for(body, vocab, HubOptions::default())
}

/// The same for a provider with its own options.
pub fn responses_to_openai_for(body: &[u8], vocab: &ToolNames, opt: HubOptions) -> Result<Vec<u8>, String> {
    let expanded = expand_gateway_compactions(body, false)?;
    let mut request = decode(expanded.as_deref().unwrap_or(body))?;
    let mut turns = Turns { replay_reasoning: opt.replay_reasoning, ..Turns::default() };
    turns.system.extend(Some(text(&request["instructions"])).filter(|text| !text.is_empty()).map(str::to_owned));
    match &request["input"] {
        Value::String(said) => turns.say("user", said.clone()),
        input => list(input).iter().for_each(|item| turns.item(item, vocab)),
    }

    let mut messages = heal_tool_pairs(turns.msgs);
    if messages.is_empty() {
        messages.push(json!({"role": "user", "content": "..."}));
    }
    if !turns.system.is_empty() {
        messages.insert(0, json!({"role": "system", "content": turns.system.join("\n\n")}));
    }
    let stream = request["stream"] == true;
    let mut out = json!({"model": take(&mut request, "model"), "messages": messages, "stream": stream});
    if stream {
        out["stream_options"] = json!({"include_usage": true});
    }
    let tools: Vec<_> = chat_tools(&request).into_iter().map(|(name, meta, tool)| chat_tool(name, meta.kind, tool, vocab)).collect();
    if !tools.is_empty() {
        out["tools"] = tools.into();
        if request["parallel_tool_calls"] == false {
            out["parallel_tool_calls"] = false.into();
        }
    }
    match &request["tool_choice"] {
        Value::String(choice) => out["tool_choice"] = choice.as_str().into(),
        choice @ Value::Object(_) => {
            out["tool_choice"] = match text(&choice["type"]) {
                "function" | "custom" => {
                    json!({"type": "function", "function": {"name": chat_tool_name(choice, text(&choice["namespace"]))}})
                }
                kind @ ("none" | "auto" | "required") => kind.into(),
                "allowed_tools" if text(&choice["mode"]) == "required" => "required".into(),
                // A hosted tool is not forwarded, so it cannot be forced.
                _ => "auto".into(),
            }
        }
        _ => {}
    }
    for (from, to) in [("max_output_tokens", "max_tokens"), ("temperature", "temperature"), ("top_p", "top_p")] {
        if !request[from].is_null() {
            out[to] = request[from].clone();
        }
    }
    let effort = text(&request["reasoning"]["effort"]);
    if !matches!(effort, "" | "none") {
        out["reasoning_effort"] = effort.into();
    }
    let format = &request["text"]["format"];
    match text(&format["type"]) {
        "json_schema" if !format["schema"].is_null() => {
            let name = Some(text(&format["name"])).filter(|name| !name.is_empty()).unwrap_or("response");
            let mut schema = json!({"name": name, "schema": format["schema"]});
            if format["strict"].is_boolean() {
                schema["strict"] = format["strict"].clone();
            }
            out["response_format"] = json!({"type": "json_schema", "json_schema": schema});
        }
        "json_schema" | "json_object" => out["response_format"] = json!({"type": "json_object"}),
        _ => {}
    }
    Ok(gojson::marshal(&out))
}

fn chat_tool(name: String, kind: ToolKind, tool: &Value, vocab: &ToolNames) -> Value {
    let mut function = json!({"name": provider_name(name, kind, vocab)});
    let (description, params) = match kind {
        ToolKind::Custom => (custom_tool_description(tool), custom_tool_params()),
        ToolKind::LocalShell => ("Run a shell command on the user's machine and return its output.".to_owned(), local_shell_params()),
        ToolKind::Function => {
            if tool["strict"].is_boolean() {
                function["strict"] = tool["strict"].clone();
            }
            let params = Some(&tool["parameters"]).filter(|params| !params.is_null()).cloned();
            (text(&tool["description"]).to_owned(), params.unwrap_or_else(|| json!({"type": "object", "properties": {}})))
        }
    };
    function["description"] = description.into();
    function["parameters"] = params;
    json!({"type": "function", "function": function})
}

/// Message content as chat parts, and whether every part is text.
fn chat_parts(content: &Value) -> (Vec<Value>, bool) {
    let text_part = |text: &str| (!text.is_empty()).then(|| json!({"type": "text", "text": text}));
    let mut all_text = true;
    let parts = match content {
        Value::String(content) => text_part(content).into_iter().collect(),
        parts => list(parts)
            .iter()
            .filter_map(|part| match part {
                Value::String(part) => text_part(part),
                part if text(&part["type"]) == "input_image" => image_part(part).inspect(|_| all_text = false),
                part => text_part(text(&part["text"])),
            })
            .collect(),
    };
    (parts, all_text)
}

/// The state of `heal_tool_pairs`.
#[derive(Default)]
struct Healed {
    out: Vec<Value>,
    /// The calls of the last assistant turn that have no answer yet.
    pending: VecDeque<String>,
    /// Results without a call, and other messages, that came inside an unanswered batch.
    deferred: Vec<Value>,
    held: Vec<Value>,
}

impl Healed {
    fn orphan(&mut self, msg: &Value) {
        let label = match text(&msg["tool_call_id"]) {
            "" => "[Tool Result]".to_owned(),
            id => format!("[Tool Result ({id})]"),
        };
        self.out.push(json!({"role": "user", "content": format!("{label}: {}", content_text(&msg["content"]))}));
    }

    fn flush(&mut self) {
        for id in std::mem::take(&mut self.pending) {
            self.out.push(json!({"role": "tool", "tool_call_id": id, "content": MISSING_TOOL_RESULT}));
        }
        for msg in std::mem::take(&mut self.deferred) {
            self.orphan(&msg);
        }
        self.out.append(&mut self.held);
    }

    fn result(&mut self, mut msg: Value) {
        if text(&msg["tool_call_id"]).is_empty()
            && let Some(first) = self.pending.front()
        {
            msg["tool_call_id"] = first.as_str().into();
        }
        let id = text(&msg["tool_call_id"]);
        if let Some(at) = self.pending.iter().position(|pending| pending == id) {
            self.pending.remove(at);
            self.out.push(msg);
            if self.pending.is_empty() {
                self.flush();
            }
        } else if self.pending.is_empty() {
            self.orphan(&msg);
        } else {
            self.deferred.push(msg);
        }
    }
}

/// Gives every tool call an answer right after its assistant turn, and turns a result without a call into user text: a
/// chat provider refuses a history where the two do not pair. Another message inside an unanswered batch (Codex puts
/// notices there) moves after the batch, so the outputs that follow it still pair.
pub(crate) fn heal_tool_pairs(msgs: Vec<Value>) -> Vec<Value> {
    let mut healed = Healed::default();
    for mut msg in msgs {
        let role = text(&msg["role"]);
        if role == "tool" {
            healed.result(msg);
            continue;
        }
        if !healed.pending.is_empty() && role != "assistant" {
            healed.held.push(msg);
            continue;
        }
        healed.flush();
        if let Some(Value::Array(calls)) = msg.get_mut("tool_calls") {
            for call in calls.iter_mut().filter(|call| call.is_object()) {
                if text(&call["id"]).is_empty() {
                    call["id"] = new_id("call_").into();
                }
                healed.pending.push_back(text(&call["id"]).to_owned());
            }
        }
        healed.out.push(msg);
    }
    healed.flush();
    healed.out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn turns(messages: &Value) -> Vec<String> {
        list(messages).iter().map(|msg| format!("{}:{}", text(&msg["role"]), content_text(&msg["content"]))).collect()
    }

    #[test]
    fn a_message_inside_a_batch_moves_after_it() {
        let batch = json!([
            {"role": "assistant", "tool_calls": [{"id": "A"}, {"id": "B"}]},
            {"role": "tool", "tool_call_id": "A", "content": "outA"},
            {"role": "user", "content": "notice"},
        ]);
        let heal = |more: Value| turns(&heal_tool_pairs([list(&batch), list(&more)].concat()).into());
        assert_eq!(
            heal(json!([{"role": "tool", "tool_call_id": "B", "content": "outB"}, {"role": "user", "content": "next"}])),
            ["assistant:", "tool:outA", "tool:outB", "user:notice", "user:next"]
        );
        assert_eq!(
            heal(json!([{"role": "tool", "tool_call_id": "C", "content": "outC"}, {"role": "assistant", "content": "done"}])),
            [
                "assistant:",
                "tool:outA",
                &format!("tool:{MISSING_TOOL_RESULT}"),
                "user:[Tool Result (C)]: outC",
                "user:notice",
                "assistant:done"
            ]
        );
    }

    #[test]
    fn a_codex_request_becomes_a_chat_request() {
        let body = json!({"model": "m", "instructions": "be an agent", "stream": true, "max_output_tokens": 500, "tool_choice": "auto",
        "input": [
            {"type": "message", "role": "developer", "content": [{"type": "input_text", "text": "sandbox"}]},
            {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "list files"}]},
            {"type": "reasoning", "summary": [{"type": "summary_text", "text": "I should look."}], "encrypted_content": "gAAA"},
            {"type": "function_call", "call_id": "c1", "name": "connect", "namespace": "mcp__db", "arguments": "{}"},
            {"type": "function_call", "call_id": "c2", "name": "exec", "arguments": ""},
            {"type": "function_call_output", "call_id": "c1", "status": "incomplete", "output": "cut off"},
            {"type": "function_call_output", "call_id": "c2", "output": [{"type": "input_text", "text": "a.go"},
                {"type": "input_image", "image_url": "data:image/png;base64,QUJD"}, {"type": "input_file", "filename": "a.pdf", "file_data": "QUJD"}]},
            {"type": "custom_tool_call", "call_id": "c3", "name": "apply_patch", "input": "*** Begin"},
            {"role": "user", "content": "go on"},
        ],
        "tools": [
            {"type": "function", "name": "exec", "strict": false, "parameters": {"type": "object"}},
            {"type": "namespace", "name": "mcp__db", "tools": [{"type": "function", "name": "connect"}]},
            {"type": "custom", "name": "apply_patch", "format": {"type": "grammar", "syntax": "lark", "definition": "start: x"}},
            {"type": "web_search"},
        ]});
        let options = HubOptions { replay_reasoning: true };
        let out = gojson::parse(&responses_to_openai_for(&gojson::marshal(&body), &ToolNames::default(), options).unwrap()).unwrap();
        // The image of a tool result follows the batch as a user turn, and a stand-in answers the call without a result.
        assert_eq!(
            turns(&out["messages"]),
            [
                "system:be an agent\n\nsandbox",
                "user:list files",
                "assistant:",
                "tool:Error: cut off",
                "tool:a.go\n[image]\n[file: a.pdf]",
                "user:",
                "assistant:",
                &format!("tool:{MISSING_TOOL_RESULT}"),
                "user:go on",
            ]
        );
        let calls = &out["messages"][2];
        assert_eq!(calls["reasoning_content"], "I should look.");
        assert_eq!(calls["tool_calls"][0]["function"], json!({"name": "mcp__db__connect", "arguments": "{}"}));
        assert_eq!(out["messages"][6]["tool_calls"][0]["function"]["arguments"], r#"{"input":"*** Begin"}"#);
        assert_eq!(out["messages"][5]["content"], json!([{"type": "image_url", "image_url": {"url": "data:image/png;base64,QUJD"}}]));
        let names: Vec<_> = list(&out["tools"]).iter().map(|tool| text(&tool["function"]["name"])).collect();
        assert_eq!(names, ["exec", "mcp__db__connect", "apply_patch"]);
        assert_eq!((&out["max_tokens"], &out["stream_options"]), (&json!(500), &json!({"include_usage": true})));
    }
}
