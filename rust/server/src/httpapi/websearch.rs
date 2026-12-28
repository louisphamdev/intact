//! The hosted search and the server tools of Anthropic, for the other providers.

use std::sync::{Arc, OnceLock};

use bytes::Bytes;
use hyper::header::CONTENT_LENGTH;
use serde_json::Value;

use super::Api;
use super::ctx::Ctx;
use super::http::{Req, Writer};
use intact_contract::Capture;
use intact_core::gojson;
use intact_parts::servertools::{Plan, Step, message_sse};
use intact_parts::websearch::{self, Config, PROVIDERS, Searcher};
use intact_store::Connection;
use intact_translate::{WebResult, WebSearch};

/// The search service of the environment, built on its first use, or why there is none. Only a service with its own
/// settings is used: intact does not search through a provider account.
#[derive(Default)]
pub struct WebState(OnceLock<Result<Box<dyn Searcher>, String>>);

impl WebState {
    fn searcher(&self) -> Result<&dyn Searcher, &str> {
        self.0.get_or_init(|| build(websearch::from_env())).as_deref().map_err(String::as_str)
    }
}

fn build(config: Option<Config>) -> Result<Box<dyn Searcher>, String> {
    websearch::new(config.ok_or_else(|| {
        format!(
            "web search is not set up on this intact: set INTACT_SEARCH_PROVIDER (one of {}) and INTACT_SEARCH_KEY",
            PROVIDERS.join(", ")
        )
    })?)
}

impl Api {
    /// Answers a request that declares Anthropic's hosted search, for a provider that has none: intact runs the
    /// search and writes its results into the request. The search goes with the answer too. A request that cannot be
    /// rewritten comes back as it was, without a search.
    pub async fn hosted_search(&self, ctx: &Ctx, body: Bytes) -> (Bytes, Option<WebSearch>) {
        let query = websearch::query(&body);
        let found = match self.web.searcher() {
            _ if query.is_empty() => Err("the request names nothing to search for".to_owned()),
            Err(why) => Err(why.to_owned()),
            Ok(searcher) => ctx.run(searcher.search(&query, 0)).await,
        };
        let (results, failure) = found.map_or_else(|failure| (Vec::new(), failure), |results| (results, String::new()));
        let Ok(rewritten) = websearch::rewrite(&body, &query, &results, &failure) else { return (body, None) };
        let results = results.into_iter().map(|r| WebResult { title: r.title, url: r.url, snippet: r.snippet, age: r.age }).collect();
        (rewritten.into(), Some(WebSearch { query, results, failure }))
    }

    /// Answers a Messages request that declares tools which Anthropic runs on its own servers (the MCP connector, tool
    /// search, web fetch), for another provider. intact calls the model without a stream, runs the calls of the model
    /// to those tools and calls it again with the results, until the model answers or asks for a tool of the client.
    #[expect(clippy::too_many_arguments)]
    pub async fn server_tools(
        self: &Arc<Self>,
        w: &mut Writer,
        r: &Req,
        body: Bytes,
        targets: Vec<Connection>,
        start: usize,
        search: Option<Arc<WebSearch>>,
        mut capture: Option<Capture>,
    ) {
        let prepared = r.ctx.run(async { Plan::prepare(&body).await.map_err(|err| err.message) }).await;
        let mut plan = match prepared {
            Ok(plan) => plan,
            Err(message) => return w.error(400, &message).await,
        };
        if let Some(search) = search {
            // The search ran before the first call: its blocks open the answer, and its results stay in the request.
            let (call, result) = search.blocks();
            plan.preface(call, result, search.requests());
        }
        let mut request = plan.request();
        loop {
            let mut answer = Writer::memory();
            self.failover(&mut answer, r, request.into(), targets.clone(), start, capture.take()).await;
            if answer.status() != 200 {
                return send_on(w, &answer).await;
            }
            match r.ctx.run(plan.advance(answer.body())).await {
                Err(message) => return w.error(502, &message).await,
                Ok(Step::Next(next)) => request = next,
                Ok(Step::Final(message)) => {
                    if let Some(model) = answer.headers.get("x-intact-model") {
                        w.headers.insert("x-intact-model", model.clone());
                    }
                    return write_final(w, &message, plan.stream).await;
                }
            }
        }
    }
}

async fn write_final(w: &mut Writer, message: &Value, stream: bool) {
    if stream {
        w.set("Content-Type", "text/event-stream");
        w.set("Cache-Control", "no-cache");
        let _ = w.write(&message_sse(message)).await;
    } else {
        w.set("Content-Type", "application/json");
        let _ = w.write(&gojson::marshal(message)).await;
    }
}

/// Sends a recorded answer on as it came.
async fn send_on(w: &mut Writer, answer: &Writer) {
    for name in answer.headers.keys().filter(|name| *name != CONTENT_LENGTH) {
        w.headers.remove(name);
        for value in answer.headers.get_all(name) {
            w.headers.append(name, value.clone());
        }
    }
    w.write_header(answer.status());
    let _ = w.write(answer.body()).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::httpapi::oauth::tests::api;
    use serde_json::json;

    fn with(provider: &str) -> Option<Config> {
        Some(Config { provider: provider.into(), key: "k".into(), ..Config::default() })
    }

    /// An Antigravity account is no search service, and neither the setting nor the reason names it.
    #[test]
    fn only_a_search_service_with_its_own_settings_searches() {
        assert!(build(with("tavily")).is_ok());
        let why = build(None).err().unwrap();
        assert!(
            why.contains("INTACT_SEARCH_PROVIDER") && why.contains("INTACT_SEARCH_KEY") && !why.to_lowercase().contains("antigravity"),
            "{why}"
        );
        assert!(build(with("antigravity")).err().unwrap().contains(r#"unknown search provider "antigravity""#));
    }

    #[tokio::test]
    async fn a_search_that_fails_goes_to_the_model_as_a_failure() {
        let api = api(&[]).await;
        api.web.0.set(build(with("nothing"))).ok().unwrap();
        let ask = |said: &str| {
            let tool = json!({"type": "web_search_20250305", "name": "web_search"});
            gojson::marshal(&json!({"model": "m", "messages": [{"role": "user", "content": said}], "tools": [tool]}))
        };
        for (said, reason) in [("news", "unknown search provider"), ("", "the request names nothing to search for")] {
            let (body, search) = api.hosted_search(&Ctx::default(), ask(said).into()).await;
            let search = search.unwrap();
            assert!(search.query == said && search.results.is_empty() && search.failure.contains(reason), "{}", search.failure);
            let body = String::from_utf8(body.to_vec()).unwrap();
            assert!(!body.contains("web_search_20250305") && body.contains(reason), "{body}");
        }
        let (body, search) = api.hosted_search(&Ctx::default(), Bytes::from_static(b"no json")).await;
        assert!(body == "no json" && search.is_none());
    }
}
