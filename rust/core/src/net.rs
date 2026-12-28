//! Outgoing calls: TCP over every address of a host, TLS, and one pooled client for HTTP/1.1 and HTTP/2.

use std::future::Future;
use std::io::{Error, ErrorKind};
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::header::{AUTHORIZATION, CONTENT_LENGTH, CONTENT_TYPE, COOKIE, HeaderMap, HeaderName, HeaderValue, LOCATION, USER_AGENT};
use hyper::{Method, Request, Uri};
use hyper_util::client::legacy;
use hyper_util::client::legacy::connect::{Connected, Connection};
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, ServerName};
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::Instant;
use tokio_rustls::rustls::{ClientConfig, RootCertStore, crypto};
use tokio_rustls::{TlsConnector, client::TlsStream};

use crate::gojson;
use crate::util::quote;

pub type Body = BoxBody<Bytes, Error>;

pub fn full(bytes: impl Into<Bytes>) -> Body {
    Full::new(bytes.into()).map_err(|never| match never {}).boxed()
}

/// The text of a passed limit. The error log tells a timeout from another failure by it.
pub const DEADLINE: &str = "context deadline exceeded";

/// The head start of an address before the next one is tried too: a dead IPv6 route must not delay IPv4.
const HEAD_START: Duration = Duration::from_millis(250);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const TLS_TIMEOUT: Duration = Duration::from_secs(10);
const POOL_IDLE: Duration = Duration::from_secs(90);
/// A connection that died in silence is found and closed, so no request waits on it.
const PING_EVERY: Duration = Duration::from_secs(30);
const PING_TIMEOUT: Duration = Duration::from_secs(15);

async fn connect(address: SocketAddr, limit: Duration) -> std::io::Result<TcpStream> {
    match tokio::time::timeout(limit, TcpStream::connect(address)).await {
        Ok(Ok(stream)) => {
            let _ = stream.set_nodelay(true);
            Ok(stream)
        }
        Ok(Err(err)) if err.kind() == ErrorKind::ConnectionRefused => {
            Err(Error::new(err.kind(), format!("dial tcp {address}: connect: connection refused")))
        }
        Ok(Err(err)) => Err(Error::new(err.kind(), format!("dial tcp {address}: {err}"))),
        Err(_) => Err(Error::new(ErrorKind::TimedOut, format!("dial tcp {address}: i/o timeout"))),
    }
}

/// The first address that answers. Each one gets the whole `limit`.
async fn connect_any(addresses: &[SocketAddr], limit: Duration) -> std::io::Result<TcpStream> {
    let mut left = addresses.iter().copied();
    let mut attempts = tokio::task::JoinSet::new();
    let mut last = Error::new(ErrorKind::NotFound, "no address");
    loop {
        if let Some(address) = left.next() {
            attempts.spawn(connect(address, limit));
        }
        tokio::select! {
            ended = attempts.join_next() => match ended {
                Some(Ok(Ok(stream))) => return Ok(stream),
                Some(Ok(Err(error))) => last = error,
                Some(Err(error)) => last = Error::other(error),
                None => return Err(last),
            },
            () = tokio::time::sleep(HEAD_START), if left.len() > 0 => {}
        }
    }
}

/// The public roots, plus the certificates that SSL_CERT_FILE names.
fn client_tls() -> Result<TlsConnector, String> {
    let mut roots = RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() };
    if let Some(file) = std::env::var_os("SSL_CERT_FILE").filter(|f| !f.is_empty()) {
        match CertificateDer::pem_file_iter(&file) {
            Ok(certs) => {
                roots.add_parsable_certificates(certs.flatten());
            }
            Err(err) => log!("ignoring SSL_CERT_FILE: {err}"),
        }
    }
    let mut config = ClientConfig::builder_with_provider(Arc::new(crypto::aws_lc_rs::default_provider()))
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())?
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Ok(TlsConnector::from(Arc::new(config)))
}

/// Tells whether a call may reach this address. It sees the resolved address, so a name that points to a
/// private network does not pass.
pub type Allowed = fn(SocketAddr) -> bool;

/// The proxy that HTTPS_PROXY or HTTP_PROXY names for this host, as `host:port`. NO_PROXY and a loopback
/// host go direct.
fn proxy_for(secure: bool, host: &str) -> Option<String> {
    let env = |names: [&str; 2]| names.iter().find_map(|n| std::env::var(n).ok()).filter(|v| !v.is_empty());
    let proxy = env(if secure { ["HTTPS_PROXY", "https_proxy"] } else { ["HTTP_PROXY", "http_proxy"] })?;
    let loopback = host == "localhost" || host.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback());
    let excluded = env(["NO_PROXY", "no_proxy"]).unwrap_or_default().split(',').map(str::trim).any(|rule| {
        let name = rule.trim_start_matches("*.").trim_start_matches('.');
        rule == "*" || !name.is_empty() && (host == name || host.strip_suffix(name).is_some_and(|rest| rest.ends_with('.')))
    });
    if loopback || excluded {
        return None;
    }
    let url = url::Url::parse(&if proxy.contains("://") { proxy } else { format!("http://{proxy}") }).ok()?;
    (url.scheme() == "http").then(|| format!("{}:{}", url.host_str().unwrap_or(""), url.port_or_known_default().unwrap_or(80)))
}

/// Opens a tunnel through a proxy. The gateway sends no credential to it.
async fn tunnel(stream: &mut TcpStream, target: &str) -> std::io::Result<()> {
    stream.write_all(format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n\r\n").as_bytes()).await?;
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        if head.len() > 16 << 10 {
            return Err(Error::other("the proxy answered with too long a header"));
        }
        head.push(stream.read_u8().await?);
    }
    let line = String::from_utf8_lossy(&head).lines().next().unwrap_or("").to_owned();
    if line.split(' ').nth(1) == Some("200") { Ok(()) } else { Err(Error::other(format!("the proxy refused the tunnel: {line}"))) }
}

#[derive(Clone)]
struct Connector {
    tls: TlsConnector,
    allowed: Option<Allowed>,
}

enum Upstream {
    Plain(TokioIo<TcpStream>),
    Tls(Box<TokioIo<TlsStream<TcpStream>>>),
}

impl tower_service::Service<Uri> for Connector {
    type Response = Upstream;
    type Error = Error;
    type Future = Pin<Box<dyn Future<Output = Result<Upstream, Error>> + Send>>;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, uri: Uri) -> Self::Future {
        let Self { tls, allowed } = self.clone();
        Box::pin(async move {
            let secure = uri.scheme_str() == Some("https");
            let host = uri.host().unwrap_or("").trim_matches(['[', ']']).to_owned();
            let port = uri.port_u16().unwrap_or(if secure { 443 } else { 80 });
            // A call with a limit on its addresses goes direct: the proxy would resolve the name itself.
            let proxy = if allowed.is_none() { proxy_for(secure, &host) } else { None };
            let to =
                proxy.clone().unwrap_or_else(|| if host.contains(':') { format!("[{host}]:{port}") } else { format!("{host}:{port}") });
            let found = tokio::net::lookup_host(&to).await.map_err(|e| Error::new(e.kind(), format!("dial tcp: lookup {host}: {e}")))?;
            let addresses: Vec<SocketAddr> = found.collect();
            if let Some(refused) = addresses.iter().find(|a| allowed.is_some_and(|ok| !ok(**a))) {
                return Err(Error::new(ErrorKind::PermissionDenied, format!("the address {} is not public", refused.ip())));
            }
            let mut stream = connect_any(&addresses, CONNECT_TIMEOUT).await?;
            if proxy.is_some() {
                tunnel(&mut stream, &format!("{host}:{port}")).await?;
            }
            if !secure {
                return Ok(Upstream::Plain(TokioIo::new(stream)));
            }
            let name = ServerName::try_from(host).map_err(Error::other)?;
            let shaken = tokio::time::timeout(TLS_TIMEOUT, tls.connect(name, stream)).await;
            Ok(Upstream::Tls(Box::new(TokioIo::new(shaken.map_err(|_| Error::new(ErrorKind::TimedOut, "TLS handshake timeout"))??))))
        })
    }
}

impl Connection for Upstream {
    fn connected(&self) -> Connected {
        match self {
            Self::Tls(s) if s.inner().get_ref().1.alpn_protocol() == Some(b"h2") => Connected::new().negotiated_h2(),
            _ => Connected::new(),
        }
    }
}

macro_rules! each {
    ($self:ident, $s:ident => $call:expr) => {
        match $self.get_mut() {
            Upstream::Plain($s) => $call,
            Upstream::Tls($s) => $call,
        }
    };
}

impl hyper::rt::Read for Upstream {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: hyper::rt::ReadBufCursor<'_>) -> Poll<std::io::Result<()>> {
        each!(self, s => Pin::new(s).poll_read(cx, buf))
    }
}

impl hyper::rt::Write for Upstream {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<std::io::Result<usize>> {
        each!(self, s => Pin::new(s).poll_write(cx, buf))
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        each!(self, s => Pin::new(s).poll_flush(cx))
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        each!(self, s => Pin::new(s).poll_shutdown(cx))
    }
}

/// The innermost reason of an error: the outer ones only say "client error".
pub fn reason(err: &dyn std::error::Error) -> String {
    let mut err = err;
    while let Some(source) = err.source() {
        err = source;
    }
    err.to_string()
}

// ---------- a call ----------

/// How long a call may take.
#[derive(Clone, Copy)]
pub enum Bound {
    /// The whole call, with the body that the caller reads.
    Total(Duration),
    /// The wait for the headers, then the gap between two reads of the body. A stream that keeps sending is
    /// never cut.
    Stream { header: Duration, idle: Duration },
}

pub const TOTAL: Bound = Bound::Total(Duration::from_secs(600));
pub const STREAM: Bound = Bound::Stream { header: Duration::from_secs(600), idle: Duration::from_secs(300) };

pub struct Call {
    pub method: Method,
    pub url: String,
    pub headers: HeaderMap,
    pub body: Bytes,
    pub bound: Bound,
    /// How often a 429, a 500, a 503 or a broken connection is tried, with 1 s, 2 s, … between two tries.
    pub attempts: u32,
    pub redirects: usize,
}

/// Go's `Header.Set`. A value that no header can carry is left out.
pub fn set_header(headers: &mut HeaderMap, name: &str, value: &str) {
    if let (Ok(name), Ok(value)) = (HeaderName::from_bytes(name.as_bytes()), HeaderValue::from_bytes(value.as_bytes())) {
        headers.insert(name, value);
    }
}

/// Go's `Header.Get`: the first value, or "".
pub fn header(headers: &HeaderMap, name: &str) -> String {
    headers.get(name).map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned()).unwrap_or_default()
}

impl Call {
    pub fn new(method: Method, url: impl Into<String>) -> Self {
        Self { method, url: url.into(), headers: HeaderMap::new(), body: Bytes::new(), bound: TOTAL, attempts: 1, redirects: 10 }
    }

    pub fn get(url: impl Into<String>) -> Self {
        Self::new(Method::GET, url)
    }

    pub fn post_json(url: impl Into<String>, body: &Value) -> Self {
        Self::new(Method::POST, url).header("Content-Type", "application/json").body(gojson::marshal(body))
    }

    pub fn post_form(url: impl Into<String>, form: &[(&str, &str)]) -> Self {
        let body = url::form_urlencoded::Serializer::new(String::new()).extend_pairs(form).finish();
        Self::new(Method::POST, url).header("Content-Type", "application/x-www-form-urlencoded").body(body)
    }

    pub fn header(mut self, name: &str, value: &str) -> Self {
        set_header(&mut self.headers, name, value);
        self
    }

    pub fn bearer(self, token: &str) -> Self {
        self.header("Authorization", &format!("Bearer {token}"))
    }

    pub fn body(mut self, body: impl Into<Bytes>) -> Self {
        self.body = body.into();
        self
    }

    pub fn bound(mut self, bound: Bound) -> Self {
        self.bound = bound;
        self
    }

    pub fn within(self, total: Duration) -> Self {
        self.bound(Bound::Total(total))
    }

    pub fn attempts(mut self, attempts: u32) -> Self {
        self.attempts = attempts;
        self
    }

    /// The first redirect is the answer.
    pub fn no_redirects(mut self) -> Self {
        self.redirects = 0;
        self
    }

    /// Sends the call with the shared client. To stop it, drop the future.
    pub async fn send(self) -> Result<Answer, String> {
        shared().send(self).await
    }
}

pub fn shared() -> &'static Client {
    static SHARED: OnceLock<Client> = OnceLock::new();
    SHARED.get_or_init(|| Client::new(None).expect("the TLS settings are valid"))
}

pub struct Client {
    http: legacy::Client<Connector, Body>,
}

/// The text of a failed call as Go's client writes it: `Post "http://host/path": reason`.
fn failed(call: &Call, reason: &str) -> String {
    let method = call.method.as_str();
    format!("{}{} {}: {reason}", &method[..1], method[1..].to_lowercase(), quote(&call.url))
}

/// A 4xx other than 429 is the fault of the caller, and to repeat it only wastes quota.
fn retryable(status: u16) -> bool {
    matches!(status, 429 | 500 | 503)
}

impl Client {
    /// `allowed` limits the addresses that the client connects to.
    pub fn new(allowed: Option<Allowed>) -> Result<Self, String> {
        let http = legacy::Client::builder(TokioExecutor::new())
            .pool_idle_timeout(POOL_IDLE)
            .pool_timer(TokioTimer::new())
            .timer(TokioTimer::new())
            .http1_title_case_headers(true)
            .http1_max_headers(200)
            .http2_keep_alive_interval(PING_EVERY)
            .http2_keep_alive_timeout(PING_TIMEOUT)
            .http2_keep_alive_while_idle(true)
            .http2_initial_stream_window_size(4 << 20)
            .http2_initial_connection_window_size(16 << 20)
            .build(Connector { tls: client_tls()?, allowed });
        Ok(Self { http })
    }

    pub async fn send(&self, call: Call) -> Result<Answer, String> {
        let (limit, idle) = match call.bound {
            Bound::Total(total) => (total, None),
            Bound::Stream { header, idle } => (header, Some(idle)),
        };
        let deadline = Instant::now() + limit;
        let tries = async {
            for i in 0.. {
                let last = i + 1 >= call.attempts;
                match self.once(&call).await {
                    Ok(answer) if last || !retryable(answer.status) => return Ok(answer),
                    Err(error) if last => return Err(error),
                    _ => tokio::time::sleep(Duration::from_secs(1 << i.min(6))).await,
                }
            }
            unreachable!("the last attempt returns")
        };
        let tried = tokio::time::timeout_at(deadline, tries).await.unwrap_or_else(|_| Err(DEADLINE.to_owned()));
        let mut answer = tried.map_err(|e| failed(&call, &e))?;
        answer.wait = idle.map_or(Wait::Until(deadline), Wait::Idle);
        Ok(answer)
    }

    /// One attempt. It follows redirects as Go does: a 301, 302 or 303 becomes a GET, and a new host gets no
    /// credential.
    async fn once(&self, call: &Call) -> Result<Answer, String> {
        let mut target = url::Url::parse(&call.url).map_err(|e| format!("parse {:?}: {e}", call.url))?;
        let (mut method, mut headers, mut body) = (call.method.clone(), call.headers.clone(), call.body.clone());
        let agent = if target.scheme() == "https" { "Go-http-client/2.0" } else { "Go-http-client/1.1" };
        headers.entry(USER_AGENT).or_insert(HeaderValue::from_static(agent));
        for redirects in 0.. {
            if !matches!(target.scheme(), "http" | "https") {
                return Err(format!("unsupported protocol scheme {:?}", target.scheme()));
            }
            let mut request =
                Request::builder().method(method.clone()).uri(target.as_str()).body(full(body.clone())).map_err(|e| e.to_string())?;
            *request.headers_mut() = headers.clone();
            let response = self.http.request(request).await.map_err(|e| reason(&e))?;
            let (parts, incoming) = response.into_parts();
            let status = parts.status.as_u16();
            let next = parts.headers.get(LOCATION).and_then(|l| l.to_str().ok()).and_then(|l| target.join(l).ok());
            let (301..=303 | 307 | 308, Some(next)) = (status, next) else {
                return Ok(Answer {
                    status,
                    headers: parts.headers,
                    body: Source::Net(incoming),
                    back: Vec::new(),
                    wait: Wait::Forever,
                    extensions: Default::default(),
                });
            };
            if call.redirects == 0 {
                return Ok(Answer {
                    status,
                    headers: parts.headers,
                    body: Source::Net(incoming),
                    back: Vec::new(),
                    wait: Wait::Forever,
                    extensions: Default::default(),
                });
            }
            if redirects + 1 >= call.redirects {
                return Err(format!("stopped after {} redirects", call.redirects));
            }
            if status < 307 && method != Method::HEAD {
                method = Method::GET;
                body = Bytes::new();
                headers.remove(CONTENT_TYPE);
                headers.remove(CONTENT_LENGTH);
            }
            if next.host_str() != target.host_str() {
                for secret in [AUTHORIZATION, COOKIE] {
                    headers.remove(secret);
                }
            }
            target = next;
        }
        unreachable!("the loop returns")
    }
}

// ---------- the answer ----------

enum Source {
    Net(Incoming),
    /// The body was read before, or there is none.
    Done,
}

#[derive(Clone, Copy)]
enum Wait {
    Forever,
    Until(Instant),
    Idle(Duration),
}

/// An answer of an upstream. Dropping it closes the connection, so the upstream stops to write.
pub struct Answer {
    pub status: u16,
    pub headers: HeaderMap,
    body: Source,
    /// Chunks that were read and put back, the next one last.
    back: Vec<Bytes>,
    wait: Wait,
    /// What the caller wants to keep with the answer.
    pub extensions: hyper::http::Extensions,
}

/// The most that is held of an answer that must be read whole and names no limit of its own.
pub const MAX_ANSWER: usize = 64 << 20;

impl Answer {
    pub fn of(status: u16, headers: HeaderMap, body: impl Into<Bytes>) -> Self {
        Self { status, headers, body: Source::Done, back: vec![body.into()], wait: Wait::Forever, extensions: Default::default() }
    }

    pub fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }

    pub fn header(&self, name: &str) -> String {
        header(&self.headers, name)
    }

    /// Puts bytes in front of the rest of the body.
    pub fn put_back(&mut self, bytes: impl Into<Bytes>) {
        let bytes = bytes.into();
        if !bytes.is_empty() {
            self.back.push(bytes);
        }
    }

    /// Replaces the body.
    pub fn with_body(&mut self, bytes: impl Into<Bytes>) {
        self.body = Source::Done;
        self.back.clear();
        self.put_back(bytes);
    }

    /// The next bytes, never empty, or `None` at a clean end.
    pub async fn chunk(&mut self) -> Result<Option<Bytes>, String> {
        while let Some(bytes) = self.back.pop() {
            if !bytes.is_empty() {
                return Ok(Some(bytes));
            }
        }
        let wait = self.wait;
        let Source::Net(body) = &mut self.body else { return Ok(None) };
        loop {
            let next = body.frame();
            let frame = match wait {
                Wait::Forever => Ok(next.await),
                Wait::Until(deadline) => tokio::time::timeout_at(deadline, next).await,
                Wait::Idle(idle) => tokio::time::timeout(idle, next).await,
            };
            let result = match frame {
                Err(_) => Err(DEADLINE.to_owned()),
                Ok(None) => Ok(None),
                Ok(Some(Err(e))) => Err(match reason(&e).as_str() {
                    // What Go says of a body that ends before its length.
                    "end of file before message length reached" | "unexpected EOF during chunk size line" => "unexpected EOF".to_owned(),
                    other => other.to_owned(),
                }),
                Ok(Some(Ok(frame))) => match frame.into_data() {
                    Ok(data) if !data.is_empty() => return Ok(Some(data)),
                    _ => continue,
                },
            };
            self.body = Source::Done;
            return result;
        }
    }

    /// `io.ReadAll(io.LimitReader(resp.Body, limit))`: a longer body is cut, not refused. What came before an
    /// error is lost.
    pub async fn read(&mut self, limit: usize) -> Result<Vec<u8>, String> {
        let (all, error) = self.read_some(limit).await;
        error.map_or(Ok(all), Err)
    }

    /// The same, with the bytes that came before the error.
    pub async fn read_some(&mut self, limit: usize) -> (Vec<u8>, Option<String>) {
        let mut all = Vec::new();
        while all.len() < limit {
            match self.chunk().await {
                Ok(Some(chunk)) => all.extend_from_slice(&chunk[..chunk.len().min(limit - all.len())]),
                Ok(None) => break,
                Err(error) => return (all, Some(error)),
            }
        }
        (all, None)
    }

    pub async fn json(&mut self) -> Result<Value, String> {
        gojson::parse(&self.read(MAX_ANSWER).await?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(flavor = "current_thread")]
    async fn bytes_put_back_come_first() {
        let mut answer = Answer::of(200, HeaderMap::new(), "cd");
        assert_eq!(answer.chunk().await.unwrap().unwrap(), "cd");
        answer.put_back("cd");
        answer.put_back("ab");
        assert_eq!(answer.read(3).await.unwrap(), b"abc");
        assert_eq!(answer.chunk().await.unwrap(), None);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_busy_upstream_is_asked_again_and_a_redirect_is_followed() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let seen = tokio::spawn(async move {
            let mut lines = Vec::new();
            for reply in [
                "HTTP/1.1 503 X\r\nContent-Length: 0",
                "HTTP/1.1 302 X\r\nLocation: /next\r\nContent-Length: 0",
                "HTTP/1.1 200 OK\r\nContent-Length: 2",
            ] {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut head = vec![0; 4096];
                let n = stream.read(&mut head).await.unwrap();
                lines.push(String::from_utf8_lossy(&head[..n]).into_owned());
                let body = if reply.contains("200") { "ok" } else { "" };
                stream.write_all(format!("{reply}\r\nConnection: close\r\n\r\n{body}").as_bytes()).await.unwrap();
            }
            lines
        });
        let mut answer =
            Call::post_json(format!("{base}/a"), &serde_json::json!({"x": 1})).header("x-test", "1").attempts(2).send().await.unwrap();
        assert_eq!((answer.status, answer.read(9).await.unwrap()), (200, b"ok".to_vec()));
        let seen = seen.await.unwrap();
        assert!(seen[0].starts_with("POST /a ") && seen[1].starts_with("POST /a ") && seen[2].starts_with("GET /next "), "{seen:?}");
        assert!(seen[0].contains("X-Test: 1\r\n") && seen[0].contains("User-Agent: Go-http-client/1.1"), "{seen:?}");
    }

    #[test]
    fn a_passed_deadline_reads_as_a_timeout() {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        runtime.block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}/", listener.local_addr().unwrap());
            let error = Call::get(&url).within(Duration::from_millis(50)).send().await.err().unwrap();
            assert_eq!(error, format!("Get \"{url}\": {DEADLINE}"));
        });
    }
}
