//! A request and the writer of its answer, with the rules of Go's net/http that the handlers rely on.

use std::net::SocketAddr;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Instant;

use bytes::Bytes;
use http_body_util::BodyExt;
use hyper::body::{Frame, Incoming};
use hyper::header::{CONTENT_ENCODING, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue};
use hyper::{Method, Response, StatusCode};
use serde::Serialize;
use serde::de::DeserializeOwned;
use tokio::sync::{mpsc, oneshot};

use super::ctx::{Ctx, Token};
use super::echo::ReplyEditor;
use intact_core::gojson;
use intact_core::net::{self, Body, full};

// ---------- the request ----------

pub enum BodyIn {
    Net(Incoming),
    Bytes(Bytes),
}

pub struct Req {
    pub method: Method,
    /// The decoded path.
    pub path: String,
    /// The text after the `?`.
    pub query: String,
    pub headers: HeaderMap,
    pub host: String,
    pub remote: Option<SocketAddr>,
    pub vars: Vec<(&'static str, String)>,
    pub body: BodyIn,
    pub ctx: Ctx,
}

pub enum BodyError {
    TooBig,
    Broken,
}

impl Req {
    /// A request that intact makes to itself.
    pub fn internal(ctx: Ctx, path: &str, body: impl Into<Bytes>) -> Self {
        let mut headers = HeaderMap::new();
        net::set_header(&mut headers, "Content-Type", "application/json");
        let mut vars = Vec::new();
        if let Some(rest) = path.strip_prefix("/v1/") {
            vars.push(("path", rest.to_owned()));
        }
        Self {
            method: Method::POST,
            path: path.to_owned(),
            query: String::new(),
            headers,
            host: "example.com".into(),
            remote: None,
            vars,
            body: BodyIn::Bytes(body.into()),
            ctx,
        }
    }

    pub fn header(&self, name: &str) -> String {
        net::header(&self.headers, name)
    }

    /// `r.PathValue(name)`.
    pub fn var(&self, name: &str) -> &str {
        self.vars.iter().find(|(n, _)| *n == name).map_or("", |(_, v)| v)
    }

    /// `r.URL.Query().Get(name)`.
    pub fn query_value(&self, name: &str) -> String {
        url::form_urlencoded::parse(self.query.as_bytes()).find(|(k, _)| k == name).map(|(_, v)| v.into_owned()).unwrap_or_default()
    }

    /// `r.Cookie(name)`.
    pub fn cookie(&self, name: &str) -> Option<String> {
        let all = self.headers.get_all(hyper::header::COOKIE);
        all.iter().filter_map(|v| v.to_str().ok()).flat_map(|v| v.split(';')).find_map(|pair| {
            let (key, value) = pair.trim().split_once('=')?;
            (key == name).then(|| value.trim_matches('"').to_owned())
        })
    }

    /// `json.NewDecoder(io.LimitReader(r.Body, limit)).Decode(&v)`: the first value of the body.
    pub async fn read_json<T: DeserializeOwned>(&mut self, limit: usize) -> Option<T> {
        let body = self.read_body(limit).await.ok()?;
        gojson::parse_first(&body).ok()
    }

    /// Reads the whole body, once. A second read gives an empty one.
    pub async fn read_body(&mut self, limit: usize) -> Result<Bytes, BodyError> {
        let mut body = match std::mem::replace(&mut self.body, BodyIn::Bytes(Bytes::new())) {
            BodyIn::Net(body) => body,
            BodyIn::Bytes(all) if all.len() > limit => return Err(BodyError::TooBig),
            BodyIn::Bytes(all) => return Ok(all),
        };
        let mut all = Vec::new();
        while let Some(frame) = body.frame().await {
            let Ok(data) = frame.map_err(|_| BodyError::Broken)?.into_data() else { continue };
            if all.len() + data.len() > limit {
                // The rest is read and dropped, so the client gets the answer and not a closed connection.
                tokio::spawn(async move { while let Some(Ok(_)) = body.frame().await {} });
                return Err(BodyError::TooBig);
            }
            all.extend_from_slice(&data);
        }
        Ok(all.into())
    }
}

// ---------- the answer ----------

/// The client went away, so nothing more can reach it.
#[derive(Debug, Clone, Copy)]
pub struct Gone;

impl std::fmt::Display for Gone {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("write: broken pipe")
    }
}

/// A body that the handler writes; an empty chunk is its end. The channel is short, so a slow client slows the
/// upstream down.
struct Piped {
    chunks: mpsc::Receiver<Bytes>,
    ended: bool,
    gone: Token,
}

impl hyper::body::Body for Piped {
    type Data = Bytes;
    type Error = std::io::Error;

    fn poll_frame(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, Self::Error>>> {
        match std::task::ready!(self.chunks.poll_recv(cx)) {
            Some(chunk) if !chunk.is_empty() => Poll::Ready(Some(Ok(Frame::data(chunk)))),
            end => {
                self.ended = true;
                // Without the empty chunk the handler panicked. A broken connection tells the client that the answer
                // is not whole.
                Poll::Ready(end.is_none().then(|| Err(std::io::Error::other("the handler stopped"))))
            }
        }
    }
}

impl Drop for Piped {
    fn drop(&mut self) {
        if !self.ended {
            self.gone.cancel();
        }
    }
}

enum Out {
    /// The head was not sent yet.
    Head(oneshot::Sender<Response<Body>>, Token),
    Pipe(mpsc::Sender<Bytes>),
    /// The answer of a call that intact makes to itself.
    Memory(Vec<u8>),
    Closed,
}

/// The most that waits for a flush.
const BUFFER: usize = 64 << 10;

pub struct Writer {
    pub headers: HeaderMap,
    /// 0 until the head is written.
    status: u16,
    out: Out,
    /// Written, and not flushed.
    buffer: Vec<u8>,
    editor: Option<ReplyEditor>,
    /// On /v1, the shape of the errors that the caller reads. "" elsewhere.
    pub shape: &'static str,
    pub header_at: Option<Instant>,
}

impl Writer {
    pub fn to_client(head: oneshot::Sender<Response<Body>>, gone: Token) -> Self {
        Self::with(Out::Head(head, gone))
    }

    /// Go's `httptest.NewRecorder()` and `recorder`.
    pub fn memory() -> Self {
        Self::with(Out::Memory(Vec::new()))
    }

    fn with(out: Out) -> Self {
        Self { headers: HeaderMap::new(), status: 0, out, buffer: Vec::new(), editor: None, shape: "", header_at: None }
    }

    /// Edits what is written from now on. Call [`Self::end_edit`] after the last write.
    pub fn edit(&mut self, editor: Option<ReplyEditor>) {
        self.editor = editor;
    }

    pub async fn end_edit(&mut self) {
        if let Some(mut editor) = self.editor.take() {
            let rest = editor.finish();
            let _ = self.write(&rest).await;
            let _ = self.flush().await;
        }
    }

    /// Closes a half event that the editor holds, so what comes next starts at its own delimiter. False when
    /// nothing edits this answer.
    pub async fn end_pending(&mut self) -> bool {
        let Some(rest) = self.editor.as_mut().map(ReplyEditor::end_pending) else { return false };
        let _ = self.put(&rest).await;
        let _ = self.flush().await;
        true
    }

    /// `w.Header().Set(name, value)`.
    pub fn set(&mut self, name: &str, value: &str) {
        net::set_header(&mut self.headers, name, value);
    }

    /// `w.Header().Add(name, value)`.
    pub fn add(&mut self, name: &str, value: &str) {
        if let (Ok(name), Ok(value)) = (HeaderName::try_from(name), HeaderValue::try_from(value)) {
            self.headers.append(name, value);
        }
    }

    /// `w.WriteHeader(status)`. The first call wins.
    pub fn write_header(&mut self, status: u16) {
        if self.status != 0 {
            return;
        }
        if let Some(editor) = &mut self.editor {
            editor.head(&mut self.headers);
        }
        self.status = status;
        self.header_at = Some(Instant::now());
    }

    /// The status, as a recorder reads it: 200 when none was written.
    pub fn status(&self) -> u16 {
        if self.status == 0 { 200 } else { self.status }
    }

    /// The body that a memory writer holds.
    pub fn body(&self) -> &[u8] {
        if let Out::Memory(all) = &self.out { all } else { &[] }
    }

    /// `w.Write(bytes)`: the head goes first, with 200 when none was written.
    pub async fn write(&mut self, bytes: &[u8]) -> Result<(), Gone> {
        self.write_header(200);
        match self.editor.as_mut().map(|editor| editor.write(bytes)) {
            Some(edited) => self.put(&edited).await,
            None => self.put(bytes).await,
        }
    }

    async fn put(&mut self, bytes: &[u8]) -> Result<(), Gone> {
        if let Out::Memory(all) = &mut self.out {
            all.extend_from_slice(bytes);
            return Ok(());
        }
        self.buffer.extend_from_slice(bytes);
        if self.buffer.len() >= BUFFER { self.flush().await } else { Ok(()) }
    }

    fn head(&mut self) -> Response<()> {
        let mut head = Response::new(());
        *head.status_mut() = StatusCode::from_u16(self.status()).unwrap_or(StatusCode::BAD_GATEWAY);
        // Go sniffs the type. No handler leaves it out for anything but a text.
        if !self.buffer.is_empty() && !self.headers.contains_key(CONTENT_TYPE) && !self.headers.contains_key(CONTENT_ENCODING) {
            self.headers.insert(CONTENT_TYPE, HeaderValue::from_static("text/plain; charset=utf-8"));
        }
        *head.headers_mut() = std::mem::take(&mut self.headers);
        head
    }

    /// Sends what is written. From the first flush the answer has no Content-Length.
    pub async fn flush(&mut self) -> Result<(), Gone> {
        self.write_header(200);
        if matches!(self.out, Out::Head(..)) {
            let head = self.head();
            let Out::Head(send, gone) = std::mem::replace(&mut self.out, Out::Closed) else { unreachable!() };
            let (pipe, chunks) = mpsc::channel(8);
            if send.send(head.map(|()| Piped { chunks, ended: false, gone }.boxed())).is_err() {
                return Err(Gone);
            }
            self.out = Out::Pipe(pipe);
        }
        let Out::Pipe(pipe) = &self.out else {
            return if matches!(self.out, Out::Closed) { Err(Gone) } else { Ok(()) };
        };
        if self.buffer.is_empty() {
            return if pipe.is_closed() { Err(Gone) } else { Ok(()) };
        }
        pipe.send(std::mem::take(&mut self.buffer).into()).await.map_err(|_| Gone)
    }

    /// The handler returned: what is left goes out, with a Content-Length when nothing was flushed before.
    pub async fn finish(mut self) {
        self.write_header(200);
        match std::mem::replace(&mut self.out, Out::Closed) {
            Out::Head(send, _) => {
                let body = std::mem::take(&mut self.buffer);
                let _ = send.send(self.head().map(|()| full(body)));
            }
            Out::Pipe(pipe) => {
                if !self.buffer.is_empty() {
                    let _ = pipe.send(std::mem::take(&mut self.buffer).into()).await;
                }
                let _ = pipe.send(Bytes::new()).await;
            }
            _ => {}
        }
    }

    // ---------- whole answers ----------

    /// `writeJSON(w, v)`: 200, the value and a line break, as `json.Encoder` writes it.
    pub async fn json<T: Serialize + ?Sized>(&mut self, value: &T) {
        self.json_status(200, value).await;
    }

    pub async fn json_status<T: Serialize + ?Sized>(&mut self, status: u16, value: &T) {
        self.set("Content-Type", "application/json");
        self.write_header(status);
        let mut body = gojson::marshal(value);
        body.push(b'\n');
        let _ = self.write(&body).await;
    }

    /// `http.Redirect` to an absolute path.
    pub async fn redirect(&mut self, method: &Method, status: u16, to: &str) {
        self.set("Location", to);
        let page = matches!(*method, Method::GET | Method::HEAD) && !self.headers.contains_key(CONTENT_TYPE);
        if page {
            self.set("Content-Type", "text/html; charset=utf-8");
        }
        self.write_header(status);
        if page {
            let text = StatusCode::from_u16(status).ok().and_then(|s| s.canonical_reason()).unwrap_or("");
            let to = to.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&#34;").replace('\'', "&#39;");
            let _ = self.write(format!("<a href=\"{to}\">{text}</a>.\n\n").as_bytes()).await;
        }
    }

    /// `http.Error(w, text, status)`.
    pub async fn plain_error(&mut self, status: u16, text: &str) {
        self.set("Content-Type", "text/plain; charset=utf-8");
        self.set("X-Content-Type-Options", "nosniff");
        self.write_header(status);
        let _ = self.write(format!("{text}\n").as_bytes()).await;
    }
}
