//! One request to one account, and the relay of its answer: the bytes go to the caller as they come, and a
//! bounded copy stays behind for the usage counters and the drift observer.

use std::collections::HashMap;
use std::io::Read;

use bytes::Bytes;
use hyper::header::HeaderMap;
use serde_json::{Value, json};

use super::Api;
use super::cachetrace::{self, Sent};
use super::catalog::body_model;
use super::ctx::Ctx;
use super::drift::watched;
use super::echo::{frame_end, sse_lines};
use super::http::{Req, Writer};
use super::timezone::usage_day;
use intact_contract::{Capture, drift};
use intact_core::gojson::{self, Raw, text};
use intact_core::log;
use intact_core::net::{self, Answer, Call, STREAM};
use intact_core::util::{sha256, uuid, uuid_of};
use intact_parts::filter;
use intact_parts::provider::{self, Provider};
use intact_parts::usage;
use intact_store::Connection;

/// Headers of a single hop. They must not be forwarded.
fn hop_by_hop(name: &str) -> bool {
    matches!(
        name,
        "connection" | "keep-alive" | "proxy-authenticate" | "proxy-authorization" | "te" | "trailer" | "transfer-encoding" | "upgrade"
    )
}

/// A header that a proxy in front of intact adds (cloudflared, a load balancer) or that a browser carries. It
/// names the person behind the request, so it never reaches a provider.
fn proxy_added(name: &str) -> bool {
    matches!(name, "cdn-loop" | "forwarded" | "x-real-ip" | "true-client-ip" | "cookie")
        || name.starts_with("cf-")
        || name.starts_with("x-forwarded-")
}

/// Authorization and X-Api-Key carry intact's own token, which must never reach a provider: the credential of
/// the account takes their place.
fn stays_here(name: &str) -> bool {
    hop_by_hop(name)
        || proxy_added(name)
        || matches!(name, "authorization" | "x-api-key" | "host" | "accept-encoding" | "content-length" | "x-intact-trace")
}

/// One id per /v1 call. An upstream's own id replaces it when the answer is relayed, so a ticket to the provider
/// can still quote it.
pub const REQUEST_ID_HEADERS: [&str; 2] = ["request-id", "x-request-id"];

// ---------- the request ----------

/// One request to one account.
#[derive(Clone, Copy)]
pub struct Outgoing<'a> {
    pub r: &'a Req,
    /// The caller's own query. "" for a translated request: it reaches an API of another shape, where that query
    /// means nothing.
    pub query: &'a str,
    pub provider: &'a Provider,
    pub connection: &'a Connection,
    pub path: &'a str,
    pub model: &'a str,
}

impl Outgoing<'_> {
    /// The caller is the provider's own client: intact changes only the credential.
    pub fn is_bifrost(&self) -> bool {
        self.provider.bifrost(&self.r.header("User-Agent"))
    }
}

/// Adds the values that a list lacks. It keeps the caller's order and drops empty entries.
fn with_betas(list: &str, need: &[String]) -> String {
    let mut all: Vec<&str> = list.split(',').map(str::trim).filter(|b| !b.is_empty()).collect();
    for beta in need {
        if !all.contains(&beta.as_str()) {
            all.push(beta);
        }
    }
    all.join(",")
}

fn joined(headers: &HeaderMap, name: &str) -> String {
    let all: Vec<_> = headers.get_all(name).iter().map(|v| String::from_utf8_lossy(v.as_bytes())).collect();
    all.join(",")
}

impl Api {
    /// Builds the upstream request: the target, the caller's headers minus those of this hop, the identity and
    /// the defaults of the provider, and the stored credential. Accept-Encoding is identity, so the usage tap
    /// reads plain bytes.
    async fn new_outbound(&self, o: &Outgoing<'_>, secret: &str) -> Call {
        let Outgoing { r, provider: p, .. } = *o;
        let id = &o.connection.provider;
        let base = self.overridden(id).unwrap_or_else(|| p.base_url.clone());
        let query = if o.query.is_empty() { String::new() } else { format!("?{}", o.query) };
        let mut call = Call::new(r.method.clone(), format!("{base}/{}{query}", o.path)).bound(STREAM);
        let out = &mut call.headers;
        for (name, value) in &r.headers {
            if !stays_here(name.as_str()) {
                out.append(name, value.clone());
            }
        }
        net::set_header(out, "Accept-Encoding", "identity");
        let betas = |out: &mut HeaderMap| {
            // An empty list is no header at all, or the request carries a header that its client never sends.
            let betas = with_betas(&joined(out, "Anthropic-Beta"), &p.credential_beta);
            if !betas.is_empty() {
                net::set_header(out, "Anthropic-Beta", &betas);
            }
        };
        let credential = |out: &mut HeaderMap| {
            if !p.auth_header.is_empty() {
                net::set_header(out, &p.auth_header, &format!("{}{secret}", p.auth_prefix));
            }
        };
        if o.is_bifrost() {
            betas(out);
            credential(out);
            return call;
        }
        for (name, value) in &p.defaults {
            if net::header(out, name).is_empty() {
                net::set_header(out, name, value);
            }
        }
        // A caller's own beta list keeps the default out, but not what the credential needs.
        if !p.credential_beta.is_empty() {
            betas(out);
        }
        if !p.request_id_header.is_empty() {
            net::set_header(out, &p.request_id_header, &uuid());
        }
        if !p.account_header.is_empty() {
            let account = chatgpt_account_id(secret);
            if !account.is_empty() {
                net::set_header(out, &p.account_header, &account);
            }
        }
        if !p.session_header.is_empty() && net::header(out, &p.session_header).is_empty() {
            // Stable per provider and credential, so the upstream keeps its prompt cache across the calls of a
            // conversation.
            let hash = sha256(format!("{id}\0{secret}").as_bytes());
            net::set_header(out, &p.session_header, &uuid_of(hash[..16].try_into().expect("16 bytes")));
        }
        // Header filters run after the defaults, so they can drop them. The credential is never dropped.
        let auth = filter::canonical_header_key(&p.auth_header);
        for header in filter::headers(&self.rules_for(id).await) {
            if header != auth {
                out.remove(header.as_str());
            }
        }
        // The identity wins over the caller's headers and over the header filters.
        for (name, value) in &p.identity {
            net::set_header(out, name, value);
        }
        credential(out);
        call
    }

    /// Drops the beta of the 1M context for a model whose window, from the model list of the provider, is
    /// smaller: Anthropic refuses the whole request for it. An unknown window keeps the flag.
    fn fit_long_context_beta(&self, headers: &mut HeaderMap, provider: &str, body: &[u8]) {
        let beta = net::header(headers, "Anthropic-Beta");
        if !beta.contains("context-1m-") {
            return;
        }
        let model = body_model(body).unwrap_or_default();
        let input = self.cat.get(provider).and_then(|entry| entry.info.get(&model).map(|info| info.input)).unwrap_or(0);
        if input == 0 || input >= 1_000_000 {
            return;
        }
        let keep: Vec<&str> = beta.split(',').filter(|b| !b.trim().starts_with("context-1m-")).collect();
        net::set_header(headers, "Anthropic-Beta", &keep.join(","));
    }

    /// Builds and sends one upstream request. The wait for the headers and the gap between two reads are
    /// bounded, never the whole call: a stream that keeps sending must reach the caller whole.
    pub async fn send(&self, o: &Outgoing<'_>, secret: &str, body: Bytes) -> Result<Answer, String> {
        let mut call = self.new_outbound(o, secret).await;
        if !o.is_bifrost() {
            self.fit_long_context_beta(&mut call.headers, &o.connection.provider, &body);
        }
        call.body = body;
        let sent = Sent::of(&call);
        let mut answer = o.r.ctx.run(call.send()).await?;
        if let Some(sent) = sent {
            answer.extensions.insert(sent);
        }
        Ok(answer)
    }

    pub async fn connection(&self, id: &str) -> Option<Connection> {
        let id = id.to_owned();
        self.store.run(move |db| db.list_connections()).await.ok()?.into_iter().find(|c| c.id == id)
    }

    /// The test server that replaces the upstream of a provider. `None` in production.
    pub fn overridden(&self, provider: &str) -> Option<String> {
        if self.base_override.is_empty() { None } else { self.base_override.get(&provider::base(provider)).cloned() }
    }
}

/// The ChatGPT account id in an OpenAI access token, a JWT.
pub fn chatgpt_account_id(token: &str) -> String {
    use base64::Engine;
    let parts: Vec<&str> = token.split('.').collect();
    let [_, claims, _] = parts[..] else { return String::new() };
    let claims = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(claims).unwrap_or_default();
    let claims = gojson::parse(&claims).unwrap_or(Value::Null);
    text(&claims["https://api.openai.com/auth"]["chatgpt_account_id"]).to_owned()
}

// ---------- the answer ----------

/// Which answer is relayed, for the counters and the observers.
#[derive(Clone, Copy)]
pub struct Relay<'a> {
    pub ctx: &'a Ctx,
    pub connection: &'a str,
    pub provider: &'a str,
    pub path: &'a str,
    /// The model that intact routed: a provider can answer under the name of a variant.
    pub served: &'a str,
}

/// Copies the headers of an answer, except those that `skip` names.
pub fn copy_headers(w: &mut Writer, answer: &Answer, skip: &[&str]) {
    for name in answer.headers.keys() {
        if hop_by_hop(name.as_str()) || skip.contains(&name.as_str()) {
            continue;
        }
        if REQUEST_ID_HEADERS.contains(&name.as_str()) {
            w.headers.remove(name);
        }
        for value in answer.headers.get_all(name) {
            w.headers.append(name, value.clone());
        }
    }
}

/// Tells a stream from a whole body, by its header or by its content: Codex labels its stream application/json.
pub fn is_event_stream(answer: &Answer, body: &[u8]) -> bool {
    answer.header("Content-Type").contains("event-stream") || body.starts_with(b"event:") || body.starts_with(b"data:")
}

impl Api {
    /// Relays an answer as it is and shows it to the drift observer.
    pub async fn relay_observed(&self, relay: Relay<'_>, w: &mut Writer, mut answer: Answer, mut capture: Option<Capture>) {
        self.rate.capture(relay.connection, &answer.headers);
        copy_headers(w, &answer, &[]);
        w.write_header(answer.status);
        let (tapped, complete) = stream_body(relay.ctx, w, &mut answer, capture.as_mut()).await;
        let sse = is_event_stream(&answer, &tapped);
        if let Some(capture) = capture {
            capture.seal(sse, complete).await;
        }
        let encoding = answer.header("Content-Encoding");
        self.record_usage(relay, &answer, &tapped, &encoding).await;
        if answer.status < 300 && encoding.is_empty() && watched(relay.provider) {
            self.drift.observe(drift::RESPONSE, relay.provider, relay.path, tapped.into(), sse);
        }
    }

    /// Reads the token counts out of an answer that the caller already has and adds them to the counter of the
    /// day. A body without usage adds no row. A caller that accepts gzip gets the bytes of the upstream, and the
    /// counter unpacks its own copy.
    pub async fn record_usage(&self, relay: Relay<'_>, answer: &Answer, body: &[u8], encoding: &str) {
        let plain;
        let body = if encoding == "gzip" {
            let Some(unpacked) = gunzip(body) else { return };
            plain = unpacked;
            &plain
        } else {
            body
        };
        let mut counts = usage::parse(body);
        if !counts.found {
            return;
        }
        cachetrace::trace(&relay, answer, &counts);
        if !relay.served.is_empty() {
            counts.model = relay.served.to_owned();
        }
        let (day, connection, key) = (usage_day(jiff::Timestamp::now()), relay.connection.to_owned(), relay.ctx.principal.key_id.clone());
        let store = self.store.run(move |db| {
            let usage::Counts { model, input_tokens: input, output_tokens: output, cached_tokens: cached, .. } = &counts;
            // A failure must not touch the request that the caller already has, but a fault of the store must show.
            if let Err(err) = db.add_usage(&day, &connection, model, *input, *output, *cached) {
                log!("record usage for connection {connection}: {err}");
            }
            if !key.is_empty()
                && let Err(err) = db.add_key_usage(&day, &key, model, *input, *output, *cached)
            {
                log!("record usage for api key {key}: {err}");
            }
        });
        store.await;
    }
}

/// Unpacks a gzip body, up to the size of a whole tap.
fn gunzip(body: &[u8]) -> Option<Vec<u8>> {
    let mut plain = Vec::new();
    flate2::read::MultiGzDecoder::new(body).take((TAP_HEAD + TAP_TAIL) as u64).read_to_end(&mut plain).ok()?;
    Some(plain)
}

/// Copies the upstream body to the caller and flushes each chunk as it arrives. It returns the bounded copy, and
/// whether both sides reached a clean end.
async fn stream_body(ctx: &Ctx, w: &mut Writer, answer: &mut Answer, mut capture: Option<&mut Capture>) -> (Vec<u8>, bool) {
    let mut tap = RespTap::default();
    let error = loop {
        match ctx.run(answer.chunk()).await {
            Ok(Some(chunk)) => {
                if let Some(capture) = capture.as_deref_mut() {
                    capture.write_resp(&chunk);
                }
                if w.write(&chunk).await.is_err() {
                    return (tap.into_bytes(), false);
                }
                tap.write(&chunk);
                if w.flush().await.is_err() {
                    return (tap.into_bytes(), false);
                }
            }
            Ok(None) => break None,
            Err(error) => {
                log!("upstream stream ended early: {error}");
                break Some(error);
            }
        }
    };
    // Even a partial frame left at the end can name the protocol. A terminal is only taken from a closed frame.
    tap.note_partial();
    if !(tap.protocol && !tap.terminal && is_event_stream(answer, &tap.head)) {
        return (tap.into_bytes(), error.is_none());
    }
    let message = match &error {
        None => "upstream stream ended without a terminal event".to_owned(),
        Some(error) => format!("upstream stream ended early: {error}"),
    };
    let body = gojson::marshal_string(&json!({"type": "error", "error": {"type": "api_error", "message": message}}));
    // The error starts at a delimiter, so it is not glued to a half frame of the upstream.
    let lead = if w.end_pending().await { "" } else { "\n\n" };
    let frame = format!("{lead}event: error\ndata: {body}\n\n");
    if w.write(frame.as_bytes()).await.is_ok() {
        let _ = w.flush().await;
        tap.record(frame.as_bytes());
    }
    (tap.into_bytes(), false)
}

// ---------- the tap ----------

/// A stream carries its usage at the tail (the last chunk of OpenAI, message_delta of Anthropic), while the input
/// count of Anthropic sits near the head. So the tap keeps both ends and drops the middle, which bounds its memory.
pub const TAP_HEAD: usize = 1 << 20;
pub const TAP_TAIL: usize = 256 << 10;
const WATCH_LIMIT: usize = 16 << 10;

#[derive(Default)]
pub struct RespTap {
    pub head: Vec<u8>,
    /// What came after the head, at least the last [`TAP_TAIL`] bytes of it.
    tail: Vec<u8>,
    /// The bytes since the last end of a frame.
    line: Vec<u8>,
    /// A frame of a protocol that intact knows was seen.
    pub protocol: bool,
    /// A closed frame ended the stream. A bare "event:" line cannot fake it.
    pub terminal: bool,
}

fn keep_last(all: &mut Vec<u8>, limit: usize) {
    all.drain(..all.len().saturating_sub(limit));
}

impl RespTap {
    pub fn write(&mut self, bytes: &[u8]) {
        self.record(bytes);
        self.line.extend_from_slice(bytes);
        let mut line = std::mem::take(&mut self.line);
        let mut done = 0;
        while let Some((start, end)) = frame_end(&line[done..], false) {
            self.note_frame(&line[done..done + start], true);
            done += end;
        }
        line.drain(..done);
        keep_last(&mut line, WATCH_LIMIT);
        self.line = line;
    }

    /// Records bytes that intact added itself. They are no event of the upstream.
    fn record(&mut self, bytes: &[u8]) {
        let (head, rest) = bytes.split_at(bytes.len().min(TAP_HEAD - self.head.len()));
        self.head.extend_from_slice(head);
        self.tail.extend_from_slice(rest);
        if self.tail.len() > 2 * TAP_TAIL {
            keep_last(&mut self.tail, TAP_TAIL);
        }
    }

    /// Reads the tail that is left at the end. A last lone CR is held back while bytes still arrive, so the frames
    /// that it closed come first. What is still open is a partial frame.
    pub fn note_partial(&mut self) {
        let mut line = std::mem::take(&mut self.line);
        while let Some((start, end)) = frame_end(&line, true) {
            self.note_frame(&line[..start], true);
            line.drain(..end);
        }
        if !line.is_empty() {
            self.note_frame(&line, false);
        }
    }

    /// Reads one frame. Only the top-level fields count, so a tool argument with {"type":"message_stop"} cannot
    /// fake the end.
    fn note_frame(&mut self, frame: &[u8], closed: bool) {
        let (mut event, mut data) = (&b""[..], Vec::new());
        for line in sse_lines(frame).map(<[u8]>::trim_ascii) {
            if let Some(name) = line.strip_prefix(b"event:") {
                event = name.trim_ascii();
            } else if let Some(part) = line.strip_prefix(b"data:") {
                data.push(part.trim_ascii());
            }
        }
        if data.is_empty() {
            return; // a lone "event:" line is no finished event
        }
        if data.contains(&&b"[DONE]"[..]) {
            self.protocol = true;
            self.terminal |= closed;
            return;
        }
        let joined;
        let data = if let [one] = data[..] {
            one
        } else {
            joined = data.join(&b'\n');
            &joined
        };
        if let Ok(top) = gojson::parse_as::<HashMap<String, Raw>>(data) {
            self.protocol |= top.contains_key("choices");
            if let Some(kind) = top.get("type").and_then(|kind| gojson::parse_as::<String>(kind.get().as_bytes()).ok()) {
                self.note_type(kind.as_bytes(), closed);
            }
        }
        self.note_type(event, closed);
    }

    fn note_type(&mut self, name: &[u8], closed: bool) {
        let ends = matches!(name, b"message_stop" | b"response.completed" | b"response.failed" | b"response.incomplete" | b"error");
        self.terminal |= ends && closed;
        self.protocol |= ends
            || matches!(
                name,
                b"message_start"
                    | b"message_delta"
                    | b"content_block_start"
                    | b"content_block_delta"
                    | b"response.created"
                    | b"response.in_progress"
                    | b"response.output_item.added"
                    | b"response.output_item.done"
            );
    }

    /// The whole body when it fits in the head. Otherwise the head and the last bytes, joined with a line break: a
    /// line cut by the gap does not parse and is skipped, and usage is a whole line at one end.
    pub fn into_bytes(self) -> Vec<u8> {
        let Self { mut head, mut tail, .. } = self;
        if tail.is_empty() {
            return head;
        }
        keep_last(&mut tail, TAP_TAIL);
        let from = head.len() - (TAP_TAIL - tail.len()).min(head.len());
        let end = head.len();
        head.push(b'\n');
        head.extend_from_within(from..end);
        head.extend_from_slice(&tail);
        head
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tapped(text: &[u8], piece: usize) -> RespTap {
        let mut tap = RespTap::default();
        for bytes in text.chunks(piece) {
            tap.write(bytes);
        }
        tap.note_partial();
        tap
    }

    #[test]
    fn a_stream_is_finished_only_by_a_closed_frame() {
        for (text, protocol, terminal) in [
            ("data: {\"choices\":[]}\n\n", true, false),
            ("data: {\"choices\":[]}\n\ndata: [DONE]\n\n", true, true),
            ("data: {\"choices\":[]}\n\ndata: [DONE]", true, false),
            ("event: message_stop\n\n", false, false),
            ("event: message_stop\r\ndata: {}\r\n\r\n", true, true),
            ("event: x\rdata: {\"type\":\"message_stop\"}\r\r", true, true),
            ("data: {\"type\":\"x\",\"input\":{\"type\":\"message_stop\"}}\n\n", false, false),
            ("data: {\"type\":\ndata: \"error\"}\n\n", true, true),
            ("{\"choices\":[]}", false, false),
        ] {
            for piece in [1, 3, 1000] {
                let tap = tapped(text.as_bytes(), piece);
                assert_eq!((tap.protocol, tap.terminal), (protocol, terminal), "{text:?} by {piece}");
                assert_eq!(tap.into_bytes(), text.as_bytes());
            }
        }
    }

    #[test]
    fn a_long_body_keeps_its_two_ends() {
        let body: Vec<u8> = (0..TAP_HEAD + 100).map(|i| b'a' + (i % 23) as u8).collect();
        for piece in [999, 32 << 10] {
            let kept = tapped(&body, piece).into_bytes();
            assert_eq!(kept.len(), TAP_HEAD + 1 + TAP_TAIL);
            assert!(
                kept[..TAP_HEAD] == body[..TAP_HEAD] && kept[TAP_HEAD] == b'\n' && kept[TAP_HEAD + 1..] == body[body.len() - TAP_TAIL..]
            );
        }
        let body = vec![b'x'; TAP_HEAD + 3 * TAP_TAIL];
        assert_eq!(tapped(&body, 5000).into_bytes().len(), TAP_HEAD + 1 + TAP_TAIL);
    }

    #[test]
    fn betas_are_added_once() {
        let need = ["b".to_owned(), "c".to_owned()];
        assert_eq!(with_betas("a, b,,", &need), "a,b,c");
        assert_eq!(with_betas("", &[]), "");
    }

    #[test]
    fn an_account_id_is_read_from_the_token() {
        use base64::Engine;
        let claims =
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(r#"{"https://api.openai.com/auth":{"chatgpt_account_id":"acc"}}"#);
        assert_eq!(chatgpt_account_id(&format!("h.{claims}.s")), "acc");
        assert_eq!(chatgpt_account_id("h.x.s") + &chatgpt_account_id("key"), "");
    }
}
