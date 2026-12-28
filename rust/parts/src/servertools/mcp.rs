use std::time::Duration;

use base64::Engine;
use hyper::Method;
use intact_core::gojson;
use intact_core::net::{Answer, Call, Client};
use serde_json::{Value, json};

use super::fetch::public_only;
use super::json::{is_true, list, number};
use crate::first_object;

/// A client of one Model Context Protocol server over Streamable HTTP. It speaks the tools part of the protocol
/// only: Anthropic's connector takes no more. A server that answers with a plain JSON body or with an event stream
/// are both read.
pub struct Mcp {
    url: String,
    token: String,
    client: Client,
    session: String,
    version: String,
    next: i64,
}

/// A tool an MCP server offers.
#[derive(Clone, Debug)]
pub struct McpTool {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}

const PROTOCOL: &str = "2025-06-18";
const MAX_MESSAGE: usize = 32 << 20;

impl Mcp {
    /// Opens a session with the server at url. A token, when set, is sent as a bearer token.
    pub async fn connect(url: &str, token: &str) -> Result<Mcp, String> {
        let client = Client::new(Some(public_only))?;
        let mut c = Mcp { url: url.to_owned(), token: token.to_owned(), client, session: String::new(), version: String::new(), next: 0 };
        let params = json!({"protocolVersion": PROTOCOL, "capabilities": {}, "clientInfo": {"name": "intact", "version": "1"}});
        let result = c.rpc("initialize", Some(params), true).await?;
        let version = result["protocolVersion"].as_str().unwrap_or("");
        c.version = if version.is_empty() { PROTOCOL } else { version }.to_owned();
        c.rpc("notifications/initialized", None, false).await?;
        Ok(c)
    }

    /// Every tool of the server, following its paging.
    pub async fn list_tools(&mut self) -> Result<Vec<McpTool>, String> {
        let mut out = Vec::new();
        let mut cursor = String::new();
        for _ in 0..20 {
            let params = if cursor.is_empty() { json!({}) } else { json!({"cursor": cursor}) };
            let result = self.rpc("tools/list", Some(params), true).await?;
            for tool in list(&result["tools"]) {
                let name = tool["name"].as_str().unwrap_or("");
                if name.is_empty() {
                    continue;
                }
                let schema = &tool["inputSchema"];
                let input_schema = if schema.is_object() { schema.clone() } else { json!({"type": "object", "properties": {}}) };
                let description = tool["description"].as_str().unwrap_or("").to_owned();
                out.push(McpTool { name: name.to_owned(), description, input_schema });
            }
            cursor = result["nextCursor"].as_str().unwrap_or("").to_owned();
            if cursor.is_empty() {
                break;
            }
        }
        Ok(out)
    }

    /// Runs a tool and returns what it answered as text, and whether the tool reported an error. An error of the
    /// protocol or the transport is returned as an error.
    pub async fn call(&mut self, name: &str, arguments: &Value) -> Result<(String, bool), String> {
        let arguments = if arguments.is_null() { json!({}) } else { arguments.clone() };
        let result = self.rpc("tools/call", Some(json!({"name": name, "arguments": arguments})), true).await?;
        let mut parts = Vec::new();
        for item in list(&result["content"]) {
            let text = |v: &Value| v.as_str().unwrap_or("").to_owned();
            match item["type"].as_str().unwrap_or("") {
                "text" => parts.push(text(&item["text"])),
                kind @ ("image" | "audio") => parts.push(format!("[{kind} omitted]")),
                "resource" => {
                    let inner = text(&item["resource"]["text"]);
                    if !inner.is_empty() {
                        parts.push(inner);
                    }
                }
                "resource_link" => parts.push(text(&item["uri"])),
                _ => {}
            }
        }
        Ok((parts.join("\n"), is_true(&result["isError"])))
    }

    /// Sends one JSON-RPC message. A notification (want_result false) expects no answer; a request reads the answer
    /// with its id from the body or the stream.
    async fn rpc(&mut self, method: &str, params: Option<Value>, want_result: bool) -> Result<Value, String> {
        let mut message = json!({"jsonrpc": "2.0", "method": method});
        let mut id = 0;
        if want_result {
            self.next += 1;
            id = self.next;
            message["id"] = id.into();
        }
        if let Some(params) = params {
            message["params"] = params;
        }
        let mut call = Call::new(Method::POST, self.url.as_str())
            .header("Content-Type", "application/json")
            .header("Accept", "application/json, text/event-stream")
            .body(gojson::marshal(&message))
            .within(Duration::from_secs(60));
        // Go sends the user of the URL as Basic credentials.
        if let Ok(url) = url::Url::parse(&self.url)
            && (!url.username().is_empty() || url.password().is_some())
        {
            let pair = format!("{}:{}", url.username(), url.password().unwrap_or(""));
            call = call.header("Authorization", &format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(pair)));
        }
        if !self.token.is_empty() {
            call = call.bearer(&self.token);
        }
        if !self.session.is_empty() {
            call = call.header("Mcp-Session-Id", &self.session);
        }
        if !self.version.is_empty() {
            call = call.header("MCP-Protocol-Version", &self.version);
        }
        let mut answer = self.client.send(call).await?;
        let session = answer.header("Mcp-Session-Id");
        if !session.is_empty() {
            self.session = session;
        }
        if answer.status / 100 != 2 {
            let (detail, _) = answer.read_some(300).await;
            return Err(format!("MCP server answered {}: {}", answer.status, String::from_utf8_lossy(&detail).trim()));
        }
        if !want_result {
            let _ = answer.read_some(1 << 20).await;
            return Ok(Value::Null);
        }
        if answer.header("Content-Type").contains("event-stream") {
            return read_rpc_stream(&mut answer, id).await;
        }
        let raw = answer.read(MAX_MESSAGE).await?;
        rpc_result(&raw, id).unwrap_or_else(|| Err("not the answer".to_owned()))
    }
}

/// The data lines of the event that is being read.
#[derive(Default)]
struct Event(Vec<u8>, bool);

impl Event {
    /// Takes one line; a result when the line ends the event that answers request id.
    fn line(&mut self, line: &[u8], id: i64) -> Option<Result<Value, String>> {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.is_empty() {
            return self.flush(id);
        }
        if let Some(data) = line.strip_prefix(b"data:") {
            if std::mem::replace(&mut self.1, true) {
                self.0.push(b'\n');
            }
            self.0.extend_from_slice(data.strip_prefix(b" ").unwrap_or(data));
        }
        None
    }

    fn flush(&mut self, id: i64) -> Option<Result<Value, String>> {
        if !std::mem::take(&mut self.1) {
            return None;
        }
        rpc_result(&std::mem::take(&mut self.0), id)
    }
}

/// Reads server-sent events until the answer to request id.
async fn read_rpc_stream(answer: &mut Answer, id: i64) -> Result<Value, String> {
    let mut event = Event::default();
    let mut pending: Vec<u8> = Vec::new();
    let ended = loop {
        let chunk = match answer.chunk().await {
            Ok(Some(chunk)) => chunk,
            Ok(None) => break None,
            Err(err) => break Some(err),
        };
        let mut from = 0;
        let mut search = pending.len();
        pending.extend_from_slice(&chunk);
        while let Some(end) = pending[search..].iter().position(|&c| c == b'\n').map(|n| search + n) {
            if let Some(result) = event.line(&pending[from..end], id) {
                return result;
            }
            from = end + 1;
            search = from;
        }
        pending.drain(..from);
        if pending.len() >= MAX_MESSAGE {
            break Some("bufio.Scanner: token too long".to_owned());
        }
    };
    if !pending.is_empty()
        && pending.len() < MAX_MESSAGE
        && let Some(result) = event.line(&pending, id)
    {
        return result;
    }
    if let Some(result) = event.flush(id) {
        return result;
    }
    Err(ended.unwrap_or_else(|| "MCP server closed the stream without an answer".to_owned()))
}

/// Reads a JSON-RPC response for request id. `None` for a message that is not that response (a notification, or
/// the answer to another request).
fn rpc_result(raw: &[u8], id: i64) -> Option<Result<Value, String>> {
    let mut m = match first_object(raw) {
        Ok(m) => m,
        Err(err) => return Some(Err(format!("MCP server sent a body that is not JSON: {err}"))),
    };
    if m.get("id").is_none_or(|v| v.is_null() || number(v) != id) {
        return None;
    }
    if let Some(error) = m.get("error").filter(|e| e.is_object()) {
        return Some(Err(format!("MCP error {}: {}", number(&error["code"]), error["message"].as_str().unwrap_or(""))));
    }
    Some(Ok(m.remove("result").unwrap_or(Value::Null)))
}
