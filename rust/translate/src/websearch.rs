//! The web search that intact ran for a caller.

use serde_json::{Value, json};

use crate::common::new_id;

/// A search intact ran because the caller asked its model for one: Claude Code's WebSearch tool declares Anthropic's
/// hosted tool, and a provider that is not Anthropic has none. The answer carries what Anthropic's servers would have
/// put in it, so the client reads the sources from where it expects them.
#[derive(Clone, Debug, Default)]
pub struct WebSearch {
    pub query: String,
    pub results: Vec<WebResult>,
    /// Why the search did not run. The client is then told that it is unavailable.
    pub failure: String,
}

/// One page the search found.
#[derive(Clone, Debug, Default)]
pub struct WebResult {
    pub title: String,
    pub url: String,
    pub snippet: String,
    pub age: String,
}

impl WebSearch {
    /// The two blocks that open the answer: the model's call of the hosted tool, and its result.
    pub fn blocks(&self) -> (Value, Value) {
        let id = new_id("srvtoolu_");
        let call = json!({"type": "server_tool_use", "id": id, "name": "web_search", "input": {"query": self.query}});
        let content = if self.failure.is_empty() {
            let result = |r: &WebResult| {
                let age = Some(&r.age).filter(|age| !age.is_empty());
                json!({"type": "web_search_result", "url": r.url, "title": r.title, "encrypted_content": r.snippet, "page_age": age})
            };
            self.results.iter().map(result).collect()
        } else {
            json!({"type": "web_search_tool_result_error", "error_code": "unavailable"})
        };
        (call, json!({"type": "web_search_tool_result", "tool_use_id": id, "content": content}))
    }

    /// How many searches the answer reports in its usage.
    pub fn requests(&self) -> i64 {
        i64::from(self.failure.is_empty())
    }
}

/// Adds the count of the searches to a usage object.
pub(crate) fn with_search_usage(mut usage: Value, search: Option<&WebSearch>) -> Value {
    if let Some(search) = search {
        usage["server_tool_use"] = json!({"web_search_requests": search.requests()});
    }
    usage
}
