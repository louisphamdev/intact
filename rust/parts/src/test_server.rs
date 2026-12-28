//! A small HTTP server on this machine for the tests that call one.

use std::sync::Arc;

use intact_core::util::Mutex;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[derive(Clone)]
pub(crate) struct Request {
    pub method: String,
    pub path: String,
    /// The names in lower case.
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Request {
    pub fn header(&self, name: &str) -> &str {
        self.headers.iter().find(|(n, _)| n == name).map_or("", |(_, v)| v)
    }
}

pub(crate) struct Server {
    pub url: String,
    seen: Arc<Mutex<Vec<Request>>>,
}

impl Server {
    /// The requests since the last call.
    pub fn requests(&self) -> Vec<Request> {
        std::mem::take(&mut self.seen.lock())
    }
}

/// Status, headers and body of an answer.
pub(crate) type Reply = (u16, Vec<(&'static str, String)>, String);

pub(crate) async fn serve(answer: impl Fn(&Request) -> Reply + Send + Sync + 'static) -> Server {
    start(move |request| {
        let (status, headers, body) = answer(request);
        (status, headers, body.into_bytes())
    })
    .await
}

/// The same for a body that is no text.
pub(crate) async fn serve_bytes(answer: impl Fn(&Request) -> (u16, Vec<u8>) + Send + Sync + 'static) -> Server {
    start(move |request| {
        let (status, body) = answer(request);
        (status, Vec::new(), body)
    })
    .await
}

async fn start(answer: impl Fn(&Request) -> (u16, Vec<(&'static str, String)>, Vec<u8>) + Send + Sync + 'static) -> Server {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let (log, answer) = (seen.clone(), Arc::new(answer));
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let (log, answer) = (log.clone(), answer.clone());
            tokio::spawn(async move {
                let mut raw = Vec::new();
                let request = loop {
                    let mut piece = [0; 4096];
                    match stream.read(&mut piece).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => raw.extend_from_slice(&piece[..n]),
                    }
                    if let Some(request) = read(&raw) {
                        break request;
                    }
                };
                let (status, headers, body) = answer(&request);
                log.lock().push(request);
                let extra: String = headers.iter().map(|(n, v)| format!("{n}: {v}\r\n")).collect();
                let head = format!("HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n{extra}\r\n", body.len());
                let _ = stream.write_all(&[head.as_bytes(), &body].concat()).await;
            });
        }
    });
    Server { url, seen }
}

/// The request, once all of it is there.
fn read(raw: &[u8]) -> Option<Request> {
    let end = raw.windows(4).position(|w| w == b"\r\n\r\n")?;
    let head = String::from_utf8_lossy(&raw[..end]).into_owned();
    let mut lines = head.lines();
    let mut first = lines.next()?.split(' ');
    let (method, path) = (first.next()?.to_owned(), first.next()?.to_owned());
    let headers: Vec<(String, String)> =
        lines.filter_map(|l| l.split_once(':')).map(|(n, v)| (n.to_ascii_lowercase(), v.trim().to_owned())).collect();
    let mut request = Request { method, path, headers, body: raw[end + 4..].to_vec() };
    let length = request.header("content-length").parse().unwrap_or(0);
    (request.body.len() >= length).then(|| {
        request.body.truncate(length);
        request
    })
}
