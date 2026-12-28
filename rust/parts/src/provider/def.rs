use std::collections::BTreeMap;
use std::sync::{PoisonError, RwLock};

use intact_core::gojson::null_is_zero;
use serde::{Deserialize, Serialize};

use super::go_url::http_url;
use super::registry::{Provider, builtin_provider};
use crate::go_quote;

/// A provider declared from the dashboard, the API or MCP, without code: everything intact needs to call it,
/// list its models and add its accounts. Kind decides which fields matter:
///
/// - apikey: an account is an API key (or token) pasted in
/// - oauth-code: an account signs in in the browser; the person pastes back the redirect URL or the code
///   (authorization code + PKCE)
/// - oauth-device: an account signs in with a device code typed on the provider's page (RFC 8628)
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Def {
    #[serde(deserialize_with = "null_is_zero")]
    pub id: String,
    #[serde(skip_serializing_if = "String::is_empty", deserialize_with = "null_is_zero")]
    pub name: String,
    #[serde(skip_serializing_if = "String::is_empty", deserialize_with = "null_is_zero")]
    pub color: String,
    /// An https: or data: image URL.
    #[serde(skip_serializing_if = "String::is_empty", deserialize_with = "null_is_zero")]
    pub icon: String,
    #[serde(deserialize_with = "null_is_zero")]
    pub kind: String,
    /// The request shape: openai (Chat Completions), anthropic (Messages), responses (OpenAI Responses) or
    /// typesafe (System One, passed through untranslated).
    #[serde(deserialize_with = "null_is_zero")]
    pub api: String,
    #[serde(deserialize_with = "null_is_zero")]
    pub base_url: String,
    /// The two carry the credential. Empty: Authorization / "Bearer ", or X-Api-Key / "" for an anthropic API key.
    #[serde(skip_serializing_if = "String::is_empty", deserialize_with = "null_is_zero")]
    pub auth_header: String,
    #[serde(skip_serializing_if = "String::is_empty", deserialize_with = "null_is_zero")]
    pub auth_prefix: String,
    /// Sent on every call (for example anthropic-version).
    #[serde(skip_serializing_if = "BTreeMap::is_empty", deserialize_with = "null_is_zero")]
    pub headers: BTreeMap<String, String>,
    /// These always replace what the caller sent, as a built-in Identity does: an upstream that refuses an
    /// unrecognised client needs the provider's own client to name itself here.
    #[serde(skip_serializing_if = "BTreeMap::is_empty", deserialize_with = "null_is_zero")]
    pub identity: BTreeMap<String, String>,
    /// Where the model list is read: empty means BaseURL + "/models"; "none" means there is no list.
    #[serde(skip_serializing_if = "String::is_empty", deserialize_with = "null_is_zero")]
    pub models_url: String,
    /// Stands in when the list cannot be read.
    #[serde(skip_serializing_if = "Vec::is_empty", deserialize_with = "null_is_zero")]
    pub models: Vec<String>,
    /// Read with the account's credential for its quota, answered as {plan, windows} ({accountId} is filled).
    #[serde(skip_serializing_if = "String::is_empty", deserialize_with = "null_is_zero")]
    pub quota_url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub oauth: Option<OAuth>,
    /// Sends a caller's thinking back as reasoning_content on a tool-call turn, which thinking-mode chat models
    /// (DeepSeek, Kimi) require; a strict OpenAI server can refuse the field.
    #[serde(skip_serializing_if = "std::ops::Not::not", deserialize_with = "null_is_zero")]
    pub replay_reasoning: bool,
    /// The provider refuses a request without stream:true, so intact always asks for a stream and folds it into
    /// one body for a caller that did not ask for one.
    #[serde(skip_serializing_if = "std::ops::Not::not", deserialize_with = "null_is_zero")]
    pub stream_only: bool,
    /// The system prompt of intact's own test calls, for a provider that admits only a coding client's prompt
    /// (xingchi: "You are Codex."). Real calls are left as sent.
    #[serde(skip_serializing_if = "String::is_empty", deserialize_with = "null_is_zero")]
    pub test_system: String,
    /// A fixed def (not stored, not editable).
    #[serde(skip_serializing_if = "std::ops::Not::not", deserialize_with = "null_is_zero")]
    pub builtin: bool,
    /// The built-in provider this one copies: the same upstream, sign-in and behaviour, with its own accounts,
    /// rotation and models. A copy keeps only ID and Name.
    #[serde(skip_serializing_if = "String::is_empty", deserialize_with = "null_is_zero")]
    pub of: String,
}

/// How an account signs in and refreshes.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct OAuth {
    /// oauth-code
    #[serde(skip_serializing_if = "String::is_empty", deserialize_with = "null_is_zero")]
    pub authorize_url: String,
    /// oauth-device
    #[serde(skip_serializing_if = "String::is_empty", deserialize_with = "null_is_zero")]
    pub device_code_url: String,
    /// The page the person opens with the device code, when the device answer does not name one.
    #[serde(skip_serializing_if = "String::is_empty", deserialize_with = "null_is_zero")]
    pub verify_url: String,
    #[serde(deserialize_with = "null_is_zero")]
    pub token_url: String,
    #[serde(deserialize_with = "null_is_zero")]
    pub client_id: String,
    #[serde(skip_serializing_if = "String::is_empty", deserialize_with = "null_is_zero")]
    pub client_secret: String,
    #[serde(skip_serializing_if = "String::is_empty", deserialize_with = "null_is_zero")]
    pub scope: String,
    /// oauth-code
    #[serde(skip_serializing_if = "String::is_empty", deserialize_with = "null_is_zero")]
    pub redirect_uri: String,
    /// For a provider that refuses PKCE.
    #[serde(rename = "noPkce", skip_serializing_if = "std::ops::Not::not", deserialize_with = "null_is_zero")]
    pub no_pkce: bool,
    /// Sends token requests as JSON instead of a form.
    #[serde(skip_serializing_if = "std::ops::Not::not", deserialize_with = "null_is_zero")]
    pub json_token: bool,
    /// Added to the authorize URL (such as access_type=offline).
    #[serde(skip_serializing_if = "BTreeMap::is_empty", deserialize_with = "null_is_zero")]
    pub extra: BTreeMap<String, String>,
}

pub const KIND_API_KEY: &str = "apikey";
pub const KIND_OAUTH_CODE: &str = "oauth-code";
pub const KIND_OAUTH_DEVICE: &str = "oauth-device";

fn def_id(id: &str) -> bool {
    let plain = |c: u8| c.is_ascii_lowercase() || c.is_ascii_digit();
    let b = id.as_bytes();
    matches!(b.first(), Some(&c) if plain(c)) && b.len() <= 40 && b.iter().all(|&c| plain(c) || c == b'-')
}

/// The URL is valid once {accountId} is filled.
fn templated_url(url: &str) -> bool {
    http_url(&url.replace("{accountId}", "x"))
}

impl Def {
    /// Fills defaults and checks a def; the error names the field.
    pub fn normalize(&mut self) -> Result<(), String> {
        // Go maps each character by itself: no other length and no final sigma.
        let lower: String = self.id.chars().map(|c| c.to_lowercase().next().unwrap_or(c)).collect();
        self.id = lower.trim().to_owned();
        self.base_url = self.base_url.trim().trim_end_matches('/').to_owned();
        let fail = |text: &str| Err(text.to_owned());
        if !def_id(&self.id) {
            return fail("id: lowercase letters, digits and -, up to 40");
        }
        if builtin_provider(&self.id).is_some() {
            return Err(format!("id: {} is a built-in provider", go_quote(&self.id)));
        }
        if self.name.is_empty() {
            self.name = self.id.clone();
        }
        if !self.of.is_empty() {
            if builtin_provider(&self.of).is_none() {
                return fail("of: the id of a built-in provider");
            }
            let (id, name, of) = (std::mem::take(&mut self.id), std::mem::take(&mut self.name), std::mem::take(&mut self.of));
            *self = Def { id, name, of, ..Def::default() };
            return Ok(());
        }
        if self.kind.is_empty() {
            self.kind = KIND_API_KEY.to_owned();
        }
        if self.api.is_empty() {
            self.api = "openai".to_owned();
        }
        if !matches!(self.api.as_str(), "openai" | "anthropic" | "responses" | "typesafe") {
            return fail("api: openai, anthropic, responses or typesafe");
        }
        if self.replay_reasoning && self.api != "openai" {
            return fail("replayReasoning: only for api openai (Chat Completions)");
        }
        if self.stream_only && self.api != "openai" {
            return fail("streamOnly: only for api openai (Chat Completions)");
        }
        if !templated_url(&self.base_url) {
            return fail("baseUrl: an http(s) URL");
        }
        if !self.models_url.is_empty() && self.models_url != "none" && !templated_url(&self.models_url) {
            return fail("modelsUrl: an http(s) URL, or none");
        }
        self.quota_url = self.quota_url.trim().to_owned();
        if !self.quota_url.is_empty() && !templated_url(&self.quota_url) {
            return fail("quotaUrl: an http(s) URL");
        }
        // An account stores its id only when the base URL asks for one.
        if self.quota_url.contains("{accountId}") && !self.base_url.contains("{accountId}") {
            return fail("quotaUrl: {accountId} needs {accountId} in baseUrl too");
        }
        if !self.icon.is_empty() && !self.icon.starts_with("https://") && !self.icon.starts_with("data:image/") {
            return fail("icon: an https: or data:image/ URL");
        }
        if !self.color.is_empty() && !self.color.strip_prefix('#').is_some_and(|h| h.len() == 6 && h.bytes().all(|c| c.is_ascii_hexdigit()))
        {
            return fail("color: #rrggbb");
        }
        if let Some(bad) = self.headers.keys().find(|k| k.trim().is_empty() || k.contains([' ', ':', '\r', '\n'])) {
            return Err(format!("headers: {} is not a header name", go_quote(bad)));
        }
        self.models.retain_mut(|m| {
            *m = m.trim().to_owned();
            !m.is_empty()
        });
        if self.models_url == "none" && self.models.is_empty() {
            return fail("models: list the models when the provider has no model list");
        }
        match self.kind.as_str() {
            KIND_API_KEY => self.oauth = None,
            KIND_OAUTH_CODE | KIND_OAUTH_DEVICE => {
                let Some(o) = &self.oauth else { return fail("oauth: the sign-in settings are required") };
                if o.client_id.is_empty() {
                    return fail("oauth.clientId is required");
                }
                if !http_url(&o.token_url) {
                    return fail("oauth.tokenUrl: an http(s) URL");
                }
                // verifyUrl becomes the href of the device sign-in link, so a javascript: or data: value would be
                // executable in the dashboard.
                if !o.verify_url.is_empty() && !http_url(&o.verify_url) {
                    return fail("oauth.verifyUrl: an http(s) URL, or none");
                }
                if self.kind == KIND_OAUTH_CODE {
                    if !http_url(&o.authorize_url) {
                        return fail("oauth.authorizeUrl: an http(s) URL");
                    }
                    if o.redirect_uri.is_empty() {
                        return fail("oauth.redirectUri is required (the one the provider's app registered)");
                    }
                } else if !http_url(&o.device_code_url) {
                    return fail("oauth.deviceCodeUrl: an http(s) URL");
                }
            }
            _ => return fail("kind: apikey, oauth-code or oauth-device"),
        }
        Ok(())
    }

    /// How intact calls a declared provider.
    pub fn provider(&self) -> Provider {
        if !self.of.is_empty() {
            let mut p = builtin_provider(&self.of).cloned().unwrap_or_default();
            p.id = self.id.clone();
            return p;
        }
        let mut p = Provider {
            id: self.id.clone(),
            base_url: self.base_url.clone(),
            auth_header: self.auth_header.clone(),
            auth_prefix: self.auth_prefix.clone(),
            models: self.models.clone(),
            identity: self.identity.clone(),
            replay_reasoning: self.replay_reasoning,
            stream_only: self.stream_only,
            quota_url: self.quota_url.clone(),
            test_system: self.test_system.clone(),
            ..Provider::default()
        };
        if self.api != "openai" {
            p.api = self.api.clone();
        }
        let oauth = self.kind != KIND_API_KEY;
        if p.auth_header.is_empty() {
            let (header, prefix) = if self.api == "anthropic" && !oauth { ("X-Api-Key", "") } else { ("Authorization", "Bearer ") };
            (p.auth_header, p.auth_prefix) = (header.to_owned(), prefix.to_owned());
        }
        if self.api == "anthropic" {
            p.defaults.insert("Anthropic-Version".to_owned(), "2023-06-01".to_owned());
        }
        p.defaults.extend(self.headers.clone());
        if oauth {
            p.setup = "oauth".to_owned();
        } else if self.base_url.contains("{accountId}") {
            p.setup = "account".to_owned();
        }
        match self.models_url.as_str() {
            "" => {}
            "none" => p.no_model_list = true,
            url => p.models_url = url.to_owned(),
        }
        p
    }
}

/// The defs in use, set by the server from the database.
static DECLARED: RwLock<BTreeMap<String, Def>> = RwLock::new(BTreeMap::new());

fn all() -> std::sync::RwLockReadGuard<'static, BTreeMap<String, Def>> {
    DECLARED.read().unwrap_or_else(PoisonError::into_inner)
}

/// Replaces the declared providers.
pub fn set_declared(defs: impl IntoIterator<Item = Def>) {
    let map = defs.into_iter().map(|d| (d.id.clone(), d)).collect();
    *DECLARED.write().unwrap_or_else(PoisonError::into_inner) = map;
}

/// A declared provider's def.
pub fn declared(id: &str) -> Option<Def> {
    all().get(id).cloned()
}

/// The built-in provider a copy copies, and any other provider's own id. Code that picks behaviour by provider
/// id (sign-in, quota, filters) asks for it, so a copy acts as the original.
pub fn base(id: &str) -> String {
    match all().get(id) {
        Some(d) if !d.of.is_empty() => d.of.clone(),
        _ => id.to_owned(),
    }
}

/// The ids of the declared providers, sorted.
pub fn declared_ids() -> Vec<String> {
    all().keys().cloned().collect()
}
