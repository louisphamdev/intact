//! Tries the accounts in order and relays the first answer that is not a busy status.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use serde::Deserialize;
use tokio::time::Instant;

use super::catalog::{body_model, provider_for};
use super::compact::CompactStat;
use super::compaction::{first_line, with_stream};
use super::copilot::adjust_for_provider;
use super::ctx::Ctx;
use super::echo::{ReplyEditor, contains, frame_end, sse_lines, with_usage};
use super::http::{Req, Writer};
use super::proxy::{Outgoing, Relay};
use super::shapes::{Translated, always_streams, client_shape, is_error_body, only_on_responses, shape_for, to_provider};
use super::variants::Attempt;
use super::{Api, BoxFuture};
use intact_contract::Capture;
use intact_core::gojson::{self, Raw, text};
use intact_core::log;
use intact_core::net::Answer;
use intact_parts::provider::Provider;
use intact_parts::{filter, servertools, websearch};
use intact_store::Connection;
use intact_translate::{self as translate, ANTHROPIC, ANTIGRAVITY, AnthropicOptions, OPENAI, RESPONSES, Reply, ToolMetas, ToolNames};

/// "This account is busy, try another". 404 is one too: model access differs per account. 529 is Anthropic's
/// overload.
pub fn is_retryable(status: u16) -> bool {
    matches!(status, 404 | 408 | 409 | 429 | 500 | 502 | 503 | 504 | 529)
}

/// The status refuses this account, not the request: its credential, its standing or its balance.
fn refuses_account(status: u16) -> bool {
    matches!(status, 401..=403)
}

/// Why a request cannot go to an account.
enum Refusal {
    /// The account failed, so the next one is tried.
    Account(String),
    Request(String),
}

/// A request in the shape of one provider.
struct Prepared {
    path: String,
    send: Bytes,
    /// The shape of a caller whose request was translated. "" when the bytes pass through.
    to: &'static str,
    via: &'static str,
    /// The caller asked for one body from a provider that only streams.
    collect: bool,
    tools: ToolMetas,
    names: Option<Arc<ToolNames>>,
}

/// A body for a provider, with the tool names that were changed in it.
type Shaped = (Bytes, Option<Arc<ToolNames>>);

/// The parts of a request that hold for each of its attempts.
struct Request<'a> {
    r: &'a Req,
    client: &'static str,
    stream: bool,
    /// The translations by shape and provider: two providers can want different vocabularies.
    translated: HashMap<(&'static str, String), Shaped>,
}

/// The target of one attempt.
struct Target<'a> {
    p: &'a Provider,
    conn: &'a Connection,
    secret: &'a str,
    /// What the store holds, before a provider exchanges it for its own token.
    sign_in: &'a str,
    model: &'a str,
    /// The variant that intact picked, or "".
    variant: &'a str,
}

fn into(changed: Option<Vec<u8>>, body: &mut Bytes) -> bool {
    let Some(changed) = changed else { return false };
    *body = changed.into();
    true
}

impl Api {
    /// Tries the accounts from `start`, wrapping around. The answer of the last account is relayed whatever it is,
    /// so the caller sees the real upstream error. An OAuth account that answers 401 is refreshed and tried once
    /// more, which recovers a token that the provider revoked before its recorded end.
    pub fn failover<'a>(
        self: &'a Arc<Self>,
        w: &'a mut Writer,
        r: &'a Req,
        body: Bytes,
        targets: Vec<Connection>,
        start: usize,
        capture: Option<Capture>,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            let client = client_shape(r.var("path"));
            let mut body = body;
            let mut reply = Reply::default();
            if client == ANTHROPIC {
                reply = translate::reply_for(&body, &r.ctx.caller_model);
                // The provider behind the account has neither Anthropic's hosted search nor its server tools. The
                // search runs once, before any account is tried, and its results go into the request.
                if websearch::hosted(&body) {
                    let (rewritten, search) = self.hosted_search(&r.ctx, body).await;
                    (body, reply.search) = (rewritten, search.map(Arc::new));
                }
                if servertools::wants(&body) {
                    return self.server_tools(w, r, body, targets, start, reply.search, capture).await;
                }
            }
            self.try_accounts(w, r, body, &targets, start, reply, capture).await;
        })
    }

    #[expect(clippy::too_many_arguments)]
    async fn try_accounts(
        self: &Arc<Self>,
        w: &mut Writer,
        r: &Req,
        mut body: Bytes,
        targets: &[Connection],
        start: usize,
        reply: Reply,
        mut capture: Option<Capture>,
    ) {
        let ctx = &r.ctx;
        let client = client_shape(r.var("path"));
        let mut request = Request { r, client, stream: translate::stream(&body), translated: HashMap::new() };
        let mut attempts = self.attempts_for(ctx, targets, start, &body).await;
        if let Some(model) = body_model(&body).filter(|m| !m.is_empty()) {
            attempts = self.skip_spent(attempts, &model);
        }
        let mut tried = false;
        // Set once the history was shortened for a 429: a second limit in this request does not shorten it again.
        let mut shortened = false;
        let mut compacted: Option<(CompactStat, String)> = None;
        let mut last_length = 0;
        for (i, Attempt { conn, model: variant }) in attempts.iter().enumerate() {
            let last = i + 1 == attempts.len();
            let Some(p) = provider_for(conn) else { continue };
            let Ok(sign_in) = self.secret_for(ctx, &conn.id).await else { continue };
            if let Some(test) = &ctx.test {
                test.used.lock().clone_from(&conn.id);
            }
            let secret = match self.exchanged(ctx, &p, &conn.id, sign_in.clone()).await {
                Ok(secret) => secret,
                Err(err) => {
                    log!("connection {}: {err}", conn.id);
                    continue;
                }
            };
            let routed = body_model(&body).unwrap_or_default();
            let model = if variant.is_empty() { &routed } else { variant };
            let target = Target { p: &p, conn, secret: &secret, sign_in: &sign_in, model, variant };
            let mut prepared = match self.prepare(&mut request, &body, &target).await {
                Ok(prepared) => prepared,
                Err(Refusal::Account(err)) => {
                    log!("connection {}: {err}", conn.id);
                    continue;
                }
                Err(Refusal::Request(err)) => {
                    if let Some(capture) = capture {
                        capture.abort().await;
                    }
                    return w.error(400, &format!("cannot translate the request: {err}")).await;
                }
            };
            // A Chat Completions stream of the same shape is asked for its usage, so intact can count it. The editor
            // takes it out again for the caller.
            let mut injected = false;
            let mut short_names = BTreeMap::new();
            if prepared.to.is_empty() && client == OPENAI && shape_for(&p, model).0 == OPENAI {
                injected = into(with_usage(&prepared.send), &mut prepared.send);
                if let Some((send, names)) = translate::shorten_chat_tool_names(&prepared.send) {
                    (prepared.send, short_names) = (send.into(), names);
                }
                into(translate::without_duplicate_reasoning(&prepared.send), &mut prepared.send);
            }
            prepared.send = self.filter_for(r, &p, &conn.provider, &prepared.path, prepared.send).await;
            if let Some((stat, id)) = compacted.take() {
                let length = prepared.send.len();
                log!(
                    "connection {id}: 429, retrying {} bytes shorter ({last_length} -> {length}, {} messages cut, {} tools cut)",
                    last_length as i64 - length as i64,
                    stat.dropped_middle,
                    stat.dropped_tool_only
                );
            }
            last_length = prepared.send.len();
            tried = true;
            let Some((answer, prepared)) = self.ask(&mut request, &body, &target, prepared).await else { continue };
            let mut answer = answer;
            let status = answer.status;
            let retryable = is_retryable(status);
            if retryable || refuses_account(status) && !last {
                let note = if variant.is_empty() { String::new() } else { format!(" on {variant}") };
                log!("connection {}: {} answered {status}{note}", conn.id, conn.provider);
            }
            // A 401 that survived the refresh, a 402 or a 403 is the refusal of this account (revoked, out of credit,
            // under verification), so the next one can be healthy.
            if refuses_account(status) && !last {
                continue;
            }
            if retryable && !last {
                // A limit counts tokens per minute, and the next account holds no cache for this conversation, so the
                // retry carries it shortened: that is cheaper and likelier to be taken. Once per request: a second 429
                // means that the limit is the account's, not the length of the conversation.
                let next = &attempts[i + 1].conn;
                if status == 429 && !shortened && next.id != conn.id && !next.standby {
                    let rest: Vec<Connection> = attempts[i + 1..].iter().map(|at| at.conn.clone()).collect();
                    if let Some((shorter, stat)) = self.compact_for_rate_limit(&conn.provider, &rest, &body).await {
                        (body, shortened) = (shorter.into(), true);
                        request.translated.clear();
                        compacted = Some((stat, conn.id.clone()));
                    }
                }
                continue;
            }
            // A stream that closes before its first byte served nothing, so an account is committed to only once it
            // sends one.
            if status < 300 && (request.stream || always_streams(prepared.via)) && !last {
                match ctx.run(answer.chunk()).await {
                    Ok(Some(first)) => answer.put_back(first),
                    _ => {
                        let note = if variant.is_empty() { String::new() } else { format!(" on {variant}") };
                        log!("connection {}: {} answered {status} with no body{note}", conn.id, conn.provider);
                        continue;
                    }
                }
            }
            if !ctx.session_key.is_empty() && status < 400 {
                self.sessions.set(&ctx.session_key, &conn.id);
            }
            if !variant.is_empty() {
                // The model that answered, when intact chose it.
                w.set("X-Intact-Model", variant);
            }
            // The answer names the model that the caller asked for, prefix included.
            match prepared.to {
                "" if !client.is_empty() => w.edit(ReplyEditor::new(&ctx.caller_model, model, injected, short_names)),
                OPENAI => w.edit(ReplyEditor::new(&ctx.caller_model, model, false, [])),
                _ => {}
            }
            // Usage counts the model that the operator turned on, not the level variant that intact sent.
            let relay = Relay { ctx, connection: &conn.id, provider: &conn.provider, path: &prepared.path, served: &routed };
            if !prepared.to.is_empty() {
                let reply = Reply { tools: prepared.names.unwrap_or_default(), ..reply };
                let how = Translated { to: prepared.to, via: prepared.via, stream: request.stream, tools: prepared.tools, reply };
                self.relay_via(relay, w, answer, how, capture.take()).await;
            } else if prepared.collect && status < 400 {
                self.relay_collected(relay, w, answer, client, capture.take()).await;
            } else {
                self.relay_observed(relay, w, answer, capture.take()).await;
            }
            return w.end_edit().await;
        }
        if let Some(capture) = capture {
            capture.abort().await;
        }
        if tried { w.error(502, "all accounts failed").await } else { w.error(500, "no usable account").await }
    }

    /// Puts the request in the shape of the provider. A caller that already speaks it is passed through untouched.
    async fn prepare(self: &Arc<Self>, request: &mut Request<'_>, body: &Bytes, t: &Target<'_>) -> Result<Prepared, Refusal> {
        let ctx = &request.r.ctx;
        let client = request.client;
        let (want, want_path) = shape_for(t.p, t.model);
        let mut out = Prepared {
            path: request.r.var("path").to_owned(),
            send: body.clone(),
            to: "",
            via: "",
            collect: false,
            tools: ToolMetas::new(),
            names: None,
        };
        if client.is_empty() || want.is_empty() {
            return Ok(out);
        }
        if want == client && want == ANTIGRAVITY {
            // The envelope of the CLI keeps its own path and bytes. Only the project is the account's.
            let project = self.antigravity_project(ctx, t.conn, t.secret).await.map_err(Refusal::Account)?;
            let Some(send) = gojson::set_top_level_string(body, "project", &project) else {
                return Err(Refusal::Request("the Code Assist request names no project".into()));
            };
            // Code Assist knows only the level variants: a folded base answers 404, so the variant goes out.
            let named = if t.variant.is_empty() { None } else { gojson::set_top_level_string(&send, "model", t.variant) };
            out.send = named.unwrap_or(send).into();
            return Ok(out);
        }
        if want == client {
            want_path.clone_into(&mut out.path);
            // Codex answers only with a stream: ask for one, and fold it for the caller.
            if (t.p.stream_only || client == RESPONSES) && !request.stream {
                out.collect = into(with_stream(body, true), &mut out.send);
            }
            return Ok(out);
        }
        if client == ANTIGRAVITY {
            return Err(Refusal::Request("a Code Assist request reaches only an Antigravity account".into()));
        }
        (out.path, out.to, out.via) = (want_path.to_owned(), client, want);
        if want == ANTIGRAVITY {
            // The envelope names the project of the account, so it is built per account from the chat form.
            let (hub, names) = to_provider(body, client, OPENAI, &t.p.id, AnthropicOptions::default()).map_err(Refusal::Request)?;
            let inner = translate::openai_to_gemini(&hub, &*self.sigs, names.as_deref().unwrap_or(&ToolNames::default()))
                .map_err(Refusal::Request)?;
            out.send = self.antigravity_envelope(ctx, t.conn, t.secret, t.model, &inner).await.map_err(Refusal::Account)?.into();
            if client == RESPONSES {
                out.tools = translate::responses_tools(body, names.as_deref().unwrap_or(&ToolNames::default()));
            }
            // The tools of a Responses caller are keyed by the names that Gemini answers, so those stay as they come.
            out.names = match client {
                ANTHROPIC => names,
                OPENAI => Some(Arc::new(translate::gemini_cut_names(body))),
                _ => None,
            };
            return Ok(out);
        }
        let key = (want, t.p.id.clone());
        let (send, names) = match request.translated.get(&key) {
            Some(done) => done.clone(),
            None => {
                let options = if want == ANTHROPIC {
                    self.anthropic_options(ctx, &t.conn.provider, t.model).await
                } else {
                    AnthropicOptions::default()
                };
                let (send, names) = to_provider(body, client, want, &t.p.id, options).map_err(Refusal::Request)?;
                let done = (Bytes::from(send), names);
                request.translated.insert(key, done.clone());
                done
            }
        };
        if client == RESPONSES {
            out.tools = translate::responses_tools(body, names.as_deref().unwrap_or(&ToolNames::default()));
        }
        (out.send, out.names) = (send, names);
        // The relay folds the stream for a caller that asked for one body.
        if t.p.stream_only && !request.stream {
            into(with_stream(&out.send, true), &mut out.send);
        }
        Ok(out)
    }

    /// Sends a prepared request to its account, and sends it again when the refusal names something that intact can
    /// repair: the endpoint of a Copilot model, foreign reasoning, or an old token. `None` when no answer came.
    async fn ask(
        self: &Arc<Self>,
        request: &mut Request<'_>,
        body: &Bytes,
        t: &Target<'_>,
        mut prepared: Prepared,
    ) -> Option<(Answer, Prepared)> {
        let (r, id) = (request.r, &t.conn.id);
        let ctx = &r.ctx;
        let mut answer = self.send_prepared(r, t, &prepared, t.secret).await?;
        // Copilot answers some models only on /responses and says so with a 400.
        if t.p.exchange == "copilot" && answer.status == 400 && !request.client.is_empty() && prepared.path != "responses" {
            let (refusal, _) = answer.read_some(64 << 10).await;
            let only_responses = is_responses_only(&refusal);
            answer.with_body(refusal);
            if only_responses {
                only_on_responses(t.model);
                match self.prepare(request, body, t).await {
                    Ok(again) => {
                        prepared = again;
                        prepared.send = self.filter_for(r, t.p, &t.conn.provider, &prepared.path, prepared.send).await;
                        answer = self.send_prepared(r, t, &prepared, t.secret).await?;
                    }
                    Err(Refusal::Account(err) | Refusal::Request(err)) => log!("connection {id}: responses retry: {err}"),
                }
            }
        }
        // Reasoning that another ChatGPT account encrypted (the thread moved to this account) is refused on every turn.
        // So the turn goes to this account once more, without it.
        if request.client == RESPONSES
            && prepared.to.is_empty()
            && refuses_encrypted_reasoning(ctx, &mut answer, &prepared.send, request.stream).await
            && let Some(stripped) = without_encrypted_reasoning(&prepared.send)
        {
            let whole = std::mem::replace(&mut prepared.send, stripped.into());
            match self.send_prepared(r, t, &prepared, t.secret).await {
                Some(retry) => answer = retry,
                None => prepared.send = whole,
            }
        }
        if answer.status == 401 && !t.p.exchange.is_empty() {
            self.drop_exchanged(id);
            let secret = self.secret_for(ctx, id).await.unwrap_or_default();
            if let Ok(fresh) = self.exchanged(ctx, t.p, id, secret).await {
                answer = self.send_prepared(r, t, &prepared, &fresh).await?;
            }
        }
        if answer.status == 401
            && self.is_oauth(id).await
            && let Some(mut fresh) = self.force_refresh(ctx, id, t.sign_in).await
        {
            // The upstream of Copilot wants the exchanged bearer, not the renewed OAuth token.
            if !t.p.exchange.is_empty() {
                self.drop_exchanged(id);
                fresh = self.exchanged(ctx, t.p, id, fresh.clone()).await.unwrap_or(fresh);
            }
            answer = self.send_prepared(r, t, &prepared, &fresh).await?;
        }
        Some((answer, prepared))
    }

    async fn send_prepared(self: &Arc<Self>, r: &Req, t: &Target<'_>, prepared: &Prepared, secret: &str) -> Option<Answer> {
        // The caller's query goes along only in the caller's own shape: elsewhere it means nothing, or breaks the query
        // of the path (?alt=sse).
        let query = if prepared.to.is_empty() { &r.query } else { "" };
        let out = Outgoing { r, query, provider: t.p, connection: t.conn, path: &prepared.path, model: t.model };
        match self.send_logged(&out, secret, &prepared.send).await {
            Ok(answer) => Some(answer),
            Err(err) => {
                log!("connection {}: {err}", t.conn.id);
                None
            }
        }
    }

    /// Folds the stream of a provider that only streams into the one body that the caller asked for.
    async fn relay_collected(&self, relay: Relay<'_>, w: &mut Writer, answer: Answer, client: &str, capture: Option<Capture>) {
        let mut memory = Writer::memory();
        self.relay_observed(relay, &mut memory, answer, capture).await;
        let collected = if client == RESPONSES {
            translate::collect_responses_stream(memory.body())
        } else {
            let body = translate::collect_openai_stream(memory.body());
            if is_error_body(&body) {
                Err(format!("the provider streamed an error: {}", first_line(&String::from_utf8_lossy(&body))))
            } else {
                Ok(body)
            }
        };
        match collected {
            Err(reason) => w.error(502, &reason).await,
            Ok(body) => {
                w.set("Content-Type", "application/json");
                let _ = w.write(&body).await;
            }
        }
    }

    /// Applies the request rules of the provider, then the blacklist, which runs last on the exact bytes that the
    /// provider gets. A Bifrost caller (the provider's own client) skips both: the blacklist exists for the others.
    pub async fn filter_for(&self, r: &Req, p: &Provider, provider: &str, path: &str, mut body: Bytes) -> Bytes {
        if !p.bifrost(&r.header("User-Agent")) {
            into(adjust_for_provider(p, &body), &mut body);
            into(filter::apply(&body, &self.rules_for(provider).await), &mut body);
        }
        // Last, so a block that a filter cut to nothing goes too. A blank block costs a Bifrost caller a 400 as well,
        // and a clean body keeps its bytes.
        if matches!(path, "messages" | "v1/messages") {
            into(translate::without_blank_text(&body), &mut body);
            into(translate::without_unsigned_thinking(&body), &mut body);
            into(translate::without_nameless_tool_use(&body), &mut body);
        }
        // Mistral refuses the whole request when an assistant message carries reasoning_content.
        if matches!(path, "chat/completions" | "v1/chat/completions" | "") && provider == "mistral" {
            into(translate::without_reasoning_content(&body), &mut body);
        }
        body
    }
}

/// Whether an account refuses the encrypted reasoning of a request. The refusal comes as a 400, or as the first event
/// of a 200 stream, which is read before the caller gets a header.
async fn refuses_encrypted_reasoning(ctx: &Ctx, answer: &mut Answer, sent: &[u8], stream: bool) -> bool {
    if answer.status == 400 {
        let (refusal, _) = answer.read_some(64 << 10).await;
        let refused = contains(&refusal, b"invalid_encrypted_content");
        answer.with_body(refusal);
        return refused;
    }
    if !stream || answer.status >= 300 || without_encrypted_reasoning(sent).is_none() {
        return false;
    }
    let head = first_sse_event(ctx, answer, 64 << 10).await;
    let refused = is_encrypted_content_refusal(&head);
    answer.put_back(head);
    refused
}

/// Drops from a Responses input the reasoning items that carry encrypted_content. The whole item goes, not the field:
/// under store:false a reasoning item without its content is looked up by id, and that fails. `None` when nothing
/// changes, or when nothing would be left: an empty input is another turn.
fn without_encrypted_reasoning(body: &[u8]) -> Option<Vec<u8>> {
    #[derive(Deserialize)]
    struct Head {
        #[serde(rename = "type", default)]
        kind: String,
        encrypted_content: Option<Raw>,
    }
    let range = gojson::top_level_value(body, "input")?;
    let items: Vec<Raw> = gojson::parse_as(&body[range.clone()]).ok()?;
    let foreign =
        |item: &&Raw| gojson::parse_as::<Head>(item.get().as_bytes()).is_ok_and(|h| h.kind == "reasoning" && h.encrypted_content.is_some());
    let kept: Vec<&Raw> = items.iter().filter(|item| !foreign(item)).collect();
    (!kept.is_empty() && kept.len() < items.len()).then(|| gojson::splice(body, range, &gojson::marshal(&kept)))
}

/// How long comment frames are held back from the caller while the first event is awaited.
const COMMENT_WAIT: Duration = Duration::from_secs(10);

/// Reads up to the end of the first event of a stream, `max` bytes or a little more, past comment frames (": ping").
/// Past [`COMMENT_WAIT`] it no longer skips them, but it finishes a frame that it has begun. It returns every byte
/// that it read.
async fn first_sse_event(ctx: &Ctx, answer: &mut Answer, max: usize) -> Vec<u8> {
    let deadline = Instant::now() + COMMENT_WAIT;
    let mut head = Vec::new();
    let mut from = 0;
    while head.len() < max {
        if let Some((start, end)) = frame_end(&head[from..], false) {
            if !is_comment(&head[from..from + start]) {
                break;
            }
            from += end;
            continue;
        }
        // A frame is a comment only once its blank line is read, so it stops only between two frames.
        if from > 0 && from == head.len() && Instant::now() > deadline {
            break;
        }
        match ctx.run(answer.chunk()).await {
            Ok(Some(bytes)) => head.extend_from_slice(&bytes),
            _ => break,
        }
    }
    head
}

/// Whether every line of an SSE frame is a comment.
fn is_comment(frame: &[u8]) -> bool {
    sse_lines(frame).all(|line| line.first().is_none_or(|c| *c == b':'))
}

/// Whether the first event is an error, or a failed response, for invalid_encrypted_content.
fn is_encrypted_content_refusal(mut head: &[u8]) -> bool {
    while let Some((start, end)) = frame_end(head, true) {
        if !is_comment(&head[..start]) {
            head = &head[..start];
            break;
        }
        head = &head[end..];
    }
    contains(head, b"invalid_encrypted_content")
        && sse_lines(head).filter_map(|line| line.strip_prefix(b"data:")).any(|data| {
            let event = gojson::parse(data).unwrap_or_default();
            matches!(text(&event["type"]), "error" | "response.failed")
        })
}

/// Copilot's refusal of a model on /chat/completions.
fn is_responses_only(refusal: &[u8]) -> bool {
    contains(refusal, b"not accessible via the /chat/completions endpoint") || contains(refusal, b"The requested model is not supported")
}

#[cfg(test)]
mod tests {
    use super::*;
    use hyper::header::HeaderMap;

    #[test]
    fn foreign_reasoning_leaves_the_input() {
        let strip = |body: &str| without_encrypted_reasoning(body.as_bytes()).map(|b| String::from_utf8(b).unwrap());
        let body = r#"{"model": "m", "input": [{"type":"reasoning","encrypted_content":"x"}, {"type":"message", "n":1.0}], "z":1}"#;
        assert_eq!(strip(body).as_deref(), Some(r#"{"model": "m", "input": [{"type":"message","n":1.0}], "z":1}"#));
        for body in [
            r#"{"input":[{"type":"reasoning","encrypted_content":"x"}]}"#,
            r#"{"input":[{"type":"reasoning","encrypted_content":null},{}]}"#,
            r#"{"input":"text"}"#,
            "{}",
        ] {
            assert_eq!(strip(body), None, "{body}");
        }
    }

    #[test]
    fn a_refusal_is_read_from_the_first_event() {
        for (head, want) in [
            (": ping\n\nevent: error\ndata: {\"type\":\"error\",\"code\":\"invalid_encrypted_content\"}\n\n", true),
            ("data: {\"type\":\"response.failed\",\"e\":\"invalid_encrypted_content\"}", true),
            ("data: {\"type\":\"response.created\",\"e\":\"invalid_encrypted_content\"}\n\n", false),
            ("data: {\"type\":\"response.created\"}\n\ndata: {\"type\":\"error\",\"code\":\"invalid_encrypted_content\"}\n\n", false),
        ] {
            assert_eq!(is_encrypted_content_refusal(head.as_bytes()), want, "{head}");
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn comments_before_the_first_event_are_read_past() {
        let ctx = Ctx::default();
        let mut answer = Answer::of(200, HeaderMap::new(), "");
        for piece in ["data: 2\n\n", "\ndata: 1\n\n", "\n", ": pi", ": ping\n\n"] {
            answer.put_back(piece);
        }
        assert_eq!(first_sse_event(&ctx, &mut answer, 1000).await, b": ping\n\n: pi\n\ndata: 1\n\n");
        assert_eq!(answer.chunk().await.unwrap().unwrap(), "data: 2\n\n");
    }
}
