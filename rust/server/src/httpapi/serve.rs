//! The HTTP/1.1 server.

use std::io::Error;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use hyper::body::Incoming;
use hyper::header::HOST;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Request, Response};
use hyper_util::rt::{TokioIo, TokioTimer};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;

use super::Api;
use super::ctx::{Ctx, Token};
use super::http::{BodyIn, Req, Writer};
use intact_core::log;
use intact_core::net::Body;

/// A new connection must send the head of its first request within this time. There is no limit on the body or the
/// answer: it would cut a long stream.
const FIRST_HEAD: Duration = Duration::from_secs(10);

/// hyper counts the idle time of a kept connection as the reading of the next head.
const NEXT_HEAD: Duration = Duration::from_secs(3600);

const MAX_HEAD: usize = 1 << 20;
const MAX_HEADERS: usize = 200;

/// Cancels the request when the client leaves before the head of the answer. After it, the body tells.
struct Waiting(Option<Token>);

impl Drop for Waiting {
    fn drop(&mut self) {
        if let Some(gone) = self.0.take() {
            gone.cancel();
        }
    }
}

impl Api {
    pub async fn serve(self: Arc<Self>, listener: TcpListener) {
        loop {
            match listener.accept().await {
                Ok((stream, remote)) => {
                    tokio::spawn(self.clone().talk(stream, remote));
                }
                Err(err) => {
                    log!("accept: {err}");
                    // Out of file descriptors: wait for a connection to end.
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            }
        }
    }

    async fn talk(self: Arc<Self>, stream: TcpStream, remote: SocketAddr) {
        let _ = stream.set_nodelay(true);
        let started = AtomicBool::new(false);
        let service = service_fn(|request| {
            started.store(true, Ordering::Relaxed);
            self.clone().answer(request, remote)
        });
        let connection = http1::Builder::new()
            .timer(TokioTimer::new())
            .header_read_timeout(NEXT_HEAD)
            .max_buf_size(MAX_HEAD)
            .max_headers(MAX_HEADERS)
            .title_case_headers(true)
            .serve_connection(TokioIo::new(stream), service);
        let mut connection = std::pin::pin!(connection);
        tokio::select! {
            _ = &mut connection => return,
            () = tokio::time::sleep(FIRST_HEAD) => {}
        }
        if started.load(Ordering::Relaxed) {
            let _ = connection.await;
        }
    }

    /// Runs the handler in its own task, which outlives a client that goes away: what it learned is still saved.
    async fn answer(self: Arc<Self>, request: Request<Incoming>, remote: SocketAddr) -> Result<Response<Body>, Error> {
        let (mut head, body) = request.into_parts();
        let host_header = head.headers.remove(HOST);
        let host = match head.uri.authority() {
            Some(authority) => authority.as_str().to_owned(),
            None => host_header.and_then(|h| h.to_str().ok().map(str::to_owned)).unwrap_or_default(),
        };
        let gone = Token::default();
        let mut r = Req {
            method: head.method,
            path: String::new(),
            query: head.uri.query().unwrap_or("").to_owned(),
            headers: head.headers,
            host,
            remote: Some(remote),
            vars: Vec::new(),
            body: BodyIn::Net(body),
            ctx: Ctx::default().with_token(gone.clone()),
        };
        let mut waiting = Waiting(Some(gone.clone()));
        let (send, answer) = oneshot::channel();
        tokio::spawn(async move {
            let mut w = Writer::to_client(send, gone);
            self.handle(head.uri.path(), &mut r, &mut w).await;
            w.finish().await;
        });
        let answer = answer.await;
        waiting.0 = None;
        // A handler that panicked answers with a closed connection, as in Go.
        answer.map_err(|_| Error::other("the handler panicked"))
    }
}
