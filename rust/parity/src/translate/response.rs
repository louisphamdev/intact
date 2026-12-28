//! The functions that cmd/parity/translate_response.go calls too.

use std::sync::Arc;

use intact_core::gojson::text;
use intact_translate::{
    HubOptions, OpenAiCollector, Reply, ResponsesCollector, Stream, ToolKind, ToolMetas, ToolNames, WebResult, WebSearch,
    anthropic_error_type, anthropic_response_to_openai, anthropic_stream_to_openai, error, openai_response_to_anthropic,
    openai_response_to_responses, openai_stream_to_anthropic, openai_stream_to_responses, openai_to_responses, reply_for,
    responses_stream_to_openai, responses_to_openai_for, responses_tool_names, responses_tools,
};
use serde_json::{Value, json};

use super::{fixed, pieces, result, run};
use crate::Function;

pub const FUNCTIONS: &[Function] = &[
    ("translate.AnthropicErrorType", |a| anthropic_error_type(status(&a[0]), text(&a[1])).into()),
    ("translate.Error", |a| String::from_utf8_lossy(&error(status(&a[0]), body(&a[1]), text(&a[2]))).into()),
    ("translate.AnthropicResponseToOpenAI", |a| result(anthropic_response_to_openai(body(&a[0])))),
    ("translate.OpenAIResponseToAnthropic", |a| result(openai_response_to_anthropic(body(&a[0]), &reply(&a[1])))),
    ("translate.OpenAIResponseToResponses", |a| result(openai_response_to_responses(body(&a[0]), &tools(&a[1], &a[2])))),
    ("translate.ReplyFor", |a| {
        let reply = reply_for(body(&a[0]), text(&a[1]));
        json!([reply.model, reply.input_tokens, reply.thinking])
    }),
    ("translate.OpenAIToResponses", |a| result(openai_to_responses(body(&a[0])))),
    ("translate.ResponsesToOpenAI", |a| {
        let opt = HubOptions { replay_reasoning: a[2] == true };
        result(responses_to_openai_for(body(&a[0]), &names(&a[0], &a[1]), opt))
    }),
    ("translate.ResponsesTools", |a| {
        let kind = |kind| match kind {
            ToolKind::Function => "function",
            ToolKind::Custom => "custom",
            ToolKind::LocalShell => "local_shell",
        };
        let tools = tools(&a[0], &a[1]).into_iter().map(|(name, meta)| (name, json!([kind(meta.kind), meta.name, meta.namespace])));
        json!([responses_tool_names(body(&a[0])), Value::Object(tools.collect())])
    }),
    ("translate.AnthropicStreamToOpenAI", |a| stream(anthropic_stream_to_openai(), a)),
    ("translate.ResponsesStreamToOpenAI", |a| stream(responses_stream_to_openai(), a)),
    ("translate.OpenAIStreamToAnthropic", |a| stream(openai_stream_to_anthropic(reply(&a[3])), a)),
    ("translate.OpenAIStreamToResponses", |a| stream(openai_stream_to_responses(tools(&a[3], &a[4])), a)),
    ("translate.CollectOpenAIStream", |a| {
        let mut all = OpenAiCollector::default();
        pieces(text(&a[0]), &a[1]).for_each(|piece| all.push(piece));
        fixed(&all.finish(cut(&a[2]))).into()
    }),
    ("translate.CollectResponsesStream", |a| {
        let mut all = ResponsesCollector::default();
        pieces(text(&a[0]), &a[1]).for_each(|piece| all.push(piece));
        match all.finish(cut(&a[2])) {
            Ok(body) => json!([String::from_utf8_lossy(&body), ""]),
            Err(reason) => json!(["", reason]),
        }
    }),
];

fn status(v: &Value) -> u16 {
    v.as_u64().and_then(|n| n.try_into().ok()).unwrap_or(0)
}

fn body(v: &Value) -> &[u8] {
    text(v).as_bytes()
}

fn cut(v: &Value) -> Option<&str> {
    Some(text(v)).filter(|error| !error.is_empty())
}

fn stream(mut stream: impl Stream, a: &[Value]) -> Value {
    run(&mut stream, text(&a[0]), &a[1], text(&a[2])).into()
}

/// The vocabulary of a Responses request, none without a provider.
fn names(request: &Value, provider: &Value) -> ToolNames {
    match text(provider) {
        "" => ToolNames::default(),
        provider => ToolNames::new(&responses_tool_names(body(request)), provider),
    }
}

fn tools(request: &Value, provider: &Value) -> ToolMetas {
    responses_tools(body(request), &names(request, provider))
}

fn reply(v: &Value) -> Reply {
    let string = |v: &Value| text(v).to_owned();
    let all = |v: &Value| v.as_array().cloned().unwrap_or_default();
    let names: Vec<String> = all(&v["names"]).iter().map(string).collect();
    let found = |r: &Value| WebResult {
        title: string(&r["Title"]),
        url: string(&r["URL"]),
        snippet: string(&r["Snippet"]),
        age: string(&r["Age"]),
    };
    let search = &v["search"];
    Reply {
        model: string(&v["model"]),
        input_tokens: v["input"].as_i64().unwrap_or(0),
        thinking: v["thinking"] == true,
        tools: Arc::new(cut(&v["provider"]).map_or_else(ToolNames::default, |provider| ToolNames::new(&names, provider))),
        search: search.is_object().then(|| {
            let results = all(&search["Results"]).iter().map(found).collect();
            Arc::new(WebSearch { query: string(&search["Query"]), results, failure: string(&search["Failure"]) })
        }),
    }
}
