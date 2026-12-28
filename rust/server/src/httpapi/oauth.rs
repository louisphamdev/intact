//! The secrets of the accounts, and the refresh of an OAuth token.
//!
//! Most providers rotate the refresh token: each one works once. A refresh that runs twice, or whose answer is lost,
//! signs the account out for good.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::OwnedMutexGuard;

use super::Api;
use super::ctx::Ctx;
use super::errreview::truncate;
use super::login::json_token_body;
use super::notify::{EVENT_ACCOUNT_AUTH, NotifyMsg};
use intact_core::log;
use intact_core::util::{Mutex, rfc3339};
use intact_parts::oauth;
use intact_store::{OAuthCreds, parse_rfc3339};

/// One lock per connection: one refresh runs at a time, and the requests that waited read what it stored.
#[derive(Default)]
pub struct RefreshLocks {
    locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    unsaved: Mutex<HashMap<String, UnsavedToken>>,
}

/// A renewed token that the store did not keep. It serves until a later write succeeds, so the rotated refresh token
/// is not lost.
struct UnsavedToken {
    access_token: String,
    refresh_token: String,
    expires_at: String,
}

impl RefreshLocks {
    fn of(&self, id: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.locks.lock().entry(id.to_owned()).or_default().clone()
    }

    async fn lock(&self, id: &str) -> OwnedMutexGuard<()> {
        self.of(id).lock_owned().await
    }

    pub fn try_lock(&self, id: &str) -> Option<OwnedMutexGuard<()>> {
        self.of(id).try_lock_owned().ok()
    }
}

/// The credentials of a connection as its next call must use them.
struct Account {
    creds: OAuthCreds,
    secret: Result<String, String>,
}

impl Account {
    fn is_oauth(&self) -> bool {
        !self.creds.token_url.is_empty()
    }

    fn is_due(&self) -> bool {
        self.is_oauth() && needs_refresh(&self.creds.expires_at)
    }
}

/// A known end within 60 s is due. An unknown one is left alone: to refresh on every call would hammer the token
/// endpoint.
fn needs_refresh(expires_at: &str) -> bool {
    parse_rfc3339(expires_at).is_some_and(|end| jiff::Timestamp::now() + Duration::from_secs(60) > end)
}

const NOTIFY_AGAIN: Duration = Duration::from_secs(6 * 3600);

/// Runs the work in a task of its own, so it ends also when the caller goes away: the provider may have rotated the
/// refresh token already, and to drop the answer loses the account.
async fn detached<T: Send + 'static>(work: impl Future<Output = T> + Send + 'static) -> Result<T, String> {
    tokio::spawn(work).await.map_err(|e| e.to_string())
}

impl Api {
    async fn account(&self, id: &str) -> Account {
        let key = id.to_owned();
        let (creds, secret) = self.store.run(move |db| (db.oauth(&key), db.secret(&key))).await;
        let mut account = Account { creds: creds.unwrap_or_default(), secret: secret.map_err(|e| e.to_string()) };
        if let Some(token) = self.refresh.unsaved.lock().get(id) {
            account.secret = Ok(token.access_token.clone());
            account.creds.expires_at.clone_from(&token.expires_at);
            if !token.refresh_token.is_empty() {
                account.creds.refresh_token.clone_from(&token.refresh_token);
            }
        }
        account
    }

    /// The secret for a call. An OAuth token at or near its end is refreshed and stored first; when that fails, the
    /// token on file is the answer. The end of the context does not stop a refresh.
    pub async fn secret_for(self: &Arc<Self>, _: &Ctx, connection: &str) -> Result<String, String> {
        let account = self.account(connection).await;
        if !account.is_due() {
            return account.secret;
        }
        let (api, id) = (Arc::clone(self), connection.to_owned());
        detached(async move {
            let _alone = api.refresh.lock(&id).await;
            // Another request may have refreshed while this one waited, and the old refresh token is spent then.
            let account = api.account(&id).await;
            if !account.is_due() {
                return account.secret;
            }
            match api.renew(&id, &account.creds).await {
                Ok(token) => Ok(token),
                Err(err) => {
                    log!("refresh oauth for connection {id}: {err}");
                    api.alert_account(
                        &format!("auth|{id}"),
                        "An account's sign-in failed to renew",
                        &id,
                        &err,
                        "Sign in again on the provider's page.",
                    );
                    api.account(&id).await.secret
                }
            }
        })
        .await?
    }

    /// Refreshes a token whatever its recorded end: the provider revoked it before it was due. `used` is the token that
    /// the provider refused. `None` when no new token came.
    pub async fn force_refresh(self: &Arc<Self>, _: &Ctx, connection: &str, used: &str) -> Option<String> {
        if !self.account(connection).await.is_oauth() {
            return None;
        }
        let (api, id, used) = (Arc::clone(self), connection.to_owned(), used.to_owned());
        let work = detached(async move {
            let _alone = api.refresh.lock(&id).await;
            // Another request that met the same 401 may have refreshed already: its token serves, and a second refresh
            // would rotate twice.
            let account = api.account(&id).await;
            let current = account.secret.as_deref().unwrap_or("");
            if !current.is_empty() && current != used {
                return account.secret.ok();
            }
            if !account.is_oauth() {
                return None;
            }
            api.renew(&id, &account.creds).await.map_err(|err| log!("force refresh oauth for connection {id}: {err}")).ok()
        });
        work.await.ok().flatten()
    }

    /// Exchanges the refresh token and stores the answer. The caller holds the lock of the connection.
    async fn renew(self: &Arc<Self>, id: &str, creds: &OAuthCreds) -> Result<String, String> {
        let provider = self.connection(id).await.map(|c| c.provider).unwrap_or_default();
        let as_json = json_token_body(&provider);
        let new = oauth::refresh(&creds.token_url, &creds.client_id, &creds.client_secret, &creds.refresh_token, as_json).await?;
        let expires_at = rfc3339(new.expires_at);
        let (key, access, refresh, end) = (id.to_owned(), new.access_token.clone(), new.refresh_token.clone(), expires_at.clone());
        let saved = self.store.run(move |db| db.update_after_refresh(&key, &access, &refresh, &end)).await;
        if let Err(err) = saved {
            // This process holds the only copy of the new token now.
            let refresh_token = if new.refresh_token.is_empty() { creds.refresh_token.clone() } else { new.refresh_token };
            let token = UnsavedToken { access_token: new.access_token.clone(), refresh_token, expires_at };
            self.refresh.unsaved.lock().insert(id.to_owned(), token);
            log!("store refreshed token for connection {id}: {err}");
            self.alert_account(
                &format!("authsave|{id}"),
                "An account renewed its sign-in, but the new token was not saved",
                id,
                &err.to_string(),
                "intact uses the new token now. A restart loses it. Sign in again on the provider's page.",
            );
        } else {
            self.refresh.unsaved.lock().remove(id);
        }
        Ok(new.access_token)
    }

    fn alert_account(self: &Arc<Self>, key: &str, title: &str, id: &str, err: &str, advice: &str) {
        let lines = vec![format!("Account: {id}"), format!("Error: {}", truncate(err, 200)), advice.to_owned()];
        let message = NotifyMsg { title: title.to_owned(), lines, path: "#/providers".to_owned(), ..Default::default() };
        self.notify(EVENT_ACCOUNT_AUTH, key, NOTIFY_AGAIN, message);
    }

    /// Whether a connection has what a refresh needs.
    pub async fn is_oauth(&self, connection: &str) -> bool {
        let id = connection.to_owned();
        self.store.run(move |db| db.oauth(&id)).await.is_ok_and(|creds| !creds.token_url.is_empty())
    }
}

#[cfg(test)]
pub mod tests {
    use std::convert::Infallible;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use http_body_util::BodyExt;
    use hyper::body::Incoming;
    use hyper::header::HeaderMap;
    use hyper::server::conn::http1;
    use hyper::service::service_fn;
    use hyper::{Request, Response};
    use hyper_util::rt::TokioIo;
    use serde_json::json;
    use tokio::sync::Semaphore;

    use super::*;
    use intact_core::gojson;
    use intact_core::net::full;
    use intact_parts::auth as sign_in;
    use intact_store::{Connection, Store};

    pub struct Seen {
        pub path: String,
        pub query: String,
        pub headers: HeaderMap,
        pub body: String,
    }

    /// A server in the place of a provider. The answer is a status and a body.
    pub async fn upstream<F: Future<Output = (u16, String)> + Send + 'static>(
        answer: impl Fn(Seen) -> F + Send + Sync + 'static,
    ) -> String {
        upstream_bytes(move |seen| {
            let answer = answer(seen);
            async move {
                let (status, text) = answer.await;
                (status, text.into_bytes())
            }
        })
        .await
    }

    pub async fn upstream_bytes<F: Future<Output = (u16, Vec<u8>)> + Send + 'static>(
        answer: impl Fn(Seen) -> F + Send + Sync + 'static,
    ) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let answer = Arc::new(answer);
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let answer = answer.clone();
                let service = service_fn(move |request: Request<Incoming>| {
                    let answer = answer.clone();
                    async move {
                        let (head, body) = request.into_parts();
                        let body = String::from_utf8(body.collect().await.unwrap().to_bytes().to_vec()).unwrap();
                        let (path, query) = (head.uri.path().to_owned(), head.uri.query().unwrap_or("").to_owned());
                        let (status, body) = answer(Seen { path, query, headers: head.headers, body }).await;
                        Ok::<_, Infallible>(Response::builder().status(status).body(full(body)).unwrap())
                    }
                });
                tokio::spawn(http1::Builder::new().serve_connection(TokioIo::new(stream), service));
            }
        });
        url
    }

    async fn start(upstreams: &[(&str, &str)], auth: Option<sign_in::Config>) -> Arc<Api> {
        let upstreams = upstreams.iter().map(|(id, url)| ((*id).to_owned(), (*url).to_owned())).collect();
        Api::start(Store::open(":memory:").unwrap(), upstreams, auth).await
    }

    /// An open server over an empty store, with test servers in the place of the providers.
    pub async fn api(upstreams: &[(&str, &str)]) -> Arc<Api> {
        start(upstreams, None).await
    }

    /// The same behind a sign-in.
    pub async fn signed_in_api(upstreams: &[(&str, &str)]) -> Arc<Api> {
        start(upstreams, Some(sign_in::Config::new("JBSWY3DPEHPK3PXP", "token", b"key", 3600))).await
    }

    pub async fn connect(api: &Api, provider: &'static str, secret: &'static str) -> Connection {
        api.store.run(move |db| db.create_connection(provider, "P", secret)).await.unwrap()
    }

    /// An account whose access token has ended.
    async fn expired(api: &Api, provider: &'static str, token_url: &str) -> String {
        let id = connect(api, provider, "stale").await.id;
        let creds = OAuthCreds {
            refresh_token: "rt-0".into(),
            token_url: token_url.into(),
            client_id: "cid".into(),
            client_secret: "csec".into(),
            expires_at: rfc3339(jiff::Timestamp::now() - Duration::from_secs(3600)),
        };
        let key = id.clone();
        api.store.run(move |db| db.set_oauth(&key, &creds)).await.unwrap();
        id
    }

    async fn stored(api: &Api, id: &str) -> (String, String) {
        let id = id.to_owned();
        api.store.run(move |db| (db.secret(&id).unwrap(), db.oauth(&id).unwrap().refresh_token)).await
    }

    /// The refresh token that a request brings.
    fn brought(seen: &Seen) -> String {
        match gojson::parse(seen.body.as_bytes()) {
            Ok(body) => gojson::text(&body["refresh_token"]).to_owned(),
            Err(_) => url::form_urlencoded::parse(seen.body.as_bytes())
                .find(|(k, _)| k == "refresh_token")
                .map(|(_, v)| v.into_owned())
                .unwrap_or_default(),
        }
    }

    /// A token endpoint that takes each refresh token once: the call n needs "rt-n" and answers with "tok-(n+1)".
    /// It counts its calls, and `gate` holds each answer back.
    async fn rotating(gate: Arc<Semaphore>) -> (String, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        let count = calls.clone();
        let url = upstream(move |seen| {
            let n = count.fetch_add(1, Ordering::SeqCst);
            let gate = gate.clone();
            async move {
                gate.acquire().await.unwrap().forget();
                if brought(&seen) != format!("rt-{n}") {
                    return (400, r#"{"error":"invalid_grant"}"#.into());
                }
                let next = n + 1;
                (200, json!({"access_token": format!("tok-{next}"), "refresh_token": format!("rt-{next}"), "expires_in": 3600}).to_string())
            }
        });
        (url.await, calls)
    }

    fn open_gate() -> Arc<Semaphore> {
        Arc::new(Semaphore::new(1000))
    }

    #[test]
    fn a_token_near_its_end_is_due() {
        let at = |seconds: i64| rfc3339(jiff::Timestamp::now() + jiff::SignedDuration::from_secs(seconds));
        for (expires_at, due) in [(at(-5), true), (at(50), true), (at(70), false), (String::new(), false), ("soon".into(), false)] {
            assert_eq!(needs_refresh(&expires_at), due, "{expires_at}");
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn requests_that_meet_the_same_old_token_refresh_it_once() {
        let (url, calls) = rotating(open_gate()).await;
        let api = api(&[]).await;
        let id = expired(&api, "claude", &url).await;
        let tasks: Vec<_> = (0..20)
            .map(|_| {
                let (api, id) = (api.clone(), id.clone());
                tokio::spawn(async move { api.secret_for(&Ctx::default(), &id).await })
            })
            .collect();
        for task in tasks {
            assert_eq!(task.await.unwrap().as_deref(), Ok("tok-1"));
        }
        assert_eq!((calls.load(Ordering::SeqCst), stored(&api, &id).await), (1, ("tok-1".into(), "rt-1".into())));
        // The same for a token that the provider revoked: all of them meet the 401 before the first refresh ends.
        let tasks: Vec<_> = (0..20)
            .map(|_| {
                let (api, id) = (api.clone(), id.clone());
                tokio::spawn(async move { api.force_refresh(&Ctx::default(), &id, "tok-1").await })
            })
            .collect();
        for task in tasks {
            assert_eq!(task.await.unwrap().as_deref(), Some("tok-2"));
        }
        assert_eq!((calls.load(Ordering::SeqCst), stored(&api, &id).await), (2, ("tok-2".into(), "rt-2".into())));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_refresh_ends_when_its_caller_is_dropped() {
        let gate = Arc::new(Semaphore::new(0));
        let (url, calls) = rotating(gate.clone()).await;
        let api = api(&[]).await;
        let id = expired(&api, "claude", &url).await;
        for (n, forced) in [(1, false), (2, true)] {
            let (caller, key) = (api.clone(), id.clone());
            let task = tokio::spawn(async move {
                if forced {
                    caller.force_refresh(&Ctx::default(), &key, "tok-1").await
                } else {
                    caller.secret_for(&Ctx::default(), &key).await.ok()
                }
            });
            while calls.load(Ordering::SeqCst) < n {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
            task.abort();
            assert!(task.await.unwrap_err().is_cancelled());
            gate.add_permits(1);
            // The lock is free once the refresh has ended.
            drop(api.refresh.lock(&id).await);
            assert_eq!(stored(&api, &id).await, (format!("tok-{n}"), format!("rt-{n}")));
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_token_that_could_not_be_saved_serves_and_its_refresh_token_is_used_next() {
        let (url, calls) = rotating(open_gate()).await;
        let api = api(&[]).await;
        let id = expired(&api, "claude", &url).await;
        let sql = "CREATE TRIGGER fail BEFORE UPDATE OF refresh_token ON connections BEGIN SELECT RAISE(FAIL, 'disk write failure'); END;";
        api.store.run(move |db| db.exec(sql, &[])).await.unwrap();
        for _ in 0..2 {
            assert_eq!(api.secret_for(&Ctx::default(), &id).await.as_deref(), Ok("tok-1"));
        }
        assert_eq!((calls.load(Ordering::SeqCst), stored(&api, &id).await), (1, ("stale".into(), "rt-0".into())));
        api.store.run(|db| db.exec("DROP TRIGGER fail", &[])).await.unwrap();
        assert_eq!(api.force_refresh(&Ctx::default(), &id, "tok-1").await.as_deref(), Some("tok-2"));
        // A request that was refused with the old token after the renewal takes the new one.
        assert_eq!(api.force_refresh(&Ctx::default(), &id, "tok-1").await.as_deref(), Some("tok-2"));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(stored(&api, &id).await, ("tok-2".into(), "rt-2".into()));
        assert!(api.refresh.unsaved.lock().is_empty());
        assert_eq!(api.secret_for(&Ctx::default(), &id).await.as_deref(), Ok("tok-2"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_refused_refresh_gives_the_token_on_file() {
        let url = upstream(|_| async { (400, r#"{"error":"invalid_grant"}"#.to_owned()) }).await;
        let api = api(&[]).await;
        let id = expired(&api, "claude", &url).await;
        assert_eq!(api.secret_for(&Ctx::default(), &id).await.as_deref(), Ok("stale"));
        assert_eq!(api.force_refresh(&Ctx::default(), &id, "stale").await, None);
        assert_eq!(stored(&api, &id).await, ("stale".into(), "rt-0".into()));
        // An API key has nothing to refresh, and an unknown connection has no secret.
        let key = connect(&api, "groq", "key").await.id;
        assert_eq!(api.secret_for(&Ctx::default(), &key).await.as_deref(), Ok("key"));
        assert!(!api.is_oauth(&key).await && api.is_oauth(&id).await && api.force_refresh(&Ctx::default(), &key, "key").await.is_none());
        assert_eq!(api.secret_for(&Ctx::default(), "gone").await.unwrap_err(), "connection not found");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_refresh_has_the_encoding_of_the_sign_in() {
        for (provider, want) in [("claude", "application/json"), ("codex", "application/x-www-form-urlencoded")] {
            let url = upstream(move |seen| async move {
                let sent = intact_core::net::header(&seen.headers, "Content-Type");
                if sent == want && brought(&seen) == "rt-0" && seen.body.contains("csec") {
                    (200, r#"{"access_token":"new"}"#.into())
                } else {
                    (400, String::new())
                }
            })
            .await;
            let api = api(&[]).await;
            let id = expired(&api, provider, &url).await;
            assert_eq!(api.secret_for(&Ctx::default(), &id).await.as_deref(), Ok("new"), "{provider}");
            // The provider sent no new refresh token, so the old one stays.
            assert_eq!(stored(&api, &id).await, ("new".into(), "rt-0".into()));
        }
    }
}
