//! The functions of cmd/parity/translate_request.go.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use intact_core::gojson::{self, text};
use intact_translate::{self as translate, AnthropicOptions, HubOptions, Signatures, ToolNames};
use serde_json::{Value, json};

use super::{fixed, result, run};
use crate::{Function, outcome};

#[derive(Default)]
struct Sigs {
    known: HashMap<String, String>,
    put: Mutex<Vec<String>>,
}

impl Signatures for Sigs {
    fn get(&self, id: &str) -> Option<String> {
        self.known.get(id).cloned()
    }

    fn put(&self, id: &str, signature: &str) {
        self.put.lock().unwrap().push(fixed(format!("{id}={signature}").as_bytes()));
    }
}

fn strings(v: &Value) -> Vec<String> {
    v.as_array().into_iter().flatten().map(|s| text(s).to_owned()).collect()
}

fn names(tools: &[String], provider: &Value) -> ToolNames {
    if provider == "" { ToolNames::default() } else { ToolNames::new(tools, text(provider)) }
}

fn back(names: &ToolNames, answers: &Value) -> Vec<String> {
    strings(answers).iter().map(|name| names.to_client(name)).collect()
}

fn body(a: &[Value]) -> &[u8] {
    text(&a[0]).as_bytes()
}

/// The body after a function that says `None` when nothing changes.
fn after(a: &[Value], change: fn(&[u8]) -> Option<Vec<u8>>) -> Value {
    change(body(a)).map_or_else(|| a[0].clone(), |new| String::from_utf8(new).unwrap().into())
}

pub const FUNCTIONS: &[Function] = &[
    ("translate.Stream", |a| translate::stream(body(a)).into()),
    ("translate.OpenAIToAnthropicFor", |a| {
        result(translate::openai_to_anthropic_for(body(a), AnthropicOptions { adaptive: a[1] == true }))
    }),
    ("translate.AnthropicToolNames", |a| translate::anthropic_tool_names(body(a)).into()),
    ("translate.AnthropicToOpenAIFor", |a| {
        let names = names(&translate::anthropic_tool_names(body(a)), &a[1]);
        result(translate::anthropic_to_openai_for(body(a), &names, HubOptions { replay_reasoning: a[2] == true }))
    }),
    ("translate.WithoutBlankText", |a| after(a, translate::without_blank_text)),
    ("translate.WithoutNamelessToolUse", |a| after(a, translate::without_nameless_tool_use)),
    ("translate.WithoutDuplicateReasoning", |a| after(a, translate::without_duplicate_reasoning)),
    ("translate.WithoutReasoningContent", |a| after(a, translate::without_reasoning_content)),
    ("translate.WithoutUnsignedThinking", |a| after(a, translate::without_unsigned_thinking)),
    ("translate.HealResponsesCallOutputs", |a| {
        let changed = translate::heal_responses_call_outputs(body(a)).is_some();
        json!([after(a, translate::heal_responses_call_outputs), changed])
    }),
    ("translate.ExpandGatewayCompactions", |a| {
        result(translate::expand_gateway_compactions(body(a), a[1] == true).map(|new| new.unwrap_or_else(|| body(a).to_vec())))
    }),
    ("translate.EncodeCompaction", |a| translate::encode_compaction(text(&a[0])).into()),
    ("translate.DecodeCompaction", |a| outcome(translate::decode_compaction(text(&a[0])))),
    ("translate.ShortenChatToolNames", |a| match translate::shorten_chat_tool_names(body(a)) {
        Some((new, back)) => json!([String::from_utf8(new).unwrap(), back]),
        None => json!([a[0], null]),
    }),
    ("translate.ShortToolName", |a| translate::short_tool_name(text(&a[0])).into()),
    ("translate.GeminiCutNames", |a| back(&translate::gemini_cut_names(body(a)), &a[1]).into()),
    ("translate.CleanGeminiSchema", |a| translate::clean_gemini_schema(gojson::parse_exact(body(a)).unwrap())),
    ("translate.OpenAIToGemini", |a| {
        let known = a[1].as_object().unwrap().iter().map(|(id, sig)| (id.clone(), text(sig).to_owned())).collect();
        let sigs = Sigs { known, ..Sigs::default() };
        result(translate::openai_to_gemini(body(a), &sigs, &names(&strings(&a[2]), &a[3])))
    }),
    ("translate.GeminiStreamToOpenAI", |a| {
        let sigs = Arc::new(Sigs::default());
        let mut stream = translate::gemini_stream_to_openai(sigs.clone(), Arc::new(names(&strings(&a[3]), &a[4])));
        let written = run(&mut stream, text(&a[0]), &a[1], text(&a[2]));
        let put = sigs.put.lock().unwrap().clone();
        json!([written, put])
    }),
    ("translate.ToolNames", |a| {
        let names = names(&strings(&a[0]), &a[1]);
        let sent: Vec<_> = strings(&a[2]).iter().map(|name| names.to_provider(name)).collect();
        json!([sent, back(&names, &a[2])])
    }),
];
