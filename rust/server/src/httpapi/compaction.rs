//! Codex context compaction, answered by a summary of the model.

use std::collections::BTreeMap;
use std::sync::Arc;

use bytes::Bytes;
use serde_json::value::to_raw_value;

use super::Api;
use super::catalog::{body_model, provider_for};
use super::compaction_trigger::{
    compaction_body, compaction_ids, compaction_stream, compaction_summary, compaction_summary_from_stream, summary_request,
};
use super::compaction_validation::complete_summary_response;
use super::ctx::Ctx;
use super::echo::contains;
use super::failover::is_retryable;
use super::http::{Req, Writer};
use super::proxy::Outgoing;
use super::shapes::{shape_for, to_provider};
use super::variants::Attempt;
use intact_contract::Capture;
use intact_core::gojson::{self, Raw};
use intact_core::log;
use intact_core::net::Answer;
use intact_core::util::{first_non_empty, head};
use intact_parts::provider::Provider;
use intact_store::Connection;
use intact_translate::{self as translate, ANTHROPIC, AnthropicOptions, OPENAI, RESPONSES, ToolNames};

/// The summary replaces the history, so one without a limit would put the next turn over the window again.
const SUMMARY_CAP: usize = 24 << 10;
const ANSWER_LIMIT: usize = 32 << 20;

impl Api {
    /// Answers a Codex compaction. The provider is asked for the summary as an ordinary completion, which each of
    /// them can do, and the answer goes back as the one compaction item that Codex takes. An answer with a tool
    /// call or without a text is an error: that leaves the thread as it was, and an empty summary would replace its
    /// history with nothing.
    #[expect(clippy::too_many_arguments)]
    pub async fn compaction(
        self: &Arc<Self>,
        w: &mut Writer,
        r: &Req,
        body: Bytes,
        targets: Vec<Connection>,
        start: usize,
        model: &str,
        stream: bool,
        capture: Option<Capture>,
    ) {
        match self.summarize(r, &body, &targets, start, model).await {
            Err((status, message)) => w.error(status, &message).await,
            Ok((provider, summary)) => {
                let (item, response) = compaction_ids();
                if stream {
                    w.set("Content-Type", "text/event-stream");
                    w.set("Cache-Control", "no-cache");
                    let _ = w.write(&compaction_stream(&item, &response, &summary, model)).await;
                    let _ = w.flush().await;
                } else {
                    w.set("Content-Type", "application/json");
                    let _ = w.write(&compaction_body(&item, &response, &summary, model)).await;
                }
                log!("compaction: {provider} summarized {model} for codex, {} -> {} bytes", body.len(), summary.len());
            }
        }
        if let Some(capture) = capture {
            capture.abort().await;
        }
    }

    /// The provider that answered and its summary, or the status and the text of the error.
    async fn summarize(
        self: &Arc<Self>,
        r: &Req,
        body: &[u8],
        targets: &[Connection],
        start: usize,
        model: &str,
    ) -> Result<(String, String), (u16, String)> {
        let failed = |message: &str| (502, message.to_owned());
        let request: Bytes = summary_request(body).ok_or((400, "the compaction request carries no input".to_owned()))?.into();
        let mut asked = self.ask_for_summary(r, &request, targets, start, model).await;
        // An account that only speaks the streamed shape refuses a request without a stream. The answer is read in
        // either shape, so only the flag changes.
        if asked.as_ref().is_ok_and(|(answer, _)| answer.status >= 400)
            && let Some(streamed) = with_stream(&request, true)
        {
            drop(asked);
            asked = self.ask_for_summary(r, &streamed.into(), targets, start, model).await;
        }
        let (mut answer, provider) = asked.map_err(|err| failed(&format!("no account could summarize this conversation: {err}")))?;
        let raw = r.ctx.run(answer.read(ANSWER_LIMIT + 1)).await.ok().filter(|raw| raw.len() <= ANSWER_LIMIT);
        let raw = raw.ok_or_else(|| failed("cannot read the complete summary"))?;
        let none = |why: &str| log!("compaction: {provider} gave no summary for {model} ({why})");
        if answer.status >= 400 {
            none(&format!("the answer was {}: {}", answer.status, first_line(&String::from_utf8_lossy(&raw))));
            return Err(failed(&format!("{provider} could not summarize this conversation")));
        }
        if !complete_summary_response(&raw) {
            return Err(failed("the provider returned an incomplete or invalid summary; history was not replaced"));
        }
        let mut summary = gojson::parse(&raw).map(compaction_summary).unwrap_or_default();
        if summary.is_empty() && contains(&raw, b"data:") {
            summary = compaction_summary_from_stream(&raw);
        }
        if summary.is_empty() {
            none("the answer held no summary text");
            return Err(failed("the provider answered the summary request with no text to store as the summary"));
        }
        if summary.len() > SUMMARY_CAP {
            return Err(failed("the summary exceeds the 24 KiB limit; history was not replaced"));
        }
        Ok((provider, summary))
    }

    /// Sends the summary request to the accounts in the order of a normal request, so a thread that compacts does not
    /// lose its account too.
    async fn ask_for_summary(
        self: &Arc<Self>,
        r: &Req,
        body: &Bytes,
        targets: &[Connection],
        start: usize,
        model: &str,
    ) -> Result<(Answer, String), String> {
        let ctx = &r.ctx;
        let mut attempts = self.attempts_for(ctx, targets, start, body).await;
        if let Some(routed) = body_model(body).filter(|m| !m.is_empty()) {
            attempts = self.skip_spent(attempts, &routed);
        }
        let mut error = "no usable account".to_owned();
        for (i, at) in attempts.iter().enumerate() {
            let conn = &at.conn;
            let Some(p) = provider_for(conn) else { continue };
            let Ok(secret) = self.secret_for(ctx, &conn.id).await else { continue };
            let Ok(secret) = self.exchanged(ctx, &p, &conn.id, secret).await else { continue };
            let (send, path) = self.summary_send(ctx, &p, at, body, model).await;
            let send = self.filter_for(r, &p, &conn.provider, path, send).await;
            let out = Outgoing { r, query: &r.query, provider: &p, connection: conn, path, model };
            match self.send(&out, &secret, send).await {
                Err(err) => error = err,
                // A busy account, or one that is refused itself, is worth a try of the next one. Any other error is the
                // answer.
                Ok(answer) if i + 1 < attempts.len() && (is_retryable(answer.status) || matches!(answer.status, 401..=403)) => {
                    error = format!("{} answered {}", conn.provider, answer.status);
                }
                Ok(answer) => return Ok((answer, conn.provider.clone())),
            }
        }
        Err(error)
    }

    /// The summary request in the shape of the account, and the path to ask on. One that cannot be translated goes out
    /// as it is: then the caller sees the error of the provider.
    async fn summary_send(self: &Arc<Self>, ctx: &Ctx, p: &Provider, at: &Attempt, body: &Bytes, model: &str) -> (Bytes, &'static str) {
        let model = first_non_empty(&[&at.model, model]);
        let (want, path) = shape_for(p, model);
        let path = if path.is_empty() { "responses" } else { path };
        if want == RESPONSES || want.is_empty() {
            return (body.clone(), path);
        }
        if want == OPENAI
            && let Some(chat) = responses_to_chat(body)
        {
            return (chat.into(), "chat/completions");
        }
        let options =
            if want == ANTHROPIC { self.anthropic_options(ctx, &at.conn.provider, model).await } else { AnthropicOptions::default() };
        let translated = to_provider(body, RESPONSES, want, &p.id, options);
        (translated.map_or_else(|_| body.clone(), |(out, _)| out.into()), path)
    }
}

/// The chat form of a Responses request, for a provider of Chat Completions.
fn responses_to_chat(body: &[u8]) -> Option<Vec<u8>> {
    let request: BTreeMap<String, Raw> = gojson::parse_as(body).ok()?;
    if request.contains_key("messages") || !request.contains_key("input") {
        return None;
    }
    translate::responses_to_openai(body, &ToolNames::default()).ok()
}

/// The body with "stream" set, or `None` when it is no object.
pub fn with_stream(body: &[u8], on: bool) -> Option<Vec<u8>> {
    let mut request: BTreeMap<String, Raw> = gojson::parse_as(body).ok()?;
    request.insert("stream".into(), to_raw_value(&on).ok()?);
    Some(gojson::marshal_plain(&request))
}

/// The start of what a provider said, for the log: an error body is the only thing that says why no answer came.
pub fn first_line(text: &str) -> String {
    let line = text.trim().split(['\r', '\n']).next().unwrap_or("");
    head(line, 300).to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use intact_core::gojson::text;
    use serde_json::json;

    #[test]
    fn the_stream_flag_is_set_in_place() {
        for (body, want) in [
            (r#"{"z": 1.0, "a":"<b>"}"#, Some(r#"{"a":"<b>","stream":true,"z":1.0}"#)),
            (r#"{"stream":false,"stream":null}"#, Some(r#"{"stream":true}"#)),
            ("[]", None),
            ("{", None),
        ] {
            assert_eq!(with_stream(body.as_bytes(), true).map(|b| String::from_utf8(b).unwrap()).as_deref(), want, "{body}");
        }
        assert_eq!(with_stream(b"{}", false).unwrap(), br#"{"stream":false}"#);
    }

    #[test]
    fn a_first_line_is_short() {
        assert_eq!(first_line(" \n one\r\ntwo"), "one");
        assert_eq!(first_line(&"é".repeat(200)), "é".repeat(150));
        assert_eq!(first_line(&format!("a{}", "é".repeat(200))).len(), 299);
        assert_eq!(first_line(""), "");
    }

    /// A function_call_output is the answer to a call. Read as a second call it reached a chat provider as an assistant
    /// turn without a name and without a tool message, which it refuses.
    #[test]
    fn a_chat_provider_gets_each_call_with_its_result() {
        let earlier = translate::encode_compaction("Earlier we set up the repo.");
        let body = json!({"model": "m", "tool_choice": "auto",
            "tools": [{"type": "function", "name": "exec", "description": "run", "parameters": {"type": "object", "properties": {"cmd": {"type": "string"}}}}],
            "input": [
                {"type": "compaction", "id": "cmp_1", "encrypted_content": earlier},
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "list files"}]},
                {"type": "function_call", "call_id": "c1", "name": "exec", "arguments": "{\"cmd\":\"ls\"}"},
                {"type": "function_call_output", "call_id": "c1", "output": [{"type": "input_text", "text": "a.go"}]},
                {"type": "compaction_trigger"}]});
        let asked = summary_request(&gojson::marshal(&body)).unwrap();
        let chat = gojson::parse(&responses_to_chat(&asked).unwrap()).unwrap();
        let messages = chat["messages"].as_array().unwrap();
        let roles: Vec<_> = messages.iter().map(|m| text(&m["role"])).collect();
        assert_eq!(roles, ["user", "assistant", "tool", "user"], "{chat}");
        assert!(text(&messages[0]["content"]).contains("Earlier we set up the repo."));
        assert_eq!(
            (&messages[1]["tool_calls"][0]["id"], &messages[1]["tool_calls"][0]["function"]["name"]),
            (&json!("c1"), &json!("exec"))
        );
        assert_eq!((&messages[2]["tool_call_id"], &messages[2]["content"]), (&json!("c1"), &json!("a.go")));
        assert_eq!((chat["tools"].as_array().map(Vec::len), &chat["tool_choice"]), (Some(1), &json!("none")));
        assert_eq!(responses_to_chat(br#"{"messages":null,"input":[]}"#), None);
        assert_eq!(responses_to_chat(br#"{"model":"m"}"#), None);
    }
}
