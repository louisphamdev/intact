//! Signing in an OAuth account from the dashboard.
//!
//! Each provider is reached as its own client registers it, so the redirect is the one of that client. On a remote
//! server the browser cannot reach it, and the person pastes the URL, or the code that the page shows, into intact. In a
//! device sign-in intact shows a code, and the person enters it at the provider.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use jiff::{SignedDuration, Timestamp};
use serde::Deserialize;
use serde_json::{Value, json};
use url::form_urlencoded;

use super::Api;
use super::ctx::Ctx;
use super::http::{Req, Writer};
use super::quota_resets::is_uuid;
use intact_core::gojson::{self, null_is_zero, text};
use intact_core::net::Call;
use intact_core::util::{first_non_empty, head, random_bytes, rfc3339, sha256};
use intact_core::{log, object};
use intact_parts::agsecret;
use intact_parts::provider::{self, Def, KIND_OAUTH_CODE, KIND_OAUTH_DEVICE, OAuth};
use intact_store::{Connection, OAuthCreds, PendingLogin};

const GOOGLE_USER_URL: &str = "https://www.googleapis.com/oauth2/v1/userinfo?alt=json";
const GITHUB_USER_URL: &str = "https://api.github.com/user";
const MAX_ANSWER: usize = 1 << 20;

/// The browser sign-in of a built-in provider.
fn builtin(base: &str) -> Option<OAuth> {
    let extra = |pairs: &[(&str, &str)]| pairs.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect();
    Some(match base {
        "claude" => OAuth {
            authorize_url: "https://claude.ai/oauth/authorize".into(),
            token_url: "https://api.anthropic.com/v1/oauth/token".into(),
            client_id: "9d1c250a-e61b-44d9-88ed-5944d1962f5e".into(),
            redirect_uri: "https://console.anthropic.com/oauth/code/callback".into(),
            scope: "org:create_api_key user:profile user:inference".into(),
            json_token: true,
            extra: extra(&[("code", "true")]),
            ..Default::default()
        },
        "codex" => OAuth {
            authorize_url: "https://auth.openai.com/oauth/authorize".into(),
            token_url: "https://auth.openai.com/oauth/token".into(),
            client_id: "app_EMoamEEZ73f0CkXaXp7hrann".into(),
            redirect_uri: "http://localhost:1455/auth/callback".into(),
            scope: "openid profile email offline_access".into(),
            extra: extra(&[("id_token_add_organizations", "true"), ("codex_cli_simplified_flow", "true"), ("originator", "codex_cli_rs")]),
            ..Default::default()
        },
        "antigravity" => OAuth {
            authorize_url: "https://accounts.google.com/o/oauth2/v2/auth".into(),
            token_url: "https://oauth2.googleapis.com/token".into(),
            client_id: agsecret::CLIENT_ID.into(),
            redirect_uri: "http://localhost:51121/oauth-callback".into(),
            scope: ["cloud-platform", "userinfo.email", "userinfo.profile", "cclog", "experimentsandconfigs"]
                .map(|name| format!("https://www.googleapis.com/auth/{name}"))
                .join(" "),
            no_pkce: true,
            extra: extra(&[("access_type", "offline"), ("prompt", "consent")]),
            ..Default::default()
        },
        _ => return None,
    })
}

/// The device sign-in of GitHub, as the Copilot Chat extension does it.
fn github() -> OAuth {
    OAuth {
        device_code_url: "https://github.com/login/device/code".into(),
        token_url: "https://github.com/login/oauth/access_token".into(),
        client_id: "Iv1.b507a08c87ecfe98".into(),
        scope: "read:user".into(),
        ..Default::default()
    }
}

/// The browser sign-in of a provider: built in, or declared.
fn browser_sign_in(id: &str) -> Option<OAuth> {
    builtin(&provider::base(id)).or_else(|| provider::declared(id).filter(|def| def.kind == KIND_OAUTH_CODE)?.oauth)
}

fn device_sign_in(id: &str) -> Option<(Def, OAuth)> {
    let def = provider::declared(id).filter(|def| def.kind == KIND_OAUTH_DEVICE)?;
    let sign_in = def.oauth.clone()?;
    Some((def, sign_in))
}

/// Whether the token endpoint of a provider takes a JSON body. A refresh must use the encoding of the sign-in, or the
/// provider refuses it and the account dies when its first token ends.
pub fn json_token_body(id: &str) -> bool {
    builtin(&provider::base(id)).or_else(|| provider::declared(id)?.oauth).is_some_and(|sign_in| sign_in.json_token)
}

fn random_url_safe<const N: usize>() -> String {
    URL_SAFE_NO_PAD.encode(random_bytes::<N>())
}

/// The code and the state in what the person pasted: the whole redirect URL, "code#state" as the page of Anthropic
/// shows it, or the bare code.
fn parse_callback(input: &str) -> (String, String) {
    let input = input.trim();
    let (page, fragment) = input.split_once('#').unwrap_or((input, ""));
    if let Some((_, query)) = page.split_once('?')
        && query.contains("code=")
    {
        let value =
            |name: &str| form_urlencoded::parse(query.as_bytes()).find(|(k, _)| k == name).map(|(_, v)| v.into_owned()).unwrap_or_default();
        return (value("code"), value("state"));
    }
    (page.to_owned(), fragment.to_owned())
}

/// The claims of an id token. Nobody checks its signature here: it came from the provider itself.
fn id_claims(token: &str) -> Value {
    let parts: Vec<&str> = token.split('.').collect();
    let [_, claims, _] = parts[..] else { return Value::Null };
    URL_SAFE_NO_PAD.decode(claims).ok().and_then(|raw| gojson::parse(&raw).ok()).unwrap_or_default()
}

/// Posts to an endpoint of a sign-in, as JSON or as a form, and gives the status with the body.
async fn post(ctx: &Ctx, url: &str, fields: &BTreeMap<&str, &str>, as_json: bool) -> Result<(u16, Vec<u8>), String> {
    let form: Vec<_> = fields.iter().map(|(k, v)| (*k, *v)).collect();
    let call = if as_json { Call::post_json(url, &json!(fields)) } else { Call::post_form(url, &form) };
    send(ctx, call.header("Accept", "application/json")).await
}

async fn send(ctx: &Ctx, call: Call) -> Result<(u16, Vec<u8>), String> {
    let work = async {
        let mut answer = call.send().await?;
        Ok((answer.status, answer.read_some(MAX_ANSWER).await.0))
    };
    ctx.run(work).await
}

/// One text of a user record, for the name of the account. "" when the provider does not give it.
async fn user_field(ctx: &Ctx, url: &str, authorization: &str, field: &str) -> String {
    let answer = send(ctx, Call::get(url).header("Authorization", authorization)).await;
    let user: Value = answer.ok().and_then(|(_, raw)| gojson::parse_first(&raw).ok()).unwrap_or_default();
    text(&user[field]).to_owned()
}

/// The answer to a code exchange, once it holds a token.
fn exchanged_token(status: u16, raw: &[u8]) -> Result<Value, String> {
    let answer = gojson::parse_exact(raw).unwrap_or_default();
    if status < 300 && !text(&answer["access_token"]).is_empty() {
        return Ok(answer);
    }
    let raw = String::from_utf8_lossy(raw);
    let why = first_non_empty(&[text(&answer["error_description"]), text(&answer["error"]), raw.trim()]);
    Err(format!("token exchange failed ({status}): {why}"))
}

// ---------- the browser sign-in ----------

#[derive(Default, Deserialize)]
#[serde(default)]
struct StartBody {
    #[serde(deserialize_with = "null_is_zero")]
    label: String,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct FinishBody {
    #[serde(deserialize_with = "null_is_zero")]
    state: String,
    #[serde(deserialize_with = "null_is_zero")]
    input: String,
    #[serde(deserialize_with = "null_is_zero")]
    label: String,
}

impl Api {
    /// Begins a sign-in: the URL to open, or a device code to enter.
    pub async fn login_start(self: &Arc<Self>, r: &mut Req, w: &mut Writer) {
        let id = r.var("provider").to_owned();
        if id == "github" {
            return start_device(&r.ctx, w, &github(), true).await;
        }
        if let Some((_, sign_in)) = device_sign_in(&id) {
            return start_device(&r.ctx, w, &sign_in, false).await;
        }
        let Some(sign_in) = browser_sign_in(&id) else {
            return w.error(404, "this provider has no sign-in").await;
        };
        // Google refuses the code without it, so it must be there before the person signs in.
        if provider::base(&id) == "antigravity"
            && let Err(err) = self.ensure_antigravity_secret().await
        {
            let help = "set INTACT_ANTIGRAVITY_CLIENT_SECRET and restart intact (see docs/providers.md)";
            return w.error(400, &format!("intact could not get the client secret of the Antigravity app ({err}): {help}")).await;
        }
        let body: StartBody = r.read_json(4 << 10).await.unwrap_or_default();
        let pending = PendingLogin {
            provider: id,
            state: random_url_safe::<24>(),
            verifier: random_url_safe::<48>(),
            label: body.label.trim().to_owned(),
            ..Default::default()
        };
        let url = authorize_url(&sign_in, &pending);
        let answer = json!({"url": url, "state": pending.state, "redirect": sign_in.redirect_uri});
        if self.store.run(move |db| db.put_pending_login(&pending)).await.is_err() {
            return w.error(500, "cannot start the sign-in").await;
        }
        w.json(&answer).await;
    }

    /// Exchanges the pasted code for tokens and stores the account.
    pub async fn login_finish(self: &Arc<Self>, r: &mut Req, w: &mut Writer) {
        let Some(body) = r.read_json::<Option<FinishBody>>(64 << 10).await else {
            return w.error(400, "bad json").await;
        };
        let body = body.unwrap_or_default();
        let (code, state) = parse_callback(&body.input);
        // This comes before the sign-in is used up, so a wrong paste can be corrected.
        if !state.is_empty() && state != body.state || code.is_empty() {
            return w.error(400, "the pasted URL or code does not belong to this sign-in").await;
        }
        let pending = self.store.run(move |db| db.take_pending_login(&body.state)).await;
        let Some(mut pending) = pending.filter(|p| p.provider == r.var("provider")) else {
            return w.error(400, "this sign-in expired (30 minutes) or was already used; start again").await;
        };
        if !body.label.trim().is_empty() {
            pending.label = body.label.trim().to_owned();
        }
        let sign_in = browser_sign_in(&pending.provider).unwrap_or_default();
        match self.exchange_login(&r.ctx, sign_in, &pending, &code).await {
            Ok(connection) => w.json(&object! {"connection": connection}).await,
            Err(err) => w.error(502, &err).await,
        }
    }

    async fn exchange_login(&self, ctx: &Ctx, mut sign_in: OAuth, pending: &PendingLogin, code: &str) -> Result<Connection, String> {
        let base = provider::base(&pending.provider);
        if base == "antigravity" {
            sign_in.client_secret = self.antigravity_client_secret().await;
        }
        let mut fields = BTreeMap::from([
            ("grant_type", "authorization_code"),
            ("client_id", &sign_in.client_id),
            ("code", code),
            ("redirect_uri", &sign_in.redirect_uri),
        ]);
        if !sign_in.no_pkce {
            fields.insert("code_verifier", &pending.verifier);
        }
        if sign_in.json_token {
            fields.insert("state", &pending.state);
        }
        if !sign_in.client_secret.is_empty() {
            fields.insert("client_secret", &sign_in.client_secret);
        }
        let (status, raw) = post(ctx, &sign_in.token_url, &fields, sign_in.json_token).await?;
        let token = exchanged_token(status, &raw)?;

        let claims = id_claims(text(&token["id_token"]));
        let email = match base.as_str() {
            "claude" => text(&token["account"]["email_address"]).to_owned(),
            "antigravity" => user_field(ctx, GOOGLE_USER_URL, &format!("Bearer {}", text(&token["access_token"])), "email").await,
            _ => text(&claims["email"]).to_owned(),
        };
        let mut meta = BTreeMap::new();
        if base == "codex" && !email.is_empty() {
            let account = text(&claims["https://api.openai.com/auth"]["chatgpt_account_id"]);
            meta.insert("chatgptAccountId".to_owned(), account.to_owned());
        }
        let label = first_non_empty(&[&pending.label, &email, &pending.provider]);
        let connection = self.save_account(&pending.provider, label, &token, &sign_in, meta).await?;
        let org = text(&token["organization"]["uuid"]);
        if base == "claude"
            && is_uuid(org)
            && let Err(err) = self.set_claude_org(&connection.id, org).await
        {
            log!("store claudeOrgId for {}: {err}", connection.id);
        }
        Ok(connection)
    }

    /// Stores a signed-in account with all that it needs, or nothing: without its refresh configuration it dies when its
    /// token ends, and without its account id it routes wrong.
    async fn save_account(
        &self,
        provider: &str,
        label: &str,
        token: &Value,
        sign_in: &OAuth,
        meta: BTreeMap<String, String>,
    ) -> Result<Connection, String> {
        let (provider, label, access) = (provider.to_owned(), label.to_owned(), text(&token["access_token"]).to_owned());
        let lasts = token["expires_in"].as_i64().filter(|seconds| *seconds > 0).map(SignedDuration::from_secs);
        let creds = OAuthCreds {
            refresh_token: text(&token["refresh_token"]).to_owned(),
            token_url: sign_in.token_url.clone(),
            client_id: sign_in.client_id.clone(),
            client_secret: sign_in.client_secret.clone(),
            expires_at: lasts.and_then(|lasts| Timestamp::now().checked_add(lasts).ok()).map(rfc3339).unwrap_or_default(),
        };
        let save = move |db: &mut intact_store::Db| {
            let connection = db.create_connection(&provider, &label, &access)?;
            if !creds.refresh_token.is_empty() || !creds.token_url.is_empty() {
                db.set_oauth(&connection.id, &creds)?;
            }
            if !meta.is_empty() {
                db.set_meta(&connection.id, &meta)?;
            }
            Ok(connection)
        };
        self.store.run(move |db| db.tx(save)).await.map_err(|err| err.to_string())
    }
}

fn authorize_url(sign_in: &OAuth, pending: &PendingLogin) -> String {
    let challenge = URL_SAFE_NO_PAD.encode(sha256(pending.verifier.as_bytes()));
    let mut query = BTreeMap::from([
        ("client_id", sign_in.client_id.as_str()),
        ("response_type", "code"),
        ("redirect_uri", &sign_in.redirect_uri),
        ("scope", &sign_in.scope),
        ("state", &pending.state),
    ]);
    if !sign_in.no_pkce {
        query.extend([("code_challenge", challenge.as_str()), ("code_challenge_method", "S256")]);
    }
    query.extend(sign_in.extra.iter().map(|(k, v)| (k.as_str(), v.as_str())));
    let query = form_urlencoded::Serializer::new(String::new()).extend_pairs(query).finish();
    format!("{}?{query}", sign_in.authorize_url)
}

// ---------- the client secret of Antigravity ----------

const ANTIGRAVITY_SECRET: &str = "antigravity.client_secret";
/// The package of the app has about 160 MB.
const FIND_TIMEOUT: Duration = Duration::from_secs(5 * 60);

impl Api {
    /// The secret of the installed client: from the environment, an account, or what this install found. The source
    /// carries none.
    async fn antigravity_client_secret(&self) -> String {
        if let Some(secret) = std::env::var("INTACT_ANTIGRAVITY_CLIENT_SECRET").ok().filter(|s| !s.is_empty()) {
            return secret;
        }
        let read = |db: &mut intact_store::Db| {
            let sql = "SELECT client_secret FROM connections WHERE provider = 'antigravity' AND client_secret <> '' LIMIT 1";
            let of_account = db.query_row(sql, &[]).ok().flatten().map(|row| row.str(0));
            of_account.unwrap_or_else(|| db.get_setting(ANTIGRAVITY_SECRET).unwrap_or_default())
        };
        self.store.run(read).await
    }

    /// Finds the secret once per install, and keeps it. A second sign-in waits for the lookup of the first one. The
    /// lookup does not end with the request: a tunnel can drop a slow one, and the next try must find the secret.
    async fn ensure_antigravity_secret(&self) -> Result<(), String> {
        let _one = self.ag_secret.lock().await;
        if !self.antigravity_client_secret().await.is_empty() {
            return Ok(());
        }
        let (secret, source) = Ctx::default().within(FIND_TIMEOUT).run(self.find_antigravity_secret()).await?;
        self.store.run(move |db| db.set_setting(ANTIGRAVITY_SECRET, &secret)).await.map_err(|err| err.to_string())?;
        log!("antigravity: client secret read from {source}");
        Ok(())
    }

    /// Reads the secret from an installed app, else from the package of the app at Google.
    async fn find_antigravity_secret(&self) -> Result<(String, &str), String> {
        // A test run names a fake repository.
        if let Some(url) = self.base_override.get("antigravity-repository") {
            return Ok((agsecret::from_repository(url).await?, url));
        }
        let installed = tokio::task::spawn_blocking(|| agsecret::from_installed_app(&agsecret::installed_app_paths()));
        if let Ok(Some(secret)) = installed.await {
            return Ok((secret, "the installed Antigravity app"));
        }
        Ok((agsecret::from_repository(agsecret::REPOSITORY_URL).await?, agsecret::REPOSITORY_URL))
    }
}

// ---------- the device sign-in ----------

/// The answer of a device code endpoint (RFC 8628). Some providers say `verification_url`.
#[derive(Default, Deserialize)]
#[serde(default)]
struct DeviceCode {
    #[serde(deserialize_with = "null_is_zero")]
    device_code: String,
    #[serde(deserialize_with = "null_is_zero")]
    user_code: String,
    #[serde(deserialize_with = "null_is_zero")]
    verification_uri: String,
    #[serde(deserialize_with = "null_is_zero")]
    verification_url: String,
    #[serde(deserialize_with = "null_is_zero")]
    verification_uri_complete: String,
    #[serde(deserialize_with = "null_is_zero")]
    interval: i64,
    #[serde(deserialize_with = "null_is_zero")]
    expires_in: i64,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct PollBody {
    #[serde(deserialize_with = "null_is_zero")]
    device_code: String,
    #[serde(deserialize_with = "null_is_zero")]
    label: String,
}

fn unreachable(is_github: bool) -> &'static str {
    if is_github { "github unreachable" } else { "the provider is unreachable" }
}

/// Asks for a device code, and shows what the person must enter and where.
async fn start_device(ctx: &Ctx, w: &mut Writer, sign_in: &OAuth, is_github: bool) {
    let mut fields = BTreeMap::from([("client_id", sign_in.client_id.as_str())]);
    if !sign_in.scope.is_empty() {
        fields.insert("scope", &sign_in.scope);
    }
    let Ok((_, raw)) = post(ctx, &sign_in.device_code_url, &fields, sign_in.json_token).await else {
        return w.error(502, unreachable(is_github)).await;
    };
    let code: DeviceCode = gojson::parse_first(&raw).unwrap_or_default();
    if code.device_code.is_empty() {
        let raw = String::from_utf8_lossy(&raw);
        let why = if is_github {
            "github gave no device code".into()
        } else {
            format!("the provider gave no device code: {}", head(&raw, 200).trim())
        };
        return w.error(502, &why).await;
    }
    let page = first_non_empty(&[&code.verification_uri_complete, &code.verification_uri, &code.verification_url, &sign_in.verify_url]);
    let answer = json!({
        "device": true, "deviceCode": code.device_code, "userCode": code.user_code, "verificationUri": page,
        "interval": code.interval, "expiresIn": code.expires_in,
    });
    w.json(&answer).await;
}

impl Api {
    pub async fn github_device_poll(self: &Arc<Self>, r: &mut Req, w: &mut Writer) {
        self.poll_device(r, w, "github", "github", &github()).await;
    }

    pub async fn device_poll(self: &Arc<Self>, r: &mut Req, w: &mut Writer) {
        let Some((def, sign_in)) = device_sign_in(r.var("provider")) else {
            return w.error(404, "this provider has no device sign-in").await;
        };
        self.poll_device(r, w, &def.id, &def.name, &sign_in).await;
    }

    /// Asks whether the person has approved the device code, and stores the account when they have.
    async fn poll_device(&self, r: &mut Req, w: &mut Writer, id: &str, name: &str, sign_in: &OAuth) {
        let is_github = id == "github";
        let body: PollBody = r.read_json(4 << 10).await.unwrap_or_default();
        if body.device_code.is_empty() {
            return w.error(400, "deviceCode is required").await;
        }
        let mut fields = BTreeMap::from([
            ("client_id", sign_in.client_id.as_str()),
            ("device_code", &body.device_code),
            ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
        ]);
        if !sign_in.client_secret.is_empty() {
            fields.insert("client_secret", &sign_in.client_secret);
        }
        let Ok((_, raw)) = post(&r.ctx, &sign_in.token_url, &fields, sign_in.json_token).await else {
            return w.error(502, unreachable(is_github)).await;
        };
        let answer: Value = gojson::parse_first(&raw).unwrap_or_default();
        let (token, error) = (text(&answer["access_token"]), text(&answer["error"]));
        if token.is_empty() {
            if matches!(error, "authorization_pending" | "slow_down") {
                return w.json(&json!({"status": "pending"})).await;
            }
            let why = first_non_empty(&[text(&answer["error_description"]), error, "sign-in failed"]);
            return w.error(400, &format!("{name}: {why}")).await;
        }
        let (user, kept) = if is_github {
            // A GitHub token has no end, so there is nothing to refresh.
            (user_field(&r.ctx, GITHUB_USER_URL, &format!("token {token}"), "login").await, &OAuth::default())
        } else {
            (text(&id_claims(text(&answer["id_token"]))["email"]).to_owned(), sign_in)
        };
        let label = first_non_empty(&[body.label.trim(), &user, name]);
        match self.save_account(id, label, &answer, kept, BTreeMap::new()).await {
            Ok(connection) => w.json(&object! {"status": "done", "connection": connection}).await,
            Err(_) => w.error(500, "cannot store the account").await,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use hyper::Method;

    use super::*;
    use crate::httpapi::oauth::tests::{Seen, api, upstream, upstream_bytes};
    use intact_core::net::header;

    const ORG: &str = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";

    #[test]
    fn a_pasted_text_gives_the_code_and_the_state() {
        for (input, code, state) in [
            ("http://localhost:1455/auth/callback?code=a%2Fb&scope=x&state=s1", "a/b", "s1"),
            ("http://x/cb?state=s1&code=abc#_", "abc", "s1"),
            ("abc#s2", "abc", "s2"),
            (" abc  ", "abc", ""),
            ("http://x/cb?error=denied", "http://x/cb?error=denied", ""),
            ("", "", ""),
        ] {
            assert_eq!(parse_callback(input), (code.to_owned(), state.to_owned()), "{input}");
        }
    }

    fn id_token(claims: &Value) -> String {
        format!("h.{}.s", URL_SAFE_NO_PAD.encode(claims.to_string()))
    }

    fn request(path: &str, provider: &str, body: &Value) -> Req {
        let mut r = Req::internal(Ctx::default(), path, body.to_string());
        r.method = Method::POST;
        r.vars = vec![("provider", provider.to_owned())];
        r
    }

    fn answer(w: &Writer) -> (u16, Value) {
        (w.status(), gojson::parse(w.body()).unwrap())
    }

    async fn start(api: &Arc<Api>, provider: &str, body: &Value) -> (u16, Value) {
        let mut w = Writer::memory();
        api.login_start(&mut request("/oauth/x/start", provider, body), &mut w).await;
        answer(&w)
    }

    async fn finish(api: &Arc<Api>, provider: &str, body: &Value) -> (u16, Value) {
        let mut w = Writer::memory();
        api.login_finish(&mut request("/oauth/x/finish", provider, body), &mut w).await;
        answer(&w)
    }

    fn refused(text: &str) -> (u16, Value) {
        (400, json!({"error": text}))
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_sign_in_starts_with_the_url_of_the_client() {
        let api = api(&[]).await;
        let (status, started) = start(&api, "codex", &json!({"label": " Work "})).await;
        let (state, url) = (text(&started["state"]).to_owned(), url::Url::parse(text(&started["url"])).unwrap());
        assert_eq!(
            (status, &started["redirect"], url.host_str()),
            (200, &json!("http://localhost:1455/auth/callback"), Some("auth.openai.com"))
        );
        let query: BTreeMap<String, String> = url.query_pairs().into_owned().collect();
        let names: Vec<&str> = query.keys().map(String::as_str).collect();
        let want = concat!(
            "client_id code_challenge code_challenge_method codex_cli_simplified_flow id_token_add_organizations originator ",
            "redirect_uri response_type scope state",
        );
        assert_eq!(
            (names.join(" ").as_str(), &query["state"], query["scope"].as_str()),
            (want, &state, "openid profile email offline_access")
        );

        let mixed = refused("the pasted URL or code does not belong to this sign-in");
        let gone = refused("this sign-in expired (30 minutes) or was already used; start again");
        for (provider, state, input, want) in [
            ("codex", state.as_str(), "http://localhost:1455/auth/callback?code=x&state=other", &mixed),
            ("codex", &state, " ", &mixed),
            ("codex", "other", "code", &gone),
            // The wrong pastes left the sign-in alone. This one uses it up.
            ("claude", &state, "code", &gone),
            ("codex", &state, "code", &gone),
        ] {
            assert_eq!(&finish(&api, provider, &json!({"state": state, "input": input})).await, want, "{provider} {input}");
        }
        assert_eq!(finish(&api, "codex", &json!([])).await, refused("bad json"));
        assert_eq!(start(&api, "groq", &json!({})).await, (404, json!({"error": "this provider has no sign-in"})));

        let (_, started) = start(&api, "claude", &json!({"label": " Work "})).await;
        let state = text(&started["state"]).to_owned();
        let pending = api.store.run(move |db| db.take_pending_login(&state)).await.unwrap();
        let url = authorize_url(&browser_sign_in("claude").unwrap(), &PendingLogin { verifier: "v".into(), ..pending.clone() });
        assert_eq!((pending.label.as_str(), pending.verifier.len(), url.contains("&code=true&")), ("Work", 64, true));
        assert!(url.contains(&format!("code_challenge={}&", URL_SAFE_NO_PAD.encode(sha256(b"v")))), "{url}");
        assert!(!authorize_url(&browser_sign_in("antigravity").unwrap(), &pending).contains("code_challenge"));
    }

    /// Signs in at a test server, and gives what it got with the account that was stored.
    async fn exchange(provider: &str, label: &str, status: u16, body: Value) -> Result<(Seen, Connection, OAuthCreds), String> {
        let seen = Arc::new(intact_core::util::Mutex::new(None));
        let kept = seen.clone();
        let url = upstream(move |request| {
            *kept.lock() = Some(request);
            let body = body.to_string();
            async move { (status, body) }
        })
        .await;
        let api = api(&[]).await;
        let sign_in = OAuth { token_url: url, ..browser_sign_in(provider).unwrap() };
        let pending = PendingLogin {
            provider: provider.into(),
            state: "st".into(),
            verifier: "ve".into(),
            label: label.into(),
            ..Default::default()
        };
        let made = api.exchange_login(&Ctx::default(), sign_in, &pending, "co de").await;
        let left = api.store.run(|db| db.list_connections()).await.unwrap();
        assert_eq!(left.len(), usize::from(made.is_ok()));
        let id = made?.id;
        let stored = left.into_iter().find(|c| c.id == id).unwrap();
        let creds = api.store.run(move |db| db.oauth(&id)).await.unwrap();
        Ok((seen.lock().take().unwrap(), stored, creds))
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_code_becomes_an_account() {
        let token = json!({
            "access_token": "at", "refresh_token": "rt", "expires_in": 3600,
            "account": {"email_address": "a@b.c"}, "organization": {"uuid": ORG},
        });
        let (seen, stored, creds) = exchange("claude", "", 200, token.clone()).await.unwrap();
        let sent = json!({
            "client_id": "9d1c250a-e61b-44d9-88ed-5944d1962f5e", "code": "co de", "code_verifier": "ve",
            "grant_type": "authorization_code",
            "redirect_uri": "https://console.anthropic.com/oauth/code/callback", "state": "st"});
        assert_eq!((header(&seen.headers, "Content-Type").as_str(), seen.body), ("application/json", sent.to_string()));
        assert_eq!((stored.label.as_str(), stored.meta["claudeOrgId"].as_str(), creds.refresh_token.as_str()), ("a@b.c", ORG, "rt"));
        let lasts = intact_store::parse_rfc3339(&creds.expires_at).unwrap().duration_since(Timestamp::now()).as_secs();
        assert!((3590..=3600).contains(&lasts), "{lasts}");
        assert_eq!(exchange("claude", "Mine", 200, token).await.unwrap().1.label, "Mine");

        let claims = json!({"email": "x@y.z", "https://api.openai.com/auth": {"chatgpt_account_id": "acc"}});
        let (seen, stored, creds) = exchange("codex", "", 200, json!({"access_token": "at", "id_token": id_token(&claims)})).await.unwrap();
        let sent = concat!(
            "client_id=app_EMoamEEZ73f0CkXaXp7hrann&code=co+de&code_verifier=ve&grant_type=authorization_code",
            "&redirect_uri=http%3A%2F%2Flocalhost%3A1455%2Fauth%2Fcallback",
        );
        assert_eq!((header(&seen.headers, "Content-Type").as_str(), seen.body.as_str()), ("application/x-www-form-urlencoded", sent));
        assert_eq!((stored.label.as_str(), stored.meta["chatgptAccountId"].as_str(), creds.expires_at.as_str()), ("x@y.z", "acc", ""));
        let (_, stored, _) = exchange("codex", "", 200, json!({"access_token": "at", "id_token": "h.x.s"})).await.unwrap();
        assert_eq!((stored.label.as_str(), stored.meta.len()), ("codex", 0));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_refused_code_makes_no_account() {
        for (status, body, want) in [
            (400, json!({"error": "invalid_grant", "error_description": "Code used"}), "token exchange failed (400): Code used"),
            (400, json!({"error": "invalid_grant"}), "token exchange failed (400): invalid_grant"),
            (403, json!({"error": {"message": "no"}}), "token exchange failed (403): {\"error\":{\"message\":\"no\"}}"),
            (200, json!({}), "token exchange failed (200): {}"),
            (302, json!({"access_token": "at"}), "token exchange failed (302): {\"access_token\":\"at\"}"),
        ] {
            assert_eq!(exchange("claude", "", status, body).await.map(|_| ()).unwrap_err(), want);
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn an_account_that_cannot_be_stored_whole_is_not_stored() {
        let api = api(&[]).await;
        let sql = "CREATE TRIGGER fail BEFORE UPDATE OF meta ON connections BEGIN SELECT RAISE(FAIL, 'disk write failure'); END;";
        api.store.run(move |db| db.exec(sql, &[])).await.unwrap();
        let meta = BTreeMap::from([("k".to_owned(), "v".to_owned())]);
        let saved = api.save_account("codex", "l", &json!({"access_token": "at"}), &OAuth::default(), meta).await;
        assert!(saved.unwrap_err().contains("disk write failure"));
        assert!(api.store.run(|db| db.list_connections()).await.unwrap().is_empty());
    }

    #[test]
    fn a_refresh_uses_the_encoding_of_the_sign_in() {
        for (provider, want) in [("claude", true), ("codex", false), ("antigravity", false), ("groq", false), ("", false)] {
            assert_eq!(json_token_body(provider), want, "{provider}");
        }
    }

    /// The device endpoints of a provider: the user code and the device code say what they answer.
    async fn device_server(code: Value) -> OAuth {
        let url = upstream(move |seen| {
            let code = code.to_string();
            async move {
                let sent: BTreeMap<String, String> = form_urlencoded::parse(seen.body.as_bytes()).into_owned().collect();
                if seen.path == "/code" {
                    assert_eq!((sent["client_id"].as_str(), sent["scope"].as_str()), ("cid", "all"));
                    return (200, code);
                }
                assert_eq!(sent["client_secret"], "sec");
                assert_eq!(sent["grant_type"], "urn:ietf:params:oauth:grant-type:device_code");
                match sent["device_code"].as_str() {
                    "ok" => {
                        let id = id_token(&json!({"email": "x@y.z"}));
                        (200, json!({"access_token": "at", "refresh_token": "rt", "expires_in": 60, "id_token": id}).to_string())
                    }
                    "html" => (500, "<html>".into()),
                    error => (400, json!({"error": error, "error_description": if error == "denied" { "No" } else { "" }}).to_string()),
                }
            }
        })
        .await;
        OAuth {
            device_code_url: format!("{url}/code"),
            token_url: format!("{url}/token"),
            verify_url: "https://verify".into(),
            client_id: "cid".into(),
            client_secret: "sec".into(),
            scope: "all".into(),
            ..Default::default()
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_device_code_is_shown_with_its_page() {
        let dead = "http://127.0.0.1:1";
        for (code, status, want) in [
            (
                json!({"device_code": "d", "user_code": "U", "interval": 5, "expires_in": 900}),
                200,
                json!({"verificationUri": "https://verify", "interval": 5, "expiresIn": 900}),
            ),
            (
                json!({"device_code": "d", "user_code": "U", "verification_url": "u"}),
                200,
                json!({"verificationUri": "u", "interval": 0, "expiresIn": 0}),
            ),
            (
                json!({"device_code": "d", "user_code": "U", "verification_url": "u", "verification_uri": "i"}),
                200,
                json!({"verificationUri": "i", "interval": 0, "expiresIn": 0}),
            ),
            (
                json!({"device_code": "d", "user_code": "U", "verification_uri": "i", "verification_uri_complete": "c"}),
                200,
                json!({"verificationUri": "c", "interval": 0, "expiresIn": 0}),
            ),
            (json!({"error": "off"}), 502, json!({"error": "the provider gave no device code: {\"error\":\"off\"}"})),
        ] {
            let mut w = Writer::memory();
            start_device(&Ctx::default(), &mut w, &device_server(code).await, false).await;
            let mut want = want;
            if status == 200 {
                want.as_object_mut()
                    .unwrap()
                    .extend(json!({"device": true, "deviceCode": "d", "userCode": "U"}).as_object().unwrap().clone());
            }
            assert_eq!(answer(&w), (status, want));
        }
        for (is_github, want) in [(true, "github unreachable"), (false, "the provider is unreachable")] {
            let mut w = Writer::memory();
            start_device(&Ctx::default(), &mut w, &OAuth { device_code_url: dead.into(), ..Default::default() }, is_github).await;
            assert_eq!(answer(&w), (502, json!({"error": want})));
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn an_approved_device_code_becomes_an_account() {
        let (api, sign_in) = (api(&[]).await, device_server(json!({})).await);
        let poll = async |body: Value| {
            let mut w = Writer::memory();
            api.poll_device(&mut request("/oauth/x/poll", "acme", &body), &mut w, "acme", "Acme", &sign_in).await;
            answer(&w)
        };
        for (code, want) in [
            ("", refused("deviceCode is required")),
            ("authorization_pending", (200, json!({"status": "pending"}))),
            ("slow_down", (200, json!({"status": "pending"}))),
            ("denied", refused("Acme: No")),
            ("expired_token", refused("Acme: expired_token")),
            ("html", refused("Acme: sign-in failed")),
        ] {
            assert_eq!(poll(json!({"deviceCode": code})).await, want, "{code}");
        }
        for (label, want) in [("", "x@y.z"), (" Mine ", "Mine")] {
            let (status, done) = poll(json!({"deviceCode": "ok", "label": label})).await;
            assert_eq!(
                (status, &done["status"], &done["connection"]["label"], &done["connection"]["provider"]),
                (200, &json!("done"), &json!(want), &json!("acme"))
            );
            let id = text(&done["connection"]["id"]).to_owned();
            let creds = api.store.run(move |db| db.oauth(&id)).await.unwrap();
            assert_eq!(
                (creds.refresh_token.as_str(), &creds.token_url, creds.client_secret.as_str(), creds.expires_at.is_empty()),
                ("rt", &sign_in.token_url, "sec", false)
            );
        }
    }

    /// The data.tar.xz of an Antigravity package. Its main.js holds "GOCSPX-" and twenty zeros.
    const APP: &str = "\
        _Td6WFoAAAFpIt42AgAhARwAAAAQz1jM4Af_AKFdABcLyyeJ8u037UHTqbAmNzCGuYZDpHULI5nmB2o2LGrttyx0WSBmD-vPoBut\
        2ja3JysW-dYsSnGU5xW6dofCgNttkYYbEBfxFQQhyWoijXePV9xpvrQBmbDqUAfJXXUSG4GvDC7M9eKAN-knHIEu5_2EFqXJAeng\
        yCKiUI5hUjzhKd6p6EZZeHUMCjJTNX_yWx22QgJXhEHVssINXQ7OlaMAAAAAAPasY5cAAbkBgBAAAJuqjzI-MA2LAgAAAAABWVo";

    #[tokio::test(flavor = "current_thread")]
    async fn antigravity_signs_in_only_with_the_client_secret() {
        let lookups = Arc::new(AtomicUsize::new(0));
        let count = lookups.clone();
        let url = upstream_bytes(move |seen| {
            let answer = match seen.path.as_str() {
                "/app.deb" => {
                    let app = URL_SAFE_NO_PAD.decode(APP).unwrap();
                    let head = format!("!<arch>\n{:<16}{:<32}{:<10}`\n", "data.tar.xz", 0, app.len());
                    (200, [head.into_bytes(), app].concat())
                }
                // The first lookup fails.
                _ if count.fetch_add(1, Ordering::SeqCst) == 0 => (503, Vec::new()),
                _ => (200, b"Package: antigravity\nVersion: 1\nFilename: app.deb\n".to_vec()),
            };
            async move { answer }
        });
        let api = api(&[("antigravity-repository", &url.await)]).await;
        let (status, answer) = start(&api, "antigravity", &json!({})).await;
        let error = text(&answer["error"]);
        assert!(status == 400 && error.contains("503") && error.contains("INTACT_ANTIGRAVITY_CLIENT_SECRET"), "{status} {error}");

        // The next two sign-ins come at the same time and share one lookup, whose secret is kept for the next start.
        let body = json!({});
        let (one, two) = tokio::join!(start(&api, "antigravity", &body), start(&api, "antigravity", &body));
        assert!(
            [&one, &two].iter().all(|(status, a)| *status == 200 && text(&a["url"]).contains("accounts.google.com")),
            "{one:?} {two:?}"
        );
        assert_eq!(lookups.load(Ordering::SeqCst), 2);
        let found = format!("GOCSPX-{}", "0".repeat(20));
        assert_eq!(api.store.run(|db| db.get_setting(ANTIGRAVITY_SECRET)).await.unwrap(), found);
        assert_eq!(api.antigravity_client_secret().await, found);

        // The secret of an account comes first.
        let sql = "INSERT INTO connections (id, provider, label, secret, client_secret, is_active, created_at, updated_at)
                   VALUES ('c', 'antigravity', 'l', 's', 'own', 1, '', '')";
        api.store.run(move |db| db.exec(sql, &[])).await.unwrap();
        assert_eq!(api.antigravity_client_secret().await, "own");
        assert_eq!((start(&api, "antigravity", &body).await.0, lookups.load(Ordering::SeqCst)), (200, 2));
    }
}
