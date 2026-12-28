use serde_json::{Value, json};

use super::*;
use crate::servertools::fetch::ALLOW_LOCAL;
use crate::servertools::message_sse;
use crate::test_server::{Server, serve};

/// A server of the tools part of MCP. sse answers in an event stream.
async fn mcp_server(sse: bool) -> Server {
    ALLOW_LOCAL.set(true);
    serve(move |request| {
        if request.header("authorization") != "Bearer tok" {
            return (401, vec![], "no\n".into());
        }
        let message: Value = serde_json::from_slice(&request.body).unwrap();
        if message["id"].is_null() {
            return (202, vec![], String::new());
        }
        let mut headers = vec![];
        let result = match message["method"].as_str().unwrap() {
            "initialize" => {
                headers.push(("Mcp-Session-Id", "s1".to_owned()));
                json!({"protocolVersion": "2025-06-18", "capabilities": {}})
            }
            "tools/list" if request.header("mcp-session-id") != "s1" => return (400, vec![], "no session".into()),
            "tools/list" => json!({"tools": [
                {"name": "echo", "description": "Echo text", "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}}},
                {"name": "boom", "description": "Always fails", "inputSchema": {"type": "object"}}]}),
            _ if message["params"]["name"] == "boom" => json!({"isError": true, "content": [{"type": "text", "text": "it broke"}]}),
            _ => {
                let text = message["params"]["arguments"]["text"].as_str().unwrap_or("");
                json!({"content": [{"type": "text", "text": format!("echo: {text}")}]})
            }
        };
        let body = json!({"jsonrpc": "2.0", "id": message["id"], "result": result}).to_string();
        if sse {
            headers.push(("Content-Type", "text/event-stream".to_owned()));
            let note = r#"{"jsonrpc":"2.0","method":"notifications/progress"}"#;
            return (200, headers, format!("event: message\ndata: {note}\n\nevent: message\ndata: {body}\r\n\r\n"));
        }
        headers.push(("Content-Type", "application/json".to_owned()));
        (200, headers, body)
    })
    .await
}

async fn page_server() -> Server {
    ALLOW_LOCAL.set(true);
    serve(|_| {
        let page = "<html><head><title>Page</title></head><body><p>fetched page body</p></body></html>";
        (200, vec![("Content-Type", "text/html".to_owned())], page.to_owned())
    })
    .await
}

fn scenario(mcp: &str, page: &str) -> Value {
    json!({
        "model": "m", "max_tokens": 100, "stream": true,
        "mcp_servers": [{"type": "url", "url": mcp, "name": "demo", "authorization_token": "tok"}],
        "tools": [
            {"type": "mcp_toolset", "mcp_server_name": "demo", "default_config": {"defer_loading": true},
                "configs": {"echo": {"defer_loading": false}}},
            {"type": "tool_search_tool_regex_20251119", "name": "tool_search_tool_regex"},
            {"type": "web_fetch_20250910", "name": "web_fetch", "max_uses": 5},
            {"name": "Read", "description": "read a file", "input_schema": {"type": "object"}}],
        "messages": [{"role": "user", "content": format!("read {page} please")}],
    })
}

async fn plan(body: &Value) -> Plan {
    Plan::prepare(&serde_json::to_vec(body).unwrap()).await.unwrap()
}

fn answer(stop: &str, content: Value) -> Vec<u8> {
    let message = json!({"id": "msg_1", "type": "message", "role": "assistant", "model": "m", "content": content,
        "stop_reason": stop, "stop_sequence": null, "usage": {"input_tokens": 10, "output_tokens": 5}});
    serde_json::to_vec(&message).unwrap()
}

fn tool_use(id: &str, name: &str, input: Value) -> Value {
    json!({"type": "tool_use", "id": id, "name": name, "input": input})
}

async fn next(p: &mut Plan, id: &str, name: &str, input: Value) -> Value {
    match p.advance(&answer("tool_use", json!([tool_use(id, name, input)]))).await.unwrap() {
        Step::Next(request) => serde_json::from_slice(&request).unwrap(),
        Step::Final(message) => panic!("final: {message}"),
    }
}

async fn last(p: &mut Plan, stop: &str, content: Value) -> Value {
    match p.advance(&answer(stop, content)).await.unwrap() {
        Step::Final(message) => message,
        Step::Next(request) => panic!("next: {}", String::from_utf8_lossy(&request)),
    }
}

fn request(p: &Plan) -> Value {
    serde_json::from_slice(&p.request()).unwrap()
}

fn names(request: &Value) -> Vec<&str> {
    list(&request["tools"]).iter().map(|t| t["name"].as_str().unwrap()).collect()
}

fn types(blocks: &Value) -> String {
    let blocks = as_blocks(blocks).unwrap();
    blocks.iter().map(|b| b["type"].as_str().unwrap()).collect::<Vec<_>>().join(",")
}

fn last_result(request: &Value) -> Value {
    request["messages"].as_array().unwrap().last().unwrap()["content"][0].clone()
}

#[tokio::test(flavor = "current_thread")]
async fn the_server_tools_run_until_the_model_answers() {
    let (mcp, page) = (mcp_server(false).await, page_server().await);
    let body = scenario(&mcp.url, &page.url);
    assert!(wants(&serde_json::to_vec(&body).unwrap()) && !wants(br#"{"tools":[{"name":"x","input_schema":{}}]}"#));
    let mut p = plan(&body).await;
    assert!(p.stream, "the client's stream flag was lost");
    let first = request(&p);
    assert!(first["stream"] == false && first["mcp_servers"].is_null(), "{first}");
    assert_eq!(names(&first), ["Read", "echo", "web_fetch", "tool_search_tool_regex"]);
    assert!(list(&first["tools"]).iter().all(|t| t["type"].is_null() && !t["input_schema"].is_null()));
    assert!(first["tools"][3]["description"].as_str().unwrap().contains("boom"));

    let calls = json!([{"type": "text", "text": "calling"}, tool_use("toolu_a", "echo", json!({"text": "hi"}))]);
    let Step::Next(folded) = p.advance(&answer("tool_use", calls)).await.unwrap() else { panic!("no next request") };
    let folded: Value = serde_json::from_slice(&folded).unwrap();
    assert_eq!(folded["messages"].as_array().unwrap().len(), 3);
    assert_eq!(last_result(&folded)["content"], "echo: hi");
    assert_ne!(folded["messages"][1]["content"][1]["id"], "toolu_a", "the call keeps the id that the client sees");

    let searched = next(&mut p, "toolu_b", "tool_search_tool_regex", json!({"pattern": "BOOM"})).await;
    assert!(names(&searched).contains(&"boom"));
    let unseen = next(&mut p, "toolu_c", "web_fetch", json!({"url": "https://unseen.example/x"})).await;
    assert_eq!(last_result(&unseen)["content"], "Error: url_not_in_prior_context");
    assert_eq!(last_result(&unseen)["is_error"], true);
    let fetched = next(&mut p, "toolu_d", "web_fetch", json!({"url": page.url})).await;
    assert!(last_result(&fetched)["content"].as_str().unwrap().contains("fetched page body"));

    let done = last(&mut p, "end_turn", json!([{"type": "text", "text": "done"}])).await;
    assert_eq!(
        types(&done["content"]),
        "text,mcp_tool_use,mcp_tool_result,server_tool_use,tool_search_tool_result,\
         server_tool_use,web_fetch_tool_result,server_tool_use,web_fetch_tool_result,text"
    );
    assert_eq!(done["stop_reason"], "end_turn");
    let usage = &done["usage"];
    assert_eq!((&usage["input_tokens"], &usage["output_tokens"]), (&json!(50), &json!(25)));
    assert_eq!(usage["server_tool_use"]["web_fetch_requests"], 2);
    let blocks = &done["content"];
    assert!(
        blocks[1]["name"] == "echo" && blocks[1]["server_name"] == "demo" && blocks[1]["id"].as_str().unwrap().starts_with("mcptoolu_")
    );
    assert_eq!(blocks[2]["tool_use_id"], blocks[1]["id"]);
    assert_eq!(blocks[4]["content"]["tool_references"][0]["tool_name"], "boom");
    assert_eq!(blocks[8]["content"]["content"]["source"]["media_type"], "text/plain");

    let stream = String::from_utf8(message_sse(&done)).unwrap();
    assert!(stream.starts_with("event: message_start\n") && stream.ends_with("event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"));
    assert_eq!(stream.matches("event: content_block_start").count(), blocks.as_array().unwrap().len());
}

#[tokio::test(flavor = "current_thread")]
async fn a_client_call_ends_the_turns_and_so_does_the_limit() {
    let mcp = mcp_server(true).await;
    let body = scenario(&mcp.url, "https://example.com");
    let mut p = plan(&body).await;
    let mixed = json!([tool_use("toolu_a", "echo", json!({"text": "x"})), tool_use("toolu_r", "Read", json!({"path": "/a"}))]);
    let done = last(&mut p, "tool_use", mixed).await;
    assert_eq!(types(&done["content"]), "mcp_tool_use,mcp_tool_result,tool_use");
    assert_eq!(done["content"][1]["content"][0]["text"], "echo: x");
    assert!(done["stop_reason"] == "tool_use" && done["content"][2]["id"] == "toolu_r");

    let mut p = plan(&body).await;
    for _ in 1..MAX_TURNS {
        next(&mut p, "t", "echo", json!({"text": "x"})).await;
    }
    let paused = last(&mut p, "tool_use", json!([tool_use("t", "boom", json!({}))])).await;
    assert_eq!(paused["stop_reason"], "pause_turn");
}

#[tokio::test(flavor = "current_thread")]
async fn a_server_that_cannot_be_used_and_a_name_that_is_taken() {
    let mcp = mcp_server(false).await;
    let mut body = scenario("http://127.0.0.1:1/mcp", "https://example.com");
    let error = Plan::prepare(&serde_json::to_vec(&body).unwrap()).await.err().unwrap();
    assert!(error.message.starts_with("cannot reach MCP server \"demo\": "), "{error}");
    body["mcp_servers"][0] = json!({"name": "demo", "url": mcp.url, "authorization_token": "wrong"});
    let error = Plan::prepare(&serde_json::to_vec(&body).unwrap()).await.err().unwrap();
    assert!(error.message.ends_with("MCP server answered 401: no"), "{error}");

    let mut body = scenario(&mcp.url, "https://example.com");
    body["tools"].as_array_mut().unwrap().push(json!({"name": "echo", "description": "mine", "input_schema": {"type": "object"}}));
    let request = request(&plan(&body).await);
    assert!(names(&request).contains(&"demo__echo") && names(&request).contains(&"echo"));

    ALLOW_LOCAL.set(false);
    let body = scenario(&mcp.url, "https://example.com");
    let error = Plan::prepare(&serde_json::to_vec(&body).unwrap()).await.err().unwrap();
    assert!(error.message.ends_with("the address 127.0.0.1 is not public"), "a request reached this machine: {error}");
}

#[tokio::test(flavor = "current_thread")]
async fn the_history_becomes_plain_calls_and_results() {
    let mcp = mcp_server(false).await;
    let mut body = scenario(&mcp.url, "https://example.com");
    body["messages"] = json!([
        {"role": "user", "content": "start"},
        {"role": "assistant", "content": [
            {"type": "text", "text": "searching"},
            {"type": "server_tool_use", "id": "srvtoolu_1", "name": "tool_search_tool_regex", "input": {"pattern": "boom"}},
            {"type": "tool_search_tool_result", "tool_use_id": "srvtoolu_1", "content": {"type": "tool_search_tool_search_result",
                "tool_references": [{"type": "tool_reference", "tool_name": "boom"}]}},
            {"type": "mcp_tool_use", "id": "mcptoolu_1", "name": "echo", "server_name": "demo", "input": {"text": "a"}},
            {"type": "mcp_tool_result", "tool_use_id": "mcptoolu_1", "is_error": false, "content": [{"type": "text", "text": "echo: a"}]},
            {"type": "server_tool_use", "id": "srvtoolu_2", "name": "web_fetch", "input": {"url": "https://seen.example/p"}},
            {"type": "web_fetch_tool_result", "tool_use_id": "srvtoolu_2",
                "content": {"type": "web_fetch_result", "url": "https://seen.example/p",
                "content": {"type": "document", "title": "Seen",
                    "source": {"type": "text", "media_type": "text/plain", "data": "page words"}}}},
            {"type": "text", "text": "now a client tool"},
            {"type": "tool_use", "id": "toolu_r", "name": "Read", "input": {"path": "/a"}}]},
        {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "toolu_r", "content": "file text"}]},
    ]);
    let p = plan(&body).await;
    let request = request(&p);
    let shape: Vec<String> =
        list(&request["messages"]).iter().map(|m| format!("{}:{}", m["role"].as_str().unwrap(), types(&m["content"]))).collect();
    assert_eq!(
        shape.join(" | "),
        "user:text | assistant:text,tool_use | user:tool_result | assistant:tool_use | user:tool_result | \
         assistant:tool_use | user:tool_result | assistant:text,tool_use | user:tool_result"
    );
    assert!(names(&request).contains(&"boom"), "a tool found in an earlier turn is offered again");
    assert_eq!(request["messages"][6]["content"][0]["content"], "Title: Seen\nURL: https://seen.example/p\n\npage words");
    assert_eq!(request["messages"][3]["content"][0]["name"], "echo");
    assert!(p.urls.contains("https://seen.example/p"));
}

#[tokio::test(flavor = "current_thread")]
async fn a_fetch_may_use_a_url_that_a_search_found() {
    let page = page_server().await;
    let mut body = json!({"model": "m", "max_tokens": 10, "tools": [{"type": "web_fetch_20250910", "name": "web_fetch"}],
        "messages": [{"role": "user", "content": "find and read the Go release notes"}]});
    let mut p = plan(&body).await;
    let input = json!({"url": page.url});
    assert_eq!(p.run("web_fetch", &input).await.text, "Error: url_not_in_prior_context");
    p.preface(
        json!({"type": "server_tool_use", "id": "s", "name": "web_search", "input": {"query": "q"}}),
        json!({"type": "web_search_tool_result", "tool_use_id": "s",
            "content": [{"type": "web_search_result", "url": page.url, "title": "T"}]}),
        1,
    );
    let ran = p.run("web_fetch", &input).await;
    assert!(!ran.is_error && ran.text.contains("fetched page body"), "{}", ran.text);
    let done = last(&mut p, "end_turn", json!([{"type": "text", "text": "ok"}])).await;
    assert_eq!(types(&done["content"]), "server_tool_use,web_search_tool_result,text");
    assert_eq!(done["usage"]["server_tool_use"]["web_search_requests"], 1);

    body["messages"] = json!([{"role": "user", "content": "go on"}, {"role": "assistant", "content": [
        {"type": "server_tool_use", "id": "s", "name": "web_search", "input": {"query": "q"}},
        {"type": "web_search_tool_result", "tool_use_id": "s",
            "content": [{"type": "web_search_result", "url": "https://found.example/x"}]},
        {"type": "text", "text": "I found a page"}]}, {"role": "user", "content": "read it"}]);
    assert!(plan(&body).await.urls.contains("https://found.example/x"));
}
