use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::LazyLock;
use std::time::Duration;

use intact_core::{gojson, util};
use serde_json::{Map, Value, json};

use super::fetch::{FetchConfig, Fetched, fetch};
use super::fixed::schema;
use super::json::{is_true, list, new_id, number, object, text_of};
use super::mcp::{Mcp, McpTool};
use super::toolsearch::{DEFAULT_HITS, bm25_search, regex_search, searchable_of};
use crate::{first_object, go_quote};

enum Handler {
    Mcp { server: String, remote: String },
    Search,
    Fetch,
}

/// The calls intact makes to the model for one request. At the bound the answer ends with stop_reason pause_turn,
/// which a client takes as a request to send the conversation back and go on.
pub const MAX_TURNS: u32 = 10;

/// A request that cannot be served, for the caller to see.
#[derive(Debug)]
pub struct RequestError {
    pub message: String,
}

impl std::fmt::Display for RequestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for RequestError {}

/// What follows an answer of the model.
pub enum Step {
    /// The next request to send it.
    Next(Vec<u8>),
    /// The message to answer the client with.
    Final(Value),
}

/// One request being served: the request as the model is sent it, the tools intact runs, and what the client will
/// be answered with.
#[derive(Default)]
pub struct Plan {
    /// Whether the client asked for a stream. The model is always called without one; the finished message is what
    /// the client gets.
    pub stream: bool,

    req: Map<String, Value>,
    handled: HashMap<String, Handler>,
    clients: HashMap<String, Mcp>,
    active: Vec<Value>,
    /// The tools that stay out of the request until a search finds them, by name, in the order declared.
    deferred: HashMap<String, Value>,
    order: Vec<String>,
    loaded: HashSet<String>,
    /// Server and remote name to the name the model sees.
    mcp_names: HashMap<(String, String), String>,

    search_name: String,
    search_key: &'static str,
    regex: bool,
    fetch_name: String,
    fetch_config: FetchConfig,
    fetch_uses: i64,
    urls: HashSet<String>,

    out: Vec<Value>,
    usage: BTreeMap<String, i64>,
    server: BTreeMap<String, i64>,
    tier: String,
    turns: u32,
}

/// The `type` of a tool, a block or a message.
fn kind(v: &Value) -> &str {
    v["type"].as_str().unwrap_or("")
}

fn str<'a>(v: &'a Value, key: &str) -> &'a str {
    v[key].as_str().unwrap_or("")
}

fn strings(v: &Value) -> Vec<String> {
    list(v).iter().filter_map(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned).collect()
}

fn flag(v: &Value, default: bool) -> bool {
    v.as_bool().unwrap_or(default)
}

/// Whether a Messages request declares a tool that Plan runs.
pub fn wants(body: &[u8]) -> bool {
    let Ok(m) = gojson::pick_first(body, &["mcp_servers", "tools"]) else { return false };
    let of = |key: &str| m.get(key).and_then(Value::as_array).map_or(&[][..], Vec::as_slice);
    !of("mcp_servers").is_empty()
        || of("tools").iter().any(|t| kind(t).starts_with("tool_search_tool_") || kind(t).starts_with("web_fetch"))
}

const FETCH_DESCRIPTION: &str = "Fetch the text of a web page. Only a URL that appears earlier in the conversation, \
in a user message or a tool result, can be fetched.";

impl Plan {
    /// Reads a request into a Plan. It connects to the MCP servers the request names, to learn their tools.
    pub async fn prepare(body: &[u8]) -> Result<Plan, RequestError> {
        let fail = |message: String| RequestError { message };
        let mut m = first_object(body).map_err(|_| fail("the request is not JSON".to_owned()))?;
        let mut p = Plan { stream: m.get("stream").is_some_and(is_true), ..Plan::default() };
        m.insert("stream".to_owned(), false.into());
        let servers = m.remove("mcp_servers").unwrap_or_default();

        let mut client_tools = Vec::new();
        let mut toolsets: HashMap<String, Value> = HashMap::new();
        let mut search_on = false;
        for tool in m.get("tools").map_or(&[][..], list) {
            let of = kind(tool);
            if of.starts_with("tool_search_tool_") {
                search_on = true;
                p.search_name = str(tool, "name").to_owned();
                p.regex = of.contains("regex");
                p.search_key = if p.regex { "pattern" } else { "query" };
                if p.search_name.is_empty() {
                    p.search_name = format!("tool_search_tool_{}", if p.regex { "regex" } else { "bm25" });
                }
            } else if of.starts_with("web_fetch") {
                p.fetch_name = util::first_non_empty(&[str(tool, "name"), "web_fetch"]).to_owned();
                p.fetch_config = FetchConfig {
                    max_uses: number(&tool["max_uses"]),
                    max_tokens: number(&tool["max_content_tokens"]),
                    allowed: strings(&tool["allowed_domains"]),
                    blocked: strings(&tool["blocked_domains"]),
                };
            } else if of == "mcp_toolset" {
                toolsets.insert(str(tool, "mcp_server_name").to_owned(), tool.clone());
            } else {
                client_tools.push(if tool.is_object() { tool.clone() } else { Value::Null });
            }
        }

        let mut used = HashSet::new();
        if search_on {
            used.insert(p.search_name.clone());
        }
        if !p.fetch_name.is_empty() {
            used.insert(p.fetch_name.clone());
        }
        for mut tool in client_tools {
            let name = str(&tool, "name").to_owned();
            used.insert(name.clone());
            let deferred = is_true(&tool["defer_loading"]);
            if let Some(tool) = tool.as_object_mut() {
                tool.remove("defer_loading");
            }
            if deferred && search_on {
                p.add_deferred(name, tool);
            } else {
                p.active.push(tool);
            }
        }

        for server in list(&servers) {
            let (name, url) = (str(server, "name"), str(server, "url"));
            if name.is_empty() || url.is_empty() {
                return Err(fail("an MCP server needs a name and a url".to_owned()));
            }
            let connect = async {
                let mut client = Mcp::connect(url, str(server, "authorization_token")).await?;
                let tools = client.list_tools().await?;
                Ok::<_, String>((client, tools))
            };
            let connected = tokio::time::timeout(Duration::from_secs(30), connect).await;
            let (client, tools) = connected
                .unwrap_or_else(|_| Err(intact_core::net::DEADLINE.to_owned()))
                .map_err(|e| fail(format!("cannot reach MCP server {}: {e}", go_quote(name))))?;
            p.clients.insert(name.to_owned(), client);
            let toolset = toolsets.get(name).unwrap_or(&Value::Null);
            p.add_server_tools(name, tools, toolset, search_on, &mut used);
        }

        if search_on {
            p.handled.insert(p.search_name.clone(), Handler::Search);
        }
        if !p.fetch_name.is_empty() {
            p.handled.insert(p.fetch_name.clone(), Handler::Fetch);
            let properties = json!({"url": {"type": "string", "description": "The URL of the page to fetch."}});
            p.active.push(json!({"name": p.fetch_name, "description": FETCH_DESCRIPTION, "input_schema": schema(properties, &["url"])}));
        }

        if let Some(Value::Array(messages)) = m.get_mut("messages") {
            let normalized = p.normalize(std::mem::take(messages));
            m.insert("messages".to_owned(), normalized);
        }
        p.req = m;
        if search_on && !p.order.is_empty() {
            let tool = p.search_tool();
            p.active.push(tool);
        }
        p.rebuild_tools();
        Ok(p)
    }

    fn add_server_tools(&mut self, server: &str, tools: Vec<McpTool>, toolset: &Value, search_on: bool, used: &mut HashSet<String>) {
        let (defaults, configs) = (&toolset["default_config"], &toolset["configs"]);
        for tool in tools {
            let config = &configs[tool.name.as_str()];
            if !flag(&config["enabled"], flag(&defaults["enabled"], true)) {
                continue;
            }
            let model_name = if used.contains(&tool.name) { format!("{server}__{}", tool.name) } else { tool.name.clone() };
            used.insert(model_name.clone());
            self.handled.insert(model_name.clone(), Handler::Mcp { server: server.to_owned(), remote: tool.name.clone() });
            self.mcp_names.insert((server.to_owned(), tool.name), model_name.clone());
            let definition = json!({"name": model_name, "description": tool.description, "input_schema": tool.input_schema});
            if search_on && flag(&config["defer_loading"], flag(&defaults["defer_loading"], false)) {
                self.add_deferred(model_name, definition);
            } else {
                self.active.push(definition);
            }
        }
    }

    fn add_deferred(&mut self, name: String, definition: Value) {
        self.deferred.insert(name.clone(), definition);
        self.order.push(name);
    }

    /// The tool the model searches the deferred ones with. The model of Anthropic knows it by training; any other
    /// is told what it does, and which tools it can find.
    fn search_tool(&self) -> Value {
        let shown = self.order.len().min(200);
        let more = if self.order.len() > 200 { format!(", and {} more", self.order.len() - 200) } else { String::new() };
        let (description, argument) = if self.regex {
            (
                "Search for tools you have not been given yet. Give a case-insensitive regular expression; \
                it is matched against each tool's name, description and arguments.",
                "A regular expression of at most 200 characters, such as \"get_.*_data\" or \"database.*query|query.*database\".",
            )
        } else {
            (
                "Search for tools you have not been given yet. Describe what you need in natural language; the best matches are returned.",
                "A natural language query of at most 500 characters.",
            )
        };
        let description = format!(
            "{description} The tools it finds can be called right after. Tools available to search: {}{more}.",
            self.order[..shown].join(", ")
        );
        let mut properties = Map::new();
        properties.insert(self.search_key.to_owned(), json!({"type": "string", "description": argument}));
        properties.insert("limit".to_owned(), json!({"type": "integer", "description": "How many tools to return at most. Default 5."}));
        json!({"name": self.search_name, "description": description, "input_schema": schema(properties.into(), &[self.search_key])})
    }

    fn rebuild_tools(&mut self) {
        let mut tools = self.active.clone();
        tools.extend(self.order.iter().filter(|n| self.loaded.contains(*n)).map(|n| self.deferred[n].clone()));
        if tools.is_empty() {
            self.req.remove("tools");
        } else {
            self.req.insert("tools".to_owned(), tools.into());
        }
    }

    /// The request to send the model now.
    pub fn request(&self) -> Vec<u8> {
        gojson::marshal(&self.req)
    }

    /// Takes the model's answer to the request. When the answer calls tools that intact runs, it runs them and
    /// gives the next request to send; when it does not, the message to answer the client with.
    pub async fn advance(&mut self, answer: &[u8]) -> Result<Step, String> {
        let mut message = first_object(answer).map_err(|e| format!("the model's answer is not JSON: {e}"))?;
        self.add_usage(message.get("usage"));
        let Value::Array(content) = message.remove("content").unwrap_or_default() else {
            return Ok(Step::Final(self.finish(&message, "")));
        };
        let (mut mine, mut client) = (false, false);
        for block in content.iter().filter(|b| kind(b) == "tool_use") {
            if self.handled.contains_key(str(block, "name")) {
                mine = true;
            } else {
                client = true;
            }
        }
        if !mine {
            self.out.extend(content);
            return Ok(Step::Final(self.finish(&message, "")));
        }

        let (mut internal, mut results) = (Vec::new(), Vec::new());
        for block in content {
            let name = str(&block, "name").to_owned();
            if kind(&block) != "tool_use" || !self.handled.contains_key(&name) {
                self.out.push(block.clone());
                internal.push(block);
                continue;
            }
            let ran = self.run(&name, &block["input"]).await;
            internal.push(json!({"type": "tool_use", "id": ran.id, "name": block["name"], "input": block["input"]}));
            let mut result = json!({"type": "tool_result", "tool_use_id": ran.id, "content": ran.text});
            if ran.is_error {
                result["is_error"] = true.into();
            }
            results.push(result);
            self.out.extend([ran.call, ran.result]);
        }
        if client {
            // The client runs its own tools, then sends the conversation back.
            return Ok(Step::Final(self.finish(&message, "")));
        }
        self.turns += 1;
        if self.turns >= MAX_TURNS {
            return Ok(Step::Final(self.finish(&message, "pause_turn")));
        }
        let mut messages = match self.req.remove("messages") {
            Some(Value::Array(all)) => all,
            _ => Vec::new(),
        };
        messages.push(json!({"role": "assistant", "content": internal}));
        messages.push(json!({"role": "user", "content": results}));
        self.req.insert("messages".to_owned(), messages.into());
        self.after_first_turn();
        self.rebuild_tools();
        Ok(Step::Next(self.request()))
    }

    /// Drops what applied to the first call only: a tool forced by tool_choice would be forced again at every turn.
    fn after_first_turn(&mut self) {
        if self.req.get("tool_choice").is_some_and(|choice| matches!(kind(choice), "any" | "tool")) {
            self.req.remove("tool_choice");
        }
    }

    /// Puts a web search that intact ran before the first call at the head of the answer. The URLs it found may be
    /// fetched from then on, as they may be in Anthropic's API.
    pub fn preface(&mut self, call: Value, result: Value, searches: i64) {
        self.harvest_search(&result);
        self.out.extend([call, result]);
        *self.server.entry("web_search_requests".to_owned()).or_default() += searches;
    }

    fn harvest_search(&mut self, result: &Value) {
        for item in list(&result["content"]) {
            let url = str(item, "url");
            if !url.is_empty() {
                self.urls.insert(trim_url(url).to_owned());
            }
        }
    }

    fn finish(&mut self, message: &Map<String, Value>, stop: &str) -> Value {
        let of = |key: &str| message.get(key).cloned().unwrap_or_default();
        let stop = if stop.is_empty() { message.get("stop_reason").and_then(Value::as_str).unwrap_or("") } else { stop };
        let mut usage: Map<String, Value> = self.usage.iter().map(|(k, v)| (k.clone(), (*v).into())).collect();
        if !self.tier.is_empty() {
            usage.insert("service_tier".to_owned(), self.tier.clone().into());
        }
        if !self.server.is_empty() {
            let server: Map<String, Value> = self.server.iter().map(|(k, v)| (k.clone(), (*v).into())).collect();
            usage.insert("server_tool_use".to_owned(), server.into());
        }
        json!({"id": of("id"), "type": "message", "role": "assistant", "model": of("model"),
            "content": std::mem::take(&mut self.out), "stop_reason": stop, "stop_sequence": of("stop_sequence"), "usage": usage})
    }

    fn add_usage(&mut self, usage: Option<&Value>) {
        for (key, value) in usage.and_then(Value::as_object).into_iter().flatten() {
            match value {
                Value::Number(_) => {
                    let sum = self.usage.entry(key.clone()).or_default();
                    *sum = sum.wrapping_add(number(value));
                }
                Value::String(tier) if key == "service_tier" => self.tier = tier.clone(),
                Value::Object(counts) if key == "server_tool_use" => {
                    for (name, count) in counts {
                        let sum = self.server.entry(name.clone()).or_default();
                        *sum = sum.wrapping_add(number(count));
                    }
                }
                _ => {}
            }
        }
    }

    /// Runs one call of a tool of intact's.
    async fn run(&mut self, name: &str, input: &Value) -> Ran {
        let input = Value::Object(object(input));
        match &self.handled[name] {
            Handler::Mcp { server, remote } => {
                let id = new_id("mcptoolu_");
                let (server, remote) = (server.clone(), remote.clone());
                let answered = match self.clients.get_mut(&server) {
                    Some(client) => tokio::time::timeout(Duration::from_secs(60), client.call(&remote, &input))
                        .await
                        .unwrap_or_else(|_| Err(intact_core::net::DEADLINE.to_owned())),
                    None => Err("no MCP server".to_owned()),
                };
                let (text, is_error) = answered.unwrap_or_else(|e| (format!("Error: {e}"), true));
                let call = json!({"type": "mcp_tool_use", "id": id, "name": remote, "server_name": server, "input": input});
                let result = json!({"type": "mcp_tool_result", "tool_use_id": id, "is_error": is_error,
                    "content": [{"type": "text", "text": text}]});
                Ran { id, call, result, text, is_error }
            }
            Handler::Search => {
                let id = new_id("srvtoolu_");
                let call = json!({"type": "server_tool_use", "id": id, "name": self.search_name, "input": input});
                let (result, text, is_error) = self.run_search(&id, &input);
                Ran { id, call, result, text, is_error }
            }
            Handler::Fetch => {
                let id = new_id("srvtoolu_");
                let call = json!({"type": "server_tool_use", "id": id, "name": self.fetch_name, "input": input});
                let (result, text, is_error) = self.run_fetch(&id, &input).await;
                Ran { id, call, result, text, is_error }
            }
        }
    }

    fn run_search(&mut self, id: &str, input: &Value) -> (Value, String, bool) {
        let limit = usize::try_from(number(&input["limit"])).ok().filter(|&n| n > 0).unwrap_or(DEFAULT_HITS as usize);
        let items: Vec<_> = self.order.iter().map(|n| searchable_of(&self.deferred[n])).collect();
        let search = if self.regex { regex_search } else { bm25_search };
        let hits = match search(&items, str(input, self.search_key), limit) {
            Ok(hits) => hits,
            Err(err) => {
                let content = json!({"type": "tool_search_tool_result_error", "error_code": "invalid_tool_input", "error_message": err});
                let result = json!({"type": "tool_search_tool_result", "tool_use_id": id, "content": content});
                return (result, format!("Error: {err}"), true);
            }
        };
        let references: Vec<Value> = hits.iter().map(|n| json!({"type": "tool_reference", "tool_name": n})).collect();
        let text = found_text(&hits);
        self.loaded.extend(hits);
        let content = json!({"type": "tool_search_tool_search_result", "tool_references": references});
        (json!({"type": "tool_search_tool_result", "tool_use_id": id, "content": content}), text, false)
    }

    async fn run_fetch(&mut self, id: &str, input: &Value) -> (Value, String, bool) {
        *self.server.entry("web_fetch_requests".to_owned()).or_default() += 1;
        let fail = |code: &str| {
            let content = json!({"type": "web_fetch_tool_result_error", "error_code": code});
            (json!({"type": "web_fetch_tool_result", "tool_use_id": id, "content": content}), format!("Error: {code}"), true)
        };
        let url = str(input, "url").trim();
        self.fetch_uses += 1;
        if self.fetch_config.max_uses > 0 && self.fetch_uses > self.fetch_config.max_uses {
            return fail("max_uses_exceeded");
        }
        if url.is_empty() {
            return fail("invalid_tool_input");
        }
        if !self.urls.contains(trim_url(url)) {
            return fail("url_not_in_prior_context");
        }
        let page = tokio::time::timeout(Duration::from_secs(30), fetch(url, &self.fetch_config)).await;
        let page = match page.unwrap_or(Err("unavailable")) {
            Ok(page) => page,
            Err(code) => return fail(code),
        };
        self.urls.insert(trim_url(&page.url).to_owned());
        let mut document = json!({"type": "document", "source": {"type": "text", "media_type": "text/plain", "data": page.text}});
        if !page.title.is_empty() {
            document["title"] = page.title.clone().into();
        }
        let content = json!({"type": "web_fetch_result", "url": page.url, "content": document, "retrieved_at": util::rfc3339(page.at)});
        (json!({"type": "web_fetch_tool_result", "tool_use_id": id, "content": content}), page.model_text(), false)
    }

    // ---- history

    fn harvest(&mut self, text: &str) {
        static URL: LazyLock<regex::Regex> =
            LazyLock::new(|| regex::Regex::new(r#"https?://[^\t\n\x0c\r <>"'\x60)\]]+"#).expect("a valid expression"));
        self.urls.extend(URL.find_iter(text).map(|u| trim_url(u.as_str()).to_owned()));
    }

    /// Rewrites the history the client sends back into plain tool calls. A turn that intact answered carries the
    /// call and its result in one assistant message, as blocks no other model reads; each pair becomes a call and a
    /// result in turn, which every provider takes. It also learns from the history what the tools need: the URLs a
    /// fetch may use, and the tools a search already found.
    fn normalize(&mut self, messages: Vec<Value>) -> Value {
        let mut out = Vec::new();
        for message in messages {
            let message = if message.is_object() { message } else { Value::Null };
            let Some(blocks) = message["content"].as_array() else {
                if str(&message, "role") == "user" {
                    self.harvest(str(&message, "content"));
                }
                out.push(message);
                continue;
            };
            if str(&message, "role") != "assistant" {
                let content = self.user_blocks(blocks);
                out.push(json!({"role": message["role"], "content": content}));
                continue;
            }
            let mut current: Vec<Value> = Vec::new();
            fn flush(current: &mut Vec<Value>, out: &mut Vec<Value>) {
                if !current.is_empty() {
                    out.push(json!({"role": "assistant", "content": std::mem::take(current)}));
                }
            }
            let call = |block: &Value, name: &Value| json!({"type": "tool_use", "id": block["id"], "name": name, "input": block["input"]});
            for block in blocks {
                match kind(block) {
                    "server_tool_use" if self.handled.contains_key(str(block, "name")) => {
                        current.push(call(block, &block["name"]));
                        continue;
                    }
                    "web_search_tool_result" => self.harvest_search(block),
                    "mcp_tool_use" => {
                        let name = str(block, "name");
                        let seen = self.mcp_names.get(&(str(block, "server_name").to_owned(), name.to_owned()));
                        current.push(call(block, &seen.map_or(name, String::as_str).into()));
                        continue;
                    }
                    of @ ("mcp_tool_result" | "tool_search_tool_result" | "web_fetch_tool_result") => {
                        flush(&mut current, &mut out);
                        let content = self.result_text(of, block);
                        let mut result = json!({"type": "tool_result", "tool_use_id": block["tool_use_id"], "content": content});
                        if is_true(&block["is_error"]) || kind(&block["content"]).ends_with("_error") {
                            result["is_error"] = true.into();
                        }
                        out.push(json!({"role": "user", "content": [result]}));
                        continue;
                    }
                    _ => {}
                }
                current.push(block.clone());
            }
            flush(&mut current, &mut out);
        }
        merge_users(out)
    }

    /// Reads a user turn: the URLs in it may be fetched, and a tool result that names tools (a client-side search)
    /// loads them.
    fn user_blocks(&mut self, blocks: &[Value]) -> Vec<Value> {
        let mut out = Vec::with_capacity(blocks.len());
        for block in blocks {
            let mut block = block.clone();
            match kind(&block) {
                "text" => self.harvest(str(&block, "text")),
                "tool_result" => {
                    self.harvest(&text_of(&block["content"]));
                    if list(&block["content"]).iter().any(|c| kind(c) == "tool_reference") {
                        let expanded = self.expand_references(list(&block["content"]));
                        block["content"] = expanded.into();
                    }
                }
                _ => {}
            }
            out.push(block);
        }
        out
    }

    /// Turns the tool_reference blocks of a client's search result into text, which a provider reads, and loads the
    /// tools they name.
    fn expand_references(&mut self, content: &[Value]) -> Vec<Value> {
        content
            .iter()
            .map(|c| {
                if kind(c) != "tool_reference" {
                    return c.clone();
                }
                let name = str(c, "tool_name");
                self.load(name);
                json!({"type": "text", "text": format!("Loaded tool: {name}")})
            })
            .collect()
    }

    fn load(&mut self, name: &str) {
        if self.deferred.contains_key(name) {
            self.loaded.insert(name.to_owned());
        }
    }

    /// What the model is told a result of intact's said, and records what it found: the tools a search returned, the
    /// URL a fetch read.
    fn result_text(&mut self, of: &str, block: &Value) -> String {
        let content = &block["content"];
        match of {
            "mcp_tool_result" => text_of(content),
            "tool_search_tool_result" => {
                if kind(content).ends_with("_error") {
                    return format!("Error: {}", str(content, "error_message"));
                }
                let names: Vec<String> = list(&content["tool_references"]).iter().map(|r| str(r, "tool_name").to_owned()).collect();
                for name in &names {
                    self.load(name);
                }
                found_text(&names)
            }
            _ => {
                if kind(content).ends_with("_error") {
                    return format!("Error: {}", str(content, "error_code"));
                }
                let url = str(content, "url");
                self.urls.insert(trim_url(url).to_owned());
                let document = &content["content"];
                let page = Fetched {
                    url: url.to_owned(),
                    title: str(document, "title").to_owned(),
                    text: str(&document["source"], "data").to_owned(),
                    at: jiff::Timestamp::UNIX_EPOCH,
                };
                page.model_text()
            }
        }
    }
}

/// One call of a tool of intact's: the two blocks the client is shown, and what the model is given back.
struct Ran {
    id: String,
    call: Value,
    result: Value,
    text: String,
    is_error: bool,
}

fn found_text(names: &[String]) -> String {
    if names.is_empty() {
        return "No tools matched.".to_owned();
    }
    format!("Found tools: {}. They can be called now.", names.join(", "))
}

fn trim_url(url: &str) -> &str {
    url.trim_end_matches(['.', ',', ';', ':', '!', '?'])
}

/// A content as blocks; `None` where Go has a nil slice.
fn as_blocks(content: &Value) -> Option<Vec<Value>> {
    match content {
        Value::String(text) => Some(vec![json!({"type": "text", "text": text})]),
        Value::Array(all) => Some(all.clone()),
        _ => None,
    }
}

/// Joins user turns that follow each other, which splitting an assistant turn can leave, so that no provider sees
/// two in a row. No message at all is null, as Go writes it.
fn merge_users(messages: Vec<Value>) -> Value {
    let mut out: Vec<Value> = Vec::new();
    for message in messages {
        if let Some(last) = out.last_mut()
            && str(last, "role") == "user"
            && str(&message, "role") == "user"
        {
            let (first, more) = (as_blocks(&last["content"]), as_blocks(&message["content"]).unwrap_or_default());
            last["content"] = match first {
                Some(mut all) => {
                    all.extend(more);
                    all.into()
                }
                None if more.is_empty() => Value::Null,
                None => more.into(),
            };
            continue;
        }
        out.push(message);
    }
    if out.is_empty() { Value::Null } else { out.into() }
}

#[cfg(test)]
mod tests;
