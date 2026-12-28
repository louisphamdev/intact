//! Requests through the whole server, with a test server in the place of the provider. They take the place of the Go
//! tests that reach into the memory of the Go server.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::Notify;
use tokio::time::Instant;

use super::Api;
use super::affinity::session_key;
use super::ctx::Ctx;
use super::http::{Req, Writer};
use super::oauth::tests::{Seen, api, upstream};
use intact_core::net::{header, set_header};
use intact_core::util::{Mutex, rfc3339};

fn message(session: &str, model: &str) -> Req {
    let body = json!({"model": format!("claude/{model}"), "max_tokens": 5, "messages": [{"role": "user", "content": "hi"}]});
    let mut r = Req::internal(Ctx::default(), "/v1/messages", body.to_string());
    r.host = "127.0.0.1".into();
    set_header(&mut r.headers, "User-Agent", "claude-cli/2.1.283 (external, cli)");
    if !session.is_empty() {
        set_header(&mut r.headers, "X-Claude-Code-Session-Id", session);
    }
    r
}

async fn send(api: &Arc<Api>, mut r: Req) -> (u16, String) {
    let mut w = Writer::memory();
    let path = r.path.clone();
    api.handle(&path, &mut r, &mut w).await;
    (w.status(), String::from_utf8_lossy(w.body()).into_owned())
}

/// The accounts of a provider at a test server: the secret of an account is its name.
#[derive(Default)]
struct Accounts {
    /// The accounts that took a request, in order.
    hits: Mutex<Vec<String>>,
    /// The status that an account answers with, when it is not 200.
    fails: Mutex<HashMap<&'static str, u16>>,
    /// The used part of the five-hour window, 50 percent unless it is set.
    used: Mutex<HashMap<&'static str, i64>>,
    quota_reads: AtomicUsize,
}

impl Accounts {
    async fn start(self: &Arc<Self>) -> Arc<Api> {
        let this = self.clone();
        let url = upstream(move |seen: Seen| {
            let account = header(&seen.headers, "Authorization").trim_start_matches("Bearer ").to_owned();
            let answer = if seen.path.ends_with("/messages") {
                this.hits.lock().push(account.clone());
                match this.fails.lock().get(account.as_str()) {
                    Some(status) => (*status, r#"{"type":"error","error":{"type":"rate_limit_error","message":"limited"}}"#.to_owned()),
                    None => (200, r#"{"type":"message","content":[{"type":"text","text":"ok"}]}"#.to_owned()),
                }
            } else if seen.path == "/api/oauth/usage" {
                this.quota_reads.fetch_add(1, Ordering::Relaxed);
                let used = this.used.lock().get(account.as_str()).copied().unwrap_or(50);
                let reset = rfc3339(jiff::Timestamp::now() + Duration::from_secs(3600));
                (200, json!({"five_hour": {"utilization": used, "resets_at": reset}}).to_string())
            } else {
                (200, "{}".to_owned())
            };
            std::future::ready(answer)
        })
        .await;
        api(&[("claude", &url)]).await
    }

    fn take_hits(&self) -> Vec<String> {
        std::mem::take(&mut *self.hits.lock())
    }
}

async fn account(api: &Api, name: &'static str) -> String {
    api.store.run(move |db| db.create_connection("claude", name, name)).await.unwrap().id
}

async fn read_quota(api: &Arc<Api>) {
    let mut r = Req::internal(Ctx::default(), "/api/quota", "");
    (r.method, r.host) = (hyper::Method::GET, "127.0.0.1".into());
    assert_eq!(send(api, r).await.0, 200);
}

#[tokio::test(flavor = "current_thread")]
async fn a_spent_account_is_skipped_until_its_reset() {
    let accounts = Arc::new(Accounts::default());
    let api = accounts.start().await;
    for name in ["a", "b", "c"] {
        account(&api, name).await;
    }
    accounts.used.lock().insert("a", 100);
    read_quota(&api).await;
    for _ in 0..6 {
        assert_eq!(send(&api, message("", "m")).await.0, 200);
    }
    let hits = accounts.take_hits();
    assert!(hits.len() == 6 && !hits.contains(&"a".to_owned()), "{hits:?}");

    // With every account spent the caller gets the answer of a provider.
    accounts.used.lock().extend([("b", 100), ("c", 100)]);
    for connection in api.store.run(|db| db.list_connections()).await.unwrap() {
        api.quota_for(&Ctx::default(), &connection, true).await;
    }
    assert_eq!(send(&api, message("", "m")).await.0, 200);
}

#[tokio::test(flavor = "current_thread")]
async fn the_first_429_parks_an_account_at_once() {
    let accounts = Arc::new(Accounts::default());
    let api = accounts.start().await;
    let a = account(&api, "a").await;
    account(&api, "b").await;
    account(&api, "c").await;
    read_quota(&api).await;
    assert_eq!(accounts.quota_reads.swap(0, Ordering::Relaxed), 3);

    accounts.used.lock().insert("a", 100);
    accounts.fails.lock().insert("a", 429);
    for _ in 0..3 {
        assert_eq!(send(&api, message("", "m")).await.0, 200);
    }
    let parked = async {
        while api.quota.cached(&a).is_none_or(|quota| quota.windows[0].used_pct < 100.0) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(5), parked).await.expect("the account was not read again after its 429");
    assert!(accounts.take_hits().contains(&"a".to_owned()));
    for _ in 0..6 {
        assert_eq!(send(&api, message("", "m")).await.0, 200);
    }
    assert!(!accounts.take_hits().contains(&"a".to_owned()));
    assert_eq!(accounts.quota_reads.load(Ordering::Relaxed), 1, "one forced read, and none for the routing");
}

#[tokio::test(flavor = "current_thread")]
async fn the_account_of_a_session_comes_first_and_a_standby_last() {
    let accounts = Arc::new(Accounts::default());
    let api = accounts.start().await;
    account(&api, "a").await;
    let s = account(&api, "s").await;
    let b = account(&api, "b").await;
    account(&api, "c").await;
    let id = s.clone();
    api.store.run(move |db| db.set_standby(&id, true)).await.unwrap();
    let pin = |session: &str, account: &str| {
        let r = message(session, "m");
        let super::http::BodyIn::Bytes(body) = &r.body else { unreachable!() };
        api.sessions.set(&session_key(&r, body), account);
    };

    // b is not the first pick of the rotation, so only its session sends it first.
    pin("one", &b);
    accounts.fails.lock().extend([("a", 429), ("b", 429), ("c", 429)]);
    assert_eq!(send(&api, message("one", "m")).await.0, 200);
    assert_eq!(accounts.take_hits(), ["b", "a", "c", "s"]);

    // A session of a standby goes to a normal account while there is one.
    accounts.fails.lock().clear();
    pin("two", &s);
    assert_eq!(send(&api, message("two", "m")).await.0, 200);
    assert_ne!(accounts.take_hits()[0], "s");
}

#[tokio::test(flavor = "current_thread")]
async fn the_long_context_beta_follows_the_window_of_the_model() {
    let betas = Arc::new(Mutex::new(Vec::new()));
    let seen_betas = betas.clone();
    let url = upstream(move |seen| {
        let models = json!({"data": [{"id": "small", "max_input_tokens": 200_000}, {"id": "big", "max_input_tokens": 1_000_000}, {"id": "unknown"}]});
        let answer = if seen.path.ends_with("/models") {
            models.to_string()
        } else {
            seen_betas.lock().push(header(&seen.headers, "Anthropic-Beta"));
            r#"{"type":"message","content":[{"type":"text","text":"ok"}]}"#.to_owned()
        };
        std::future::ready((200, answer))
    })
    .await;
    let api = api(&[("claude", &url)]).await;
    account(&api, "a").await;
    let mut list = Req::internal(Ctx::default(), "/v1/models", "");
    (list.method, list.host) = (hyper::Method::GET, "127.0.0.1".into());
    assert!(send(&api, list).await.1.contains("claude/big"));

    let own = "claude-code-20250219,oauth-2025-04-20,context-1m-2025-08-07";
    for (model, agent, beta, long) in [
        ("small", "", "", false),
        ("big", "", "", true),
        ("unknown", "", "", true),
        // Claude Code keeps its own list.
        ("small", "claude-cli/2.1.287 (external, cli)", own, true),
    ] {
        let mut r = message("", model);
        r.headers.remove("user-agent");
        for (name, value) in [("User-Agent", agent), ("Anthropic-Beta", beta)] {
            if !value.is_empty() {
                set_header(&mut r.headers, name, value);
            }
        }
        assert_eq!(send(&api, r).await.0, 200);
        let sent = betas.lock().pop().unwrap();
        assert!(sent.contains("context-1m-") == long && sent.contains("oauth-2025-04-20"), "{model} {agent}: {sent}");
    }
}

/// A provider that takes a chat request, sends `first` and then nothing more. It tells when it has done so.
async fn silent(first: &'static str) -> (String, Arc<Notify>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let told = Arc::new(Notify::new());
    let tell = told.clone();
    tokio::spawn(async move {
        let mut open = Vec::new();
        while let Ok((mut stream, _)) = listener.accept().await {
            let mut head = [0; 8192];
            let n = stream.read(&mut head).await.unwrap_or(0);
            if head[..n].starts_with(b"POST") {
                stream.write_all(first.as_bytes()).await.unwrap();
                tell.notify_one();
                open.push(stream);
            } else {
                let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 2\r\n\r\n{}").await;
            }
        }
    });
    (url, told)
}

/// Asks a provider that stops. The clock runs ahead from that moment, also while the database works, so the time
/// it took can only be compared with the least time.
async fn ask_silent(first: &'static str) -> (u16, String, Duration) {
    let (url, told) = silent(first).await;
    let api = api(&[("groq", &url)]).await;
    api.store.run(|db| db.create_connection("groq", "a", "k")).await.unwrap();
    let body = json!({"model": "groq/m", "stream": true, "messages": [{"role": "user", "content": "hi"}]});
    let mut r = Req::internal(Ctx::default(), "/v1/chat/completions", body.to_string());
    r.host = "127.0.0.1".into();
    let began = Instant::now();
    let ((status, body), ()) = tokio::join!(send(&api, r), async {
        told.notified().await;
        tokio::time::pause();
    });
    (status, body, began.elapsed())
}

#[tokio::test(flavor = "current_thread")]
async fn a_provider_that_never_answers_ends_on_the_header_limit() {
    let (status, body, took) = ask_silent("").await;
    assert_eq!(status, 502, "{body}");
    assert!(took.as_secs() >= 600, "{took:?}");
}

#[tokio::test(flavor = "current_thread")]
async fn a_stream_that_stalls_ends_on_the_idle_limit() {
    let first = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n5a\r\ndata: {\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"a\"}}]}\n\n\r\n";
    let (status, body, took) = ask_silent(first).await;
    assert!(status == 200 && body.contains(r#""content":"a""#), "{status} {body}");
    assert!(body.contains("upstream stream ended early: context deadline exceeded"), "{body}");
    assert!(took.as_secs() >= 300, "{took:?}");
}
