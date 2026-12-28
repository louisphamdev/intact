//! A request reaches a provider in the provider's own shape. When the caller speaks the same shape, the bytes pass
//! through untouched both ways: that is the point of intact. Only when the shapes differ is the request translated,
//! with Chat Completions as the hub: caller → chat → provider on the way in, provider → chat chunks → caller on the
//! way out.

use std::collections::HashSet;
use std::sync::{Arc, LazyLock};

use serde_json::{Value, json};

use super::Api;
use super::catalog::provider_for;
use super::ctx::Ctx;
use super::drift::watched;
use super::http::Writer;
use super::proxy::{Relay, RespTap, copy_headers};
use intact_contract::{Capture, drift};
use intact_core::net::Answer;
use intact_core::util::Mutex;
use intact_core::{gojson, log};
use intact_parts::provider::{self, Provider};
use intact_store::Connection;
use intact_translate::{
    self as translate, ANTHROPIC, ANTIGRAVITY, AnthropicOptions, HubOptions, OPENAI, RESPONSES, Reply, Stream, ToolMetas, ToolNames,
};

/// The shape of a caller's request by its path, or "" for a path that intact forwards untouched (embeddings, …).
pub fn client_shape(path: &str) -> &'static str {
    match path.trim_matches('/') {
        "chat/completions" => OPENAI,
        "messages" => ANTHROPIC,
        "responses" => RESPONSES,
        // The Antigravity CLI's own Code Assist calls.
        "v1internal:streamGenerateContent" | "v1internal:generateContent" => ANTIGRAVITY,
        _ => "",
    }
}

/// The request shape that a provider speaks by default. "" for one that intact cannot translate to.
fn shape_of(p: &Provider) -> &'static str {
    if p.api.is_empty() {
        return OPENAI;
    }
    [OPENAI, ANTHROPIC, RESPONSES, ANTIGRAVITY].into_iter().find(|shape| *shape == p.api).unwrap_or("")
}

/// The Copilot models that answer only on /responses: Copilot says so with a 400, and the call is made there.
static COPILOT_RESPONSES: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Mutex::default);

pub fn only_on_responses(model: &str) {
    COPILOT_RESPONSES.lock().insert(model.to_owned());
}

/// The shape and the endpoint path that a provider takes for one model.
pub fn shape_for(p: &Provider, model: &str) -> (&'static str, &'static str) {
    if p.exchange == "copilot" {
        if model.to_lowercase().contains("claude") {
            return (ANTHROPIC, "v1/messages");
        }
        if COPILOT_RESPONSES.lock().contains(model) {
            return (RESPONSES, "responses");
        }
    }
    let shape = shape_of(p);
    let path = match shape {
        ANTIGRAVITY => "v1internal:streamGenerateContent?alt=sse",
        ANTHROPIC => "messages",
        RESPONSES => "responses",
        OPENAI => "chat/completions",
        _ => "",
    };
    (shape, path)
}

/// Whether a provider shape is only ever called with a stream.
pub fn always_streams(shape: &str) -> bool {
    matches!(shape, RESPONSES | ANTIGRAVITY)
}

/// Converts a caller's request to the shape of the provider. `provider` names the account's provider, which decides
/// whether the tool names are translated into the vocabulary of that agent. The translation comes back too, so the
/// answer can carry the caller's own names.
pub fn to_provider(
    body: &[u8],
    client: &str,
    want: &str,
    provider: &str,
    options: AnthropicOptions,
) -> Result<(Vec<u8>, Option<Arc<ToolNames>>), String> {
    /// The provider ids whose missing definition is in the log already.
    static MISSED: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Mutex::default);
    let mut hub_options = HubOptions::default();
    if want == OPENAI && matches!(client, ANTHROPIC | RESPONSES) {
        match provider::lookup(provider) {
            Some(p) => hub_options.replay_reasoning = p.replay_reasoning,
            None if MISSED.lock().insert(provider.to_owned()) => {
                log!("provider {provider}: not found, so its replayReasoning setting is not applied")
            }
            None => {}
        }
    }
    let (hub, names) = match client {
        ANTHROPIC => {
            let names = ToolNames::new(&translate::anthropic_tool_names(body), provider);
            (translate::anthropic_to_openai_for(body, &names, hub_options)?, Some(names))
        }
        RESPONSES => {
            let names = ToolNames::new(&translate::responses_tool_names(body), provider);
            (translate::responses_to_openai_for(body, &names, hub_options)?, Some(names))
        }
        _ => (body.to_vec(), None),
    };
    let out = match want {
        ANTHROPIC => translate::openai_to_anthropic_for(&hub, options)?,
        RESPONSES => translate::openai_to_responses(&hub)?,
        _ => hub,
    };
    Ok((out, names.map(Arc::new)))
}

/// The most that is read of a whole answer for its translation.
const MAX_TRANSLATED: usize = 32 << 20;

/// How an answer goes back to a caller of another shape.
pub struct Translated {
    /// The shape of the caller.
    pub to: &'static str,
    /// The shape of the provider.
    pub via: &'static str,
    /// The caller asked for a stream.
    pub stream: bool,
    /// The Responses tools behind the chat tool names, for a Responses caller.
    pub tools: ToolMetas,
    /// What the answer to a Messages caller must carry.
    pub reply: Reply,
}

/// Whether a JSON body is an error envelope: a provider that fails streams one in place of a completion.
pub fn is_error_body(body: &[u8]) -> bool {
    gojson::parse(body).is_ok_and(|v| v.get("error").is_some())
}

impl Translated {
    /// Converts a whole answer.
    fn whole(&self, body: &[u8]) -> Result<Vec<u8>, String> {
        let hub = if self.via == ANTHROPIC { translate::anthropic_response_to_openai(body)? } else { body.to_vec() };
        match self.to {
            ANTHROPIC => translate::openai_response_to_anthropic(&hub, &self.reply),
            RESPONSES => translate::openai_response_to_responses(&hub, &self.tools),
            _ => Ok(hub),
        }
    }
}

impl Api {
    /// The converter from the events of a provider to chat chunks. `None` when they are chat chunks already.
    fn to_chat(&self, t: &Translated) -> Option<Box<dyn Stream + Send>> {
        Some(match t.via {
            ANTIGRAVITY => Box::new(translate::gemini_stream_to_openai(self.sigs.clone(), t.reply.tools.clone())),
            ANTHROPIC => Box::new(translate::anthropic_stream_to_openai()),
            RESPONSES => Box::new(translate::responses_stream_to_openai()),
            _ => return None,
        })
    }

    /// Answers the caller in its own shape from an answer in the shape of the provider.
    pub async fn relay_via(&self, relay: Relay<'_>, w: &mut Writer, mut answer: Answer, t: Translated, mut capture: Option<Capture>) {
        self.rate.capture(relay.connection, &answer.headers);
        copy_headers(w, &answer, &["content-length", "content-type", "content-encoding"]);
        // Codex labels its events application/json, so a shape that only ever streams is read as a stream.
        let sse = answer.header("Content-Type").contains("event-stream") || always_streams(t.via);
        if answer.status >= 400 || !sse {
            return self.relay_whole(relay, w, answer, &t, capture).await;
        }
        // The tap of the provider's own bytes is for the drift observer, the one of the chat chunks for the counters.
        let (mut raw, mut tap) = (RespTap::default(), RespTap::default());
        let mut first = self.to_chat(&t);
        let mut collected = translate::OpenAiCollector::default();
        let mut second: Option<Box<dyn Stream + Send>> = match t.to {
            _ if !t.stream => None,
            OPENAI => None,
            RESPONSES => Some(Box::new(translate::openai_stream_to_responses(t.tools.clone()))),
            _ => Some(Box::new(translate::openai_stream_to_anthropic(t.reply.clone()))),
        };
        if t.stream {
            w.set("Content-Type", "text/event-stream");
            w.set("Cache-Control", "no-cache");
            w.write_header(answer.status);
        }
        let mut complete = true;
        loop {
            let (mut chat, mut error, mut last) = (Vec::new(), None, false);
            match relay.ctx.run(answer.chunk()).await {
                Ok(Some(bytes)) => {
                    if let Some(capture) = &mut capture {
                        capture.write_resp(&bytes);
                    }
                    raw.write(&bytes);
                    match &mut first {
                        Some(first) => {
                            first.push(&bytes, &mut chat);
                            last = first.over();
                        }
                        None => chat.extend_from_slice(&bytes),
                    }
                }
                Ok(None) => last = true,
                Err(err) => (error, last) = (Some(err), true),
            }
            if last && let Some(first) = &mut first {
                // The converter tells the cut in its own chunks, so what follows it sees a clean end.
                first.finish(error.take().as_deref(), &mut chat);
            }
            tap.write(&chat);
            if !t.stream {
                collected.push(&chat);
                if last || collected.over() {
                    let body = collected.finish(error.as_deref());
                    complete = self.send_collected(w, answer.status, &t, body).await;
                    break;
                }
                continue;
            }
            let out = match &mut second {
                Some(second) => {
                    let mut out = Vec::new();
                    second.push(&chat, &mut out);
                    if last {
                        second.finish(error.as_deref(), &mut out);
                    }
                    last |= second.over();
                    out
                }
                None => {
                    complete = error.is_none();
                    chat
                }
            };
            if !out.is_empty() && (w.write(&out).await.is_err() || w.flush().await.is_err()) {
                complete = false;
                break;
            }
            if last {
                break;
            }
        }
        if let Some(capture) = capture {
            capture.seal(true, complete).await;
        }
        self.record_usage(relay, &answer, &tap.into_bytes(), "").await;
        if answer.status < 300 && watched(relay.provider) {
            self.drift.observe(drift::RESPONSE, relay.provider, relay.path, raw.into_bytes().into(), true);
        }
    }

    /// The one body for a caller that asked for no stream. False when the caller is gone.
    async fn send_collected(&self, w: &mut Writer, status: u16, t: &Translated, mut body: Vec<u8>) -> bool {
        // A provider can stream an error event inside an HTTP 200. What was collected is then no answer.
        let status = if status < 400 && is_error_body(&body) { 502 } else { status };
        let converted = match t.to {
            ANTHROPIC => translate::openai_response_to_anthropic(&body, &t.reply).ok(),
            RESPONSES if status < 400 => translate::openai_response_to_responses(&body, &t.tools).ok(),
            _ => None,
        };
        if let Some(converted) = converted {
            body = converted;
        }
        w.set("Content-Type", "application/json");
        w.write_header(status);
        w.write(&body).await.is_ok()
    }

    /// Relays an error, or an answer that came whole.
    async fn relay_whole(&self, relay: Relay<'_>, w: &mut Writer, mut answer: Answer, t: &Translated, mut capture: Option<Capture>) {
        let body = match relay.ctx.run(answer.read(MAX_TRANSLATED)).await {
            Ok(body) => body,
            Err(_) => {
                if let Some(capture) = capture {
                    capture.seal(false, false).await;
                }
                return w.error(502, "cannot read the upstream answer").await;
            }
        };
        if let Some(capture) = &mut capture {
            capture.write_resp(&body);
        }
        w.set("Content-Type", "application/json");
        // An error body under 200 is still an error: the caller's SDK would read it as an answer.
        let status = if answer.status < 400 && is_error_body(&body) { 502 } else { answer.status };
        let out = if status >= 400 { Ok(translate::error(status, &body, t.to)) } else { t.whole(&body) };
        let Ok(out) = out else {
            if let Some(capture) = capture {
                capture.seal(false, false).await;
            }
            return w.error(502, "cannot translate the upstream answer").await;
        };
        w.write_header(status);
        let complete = w.write(&out).await.is_ok();
        if let Some(capture) = capture {
            capture.seal(false, complete).await;
        }
        if status >= 400 {
            return;
        }
        self.record_usage(relay, &answer, &body, "").await;
        if watched(relay.provider) {
            self.drift.observe(drift::RESPONSE, relay.provider, relay.path, body.into(), false);
        }
    }

    /// What the model list of a provider says about the thinking of one model. The list is read first when this
    /// provider has none yet, so the first request after a start goes out in the shape that the model takes.
    pub async fn anthropic_options(self: &Arc<Self>, ctx: &Ctx, provider: &str, model: &str) -> AnthropicOptions {
        if self.cat.get(provider).is_none() {
            self.catalog_ids(ctx, provider).await;
        }
        let id = model.strip_prefix(provider).and_then(|m| m.strip_prefix('/')).unwrap_or(model);
        let Some(info) = self.cat.get(provider).and_then(|e| e.info.get(id).cloned()) else {
            log!("provider {provider}: the model list says nothing of {id}; thinking goes out as a budget");
            return AnthropicOptions::default();
        };
        AnthropicOptions { adaptive: info.adaptive }
    }
}

/// Whether one of the accounts speaks the Anthropic shape.
pub fn any_anthropic(targets: &[Connection]) -> bool {
    targets.iter().any(|c| provider_for(c).is_some_and(|p| shape_of(&p) == ANTHROPIC))
}

/// Answers count_tokens for a provider without such an endpoint. Clients size a context with it, so an estimate
/// serves them better than an error.
pub fn count_tokens_estimate(body: &[u8]) -> Value {
    json!({"input_tokens": translate::estimate_tokens(body)})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_model_of_copilot_has_its_own_endpoint() {
        let copilot = Provider { exchange: "copilot".into(), ..Default::default() };
        assert_eq!(shape_for(&copilot, "Claude-opus"), (ANTHROPIC, "v1/messages"));
        assert_eq!(shape_for(&copilot, "gpt-test"), (OPENAI, "chat/completions"));
        only_on_responses("gpt-test");
        assert_eq!(shape_for(&copilot, "gpt-test"), (RESPONSES, "responses"));
        let odd = Provider { api: "typesafe".into(), ..Default::default() };
        assert_eq!(shape_for(&odd, "m"), ("", ""));
        assert_eq!(client_shape("/messages/"), ANTHROPIC);
        assert_eq!(client_shape("messages/count_tokens"), "");
    }

    #[test]
    fn an_error_envelope_is_told_from_an_answer() {
        assert!(is_error_body(br#"{"error":null}"#) && is_error_body(br#"{"error":{"message":"x"}}"#));
        assert!(!is_error_body(br#"{"choices":[]}"#) && !is_error_body(b"[1]") && !is_error_body(b"error"));
    }
}
