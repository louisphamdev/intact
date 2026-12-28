//! The gates in front of the handlers, and the sign-in page.

use std::sync::Arc;

use hyper::Method;

use super::Api;
use super::http::{Req, Writer};
use super::loginguard::{self, DEVICE_COOKIE};
use super::principal::Principal;
use super::routes::Gate;

pub const SESSION_COOKIE: &str = "intact_session";

/// The caller's token from Authorization: Bearer, or from x-api-key, which Anthropic clients send.
fn bearer_token(r: &Req) -> String {
    match r.header("Authorization").strip_prefix("Bearer ") {
        Some(token) => token.to_owned(),
        None => r.header("X-Api-Key"),
    }
}

impl Api {
    fn session(&self, r: &Req) -> bool {
        r.cookie(SESSION_COOKIE).is_some_and(|value| self.auth.as_ref().is_some_and(|auth| auth.valid_session(&value)))
    }

    /// Names the caller in the request, or writes the refusal and returns false.
    pub async fn admit(&self, gate: Gate, r: &mut Req, w: &mut Writer) -> bool {
        let principal = match gate {
            Gate::Open => return true,
            Gate::Session if self.auth.is_none() || self.session(r) => Some(Principal::admin("")),
            Gate::Session => {
                w.redirect(&r.method, 302, "/login").await;
                None
            }
            Gate::Token => self.token_principal(r, w).await,
            Gate::Admin => self.admin_principal(r, w).await,
        };
        let admitted = principal.is_some();
        r.ctx.principal = principal.unwrap_or_default();
        admitted
    }

    /// Says who a request is, when it carries a token that intact knows: the master token of the environment, a
    /// key made in the dashboard with its rate limit, or a signed-in session.
    ///
    /// The master token is admin, and a dashboard key owns only what its key id caused. The key name is a label
    /// for drift and the error log, never a right.
    async fn token_principal(&self, r: &Req, w: &mut Writer) -> Option<Principal> {
        let token = bearer_token(r);
        if !token.is_empty() && self.auth.as_ref().is_some_and(|auth| auth.check_api_token(&format!("Bearer {token}"))) {
            return Some(Principal::admin("env"));
        }
        if let Some(key) = self.store.run(move |db| db.api_key_by_token(&token)).await {
            if key.expired(jiff::Timestamp::now()) {
                w.error(401, "api key expired").await;
                return None;
            }
            if key.rpm > 0
                && let Err(wait) = self.key_lim.allow(&key.id, key.rpm as usize)
            {
                w.set("Retry-After", &(wait.as_secs_f64().ceil() as u64).to_string());
                w.error(429, &format!("api key rate limit: {} requests per minute", key.rpm)).await;
                return None;
            }
            return Some(Principal { admin: false, key_id: key.id, name: key.name, models: key.models.unwrap_or_default() });
        }
        if self.session(r) {
            return Some(Principal::admin("session"));
        }
        if self.auth.is_none() {
            return Some(Principal::admin(""));
        }
        w.error(401, "missing or invalid bearer token").await;
        None
    }

    /// Gates management that can redirect a stored credential or wipe a request. A key made in the dashboard
    /// (handed to a machine for /v1) is refused, so it cannot change a provider's URL, install a body filter,
    /// or read another client's stored data.
    async fn admin_principal(&self, r: &Req, w: &mut Writer) -> Option<Principal> {
        let Some(auth) = &self.auth else { return Some(Principal::admin("")) };
        if self.session(r) {
            return Some(Principal::admin(""));
        }
        let token = bearer_token(r);
        if !token.is_empty() && auth.check_api_token(&format!("Bearer {token}")) {
            return Some(Principal::admin("env"));
        }
        w.error(403, "this action needs the dashboard session or the master token").await;
        None
    }

    /// Whether the caller is trusted for the write and read gates of the contracts.
    pub async fn is_caller_trusted(&self, p: &Principal) -> bool {
        if p.name == super::principal::INTACT_JOB {
            return false;
        }
        if p.admin || p.key_id.is_empty() {
            return p.admin;
        }
        let id = p.key_id.clone();
        self.store.run(move |db| db.is_key_trusted(&id)).await
    }

    // ---------- the sign-in page ----------

    pub async fn login_form(self: &Arc<Self>, _: &mut Req, w: &mut Writer) {
        login_page(w, 200, "").await;
    }

    pub async fn login_submit(self: &Arc<Self>, r: &mut Req, w: &mut Writer) {
        let Some(auth) = &self.auth else { return w.redirect(&r.method, 302, "/").await };
        let form =
            r.header("Content-Type").split(';').next().is_some_and(|t| t.trim().eq_ignore_ascii_case("application/x-www-form-urlencoded"));
        let code = match r.read_body(LOGIN_BODY_MAX).await {
            Ok(body) if form => {
                url::form_urlencoded::parse(&body).find(|(k, _)| k == "totp").map(|(_, v)| v.into_owned()).unwrap_or_default()
            }
            Ok(_) => String::new(),
            Err(_) => return w.error(400, "bad form").await,
        };
        // The attempt is charged before the code is checked, so a flood cannot get more code checks than the
        // lane allows.
        let source = loginguard::source_of(r, |value| auth.device_id(value), self.login.owner_loopback);
        if let Err(wait) = self.login.reserve(&source) {
            w.set("Retry-After", &(wait.as_secs() + 1).to_string());
            return login_page(w, 429, "Too many attempts. Wait a few minutes.").await;
        }
        if !auth.check_code(&code) {
            return login_page(w, 401, "Wrong or expired code. Try again.").await;
        }
        self.login.refund(&source);
        w.add(
            "Set-Cookie",
            &format!("{SESSION_COOKIE}={}; Path=/; Max-Age={}; HttpOnly; Secure; SameSite=Lax", auth.issue_session(), auth.ttl_seconds()),
        );
        // The device cookie grants nothing on its own: it only moves a later wrong code to a budget of the
        // device, which a stranger cannot fill. A browser keeps the device it has, so its budget is not reset.
        let known = r.cookie(DEVICE_COOKIE).filter(|value| auth.device_id(value).is_some());
        // The tunnel terminates TLS and names the scheme of the browser. A plain connection drops a Secure cookie.
        let secure = if r.header("X-Forwarded-Proto").eq_ignore_ascii_case("https") { " Secure;" } else { "" };
        let device = known.unwrap_or_else(|| auth.issue_device());
        w.add("Set-Cookie", &format!("{DEVICE_COOKIE}={device}; Path=/; Max-Age={DEVICE_MAX_AGE}; HttpOnly;{secure} SameSite=Strict"));
        w.redirect(&r.method, 302, "/").await;
    }

    pub async fn logout(self: &Arc<Self>, r: &mut Req, w: &mut Writer) {
        w.add(
            "Set-Cookie",
            &format!("{SESSION_COOKIE}=; Path=/; Expires=Thu, 01 Jan 1970 00:00:00 GMT; Max-Age=0; HttpOnly; Secure; SameSite=Lax"),
        );
        w.redirect(&r.method, 302, "/login").await;
    }
}

/// Caps the sign-in body. The form carries one 6-digit field.
const LOGIN_BODY_MAX: usize = 4 << 10;

/// Longer than any session, because the device cookie keeps a known browser out of the public budget.
const DEVICE_MAX_AGE: u32 = 400 * 24 * 3600;

/// One screen with one TOTP field, drawn as six boxes. Keep it one real input: mobile paste and code autofill
/// arrive as one input event, and six maxlength=1 boxes keep only the first digit.
async fn login_page(w: &mut Writer, status: u16, error: &str) {
    let mut page = include_str!("login.html").replacen("{{ERR}}", error, 1);
    if !error.is_empty() {
        page = page.replacen(r#"class="otp" id="otp""#, r#"class="otp err" id="otp""#, 1);
    }
    w.set("Content-Type", "text/html; charset=utf-8");
    w.write_header(status);
    let _ = w.write(page.as_bytes()).await;
}

// ---------- the two attacks that a bind address cannot stop ----------

/// Whether a request changes state and comes from another site. A request with no Origin header is not
/// cross-site: an API client sends none, and every browser sends one on a cross-origin write.
pub fn cross_site_write(r: &Req) -> bool {
    if matches!(r.method, Method::GET | Method::HEAD | Method::OPTIONS) {
        return false;
    }
    if r.header("Sec-Fetch-Site").eq_ignore_ascii_case("cross-site") {
        return true;
    }
    match r.header("Origin").as_str() {
        "" => false,
        // A sandboxed frame or a redirected form sends "null", which names no site. The scheme does not count:
        // a tunnel gives the browser https and the server plain http, and both carry the same host and port.
        origin => origin.split_once("://").is_none_or(|(_, rest)| {
            let host = rest.split(['/', '?', '#']).next().unwrap_or("");
            host.is_empty() || host != r.host
        }),
    }
}

/// Whether the Host of the request names this machine. With no gate, the Host is the only thing that tells the
/// operator's own browser apart from a name that resolves to 127.0.0.1.
pub fn loopback_host(host: &str) -> bool {
    let name = match host.rsplit_once(':') {
        Some((name, _)) if !name.contains(':') || name.starts_with('[') && name.ends_with(']') => name,
        _ => host,
    };
    matches!(name.trim_start_matches('[').trim_end_matches(']'), "127.0.0.1" | "localhost" | "::1")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::httpapi::ctx::Ctx;
    use intact_core::net::set_header;

    #[test]
    fn only_a_loopback_name_passes_an_open_server() {
        for (host, want) in [
            ("127.0.0.1:20130", true),
            ("localhost", true),
            ("[::1]:1", true),
            ("[::1]", true),
            ("::1", true),
            ("evil.example:20130", false),
            ("127.0.0.1.evil.example", false),
            ("", false),
        ] {
            assert_eq!(loopback_host(host), want, "{host}");
        }
    }

    #[test]
    fn a_write_from_another_site_is_refused() {
        for (method, headers, want) in [
            (Method::POST, &[][..], false),
            (Method::GET, &[("Origin", "https://evil.example")], false),
            (Method::POST, &[("Origin", "https://intact.example")], false),
            (Method::POST, &[("Origin", "https://intact.example:8443")], true),
            (Method::POST, &[("Origin", "null")], true),
            (Method::DELETE, &[("Sec-Fetch-Site", "Cross-Site")], true),
            (Method::POST, &[("Origin", "nonsense")], true),
        ] {
            let mut r = Req::internal(Ctx::default(), "/x", "");
            (r.method, r.host) = (method, "intact.example".into());
            for (name, value) in headers {
                set_header(&mut r.headers, name, value);
            }
            assert_eq!(cross_site_write(&r), want, "{headers:?}");
        }
    }
}
