//! The accounts of the dashboard.

use std::sync::Arc;

use super::Api;
use super::catalog::provider_for;
use super::http::{Req, Writer};
use intact_parts::provider::{self, Def, KIND_API_KEY};

/// The shape of a custom provider id, which prefixes model names.
pub fn custom_id(id: &str) -> bool {
    let plain = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    let bytes = id.as_bytes();
    bytes.first().is_some_and(|b| plain(*b)) && bytes.len() <= 40 && bytes.iter().all(|b| plain(*b) || *b == b'-')
}

/// Whether each `%` of an encoded form starts two hex digits and no `;` separates its fields.
fn well_encoded(text: &[u8]) -> bool {
    !text.contains(&b';')
        && (0..text.len()).all(|i| text[i] != b'%' || text.get(i + 1..i + 3).is_some_and(|h| h.iter().all(u8::is_ascii_hexdigit)))
}

/// The fields of a posted form, as `r.ParseForm` and `r.PostFormValue` read them. `None` for a bad form.
async fn post_form(r: &mut Req) -> Option<Vec<(String, String)>> {
    if !well_encoded(r.query.as_bytes()) {
        return None;
    }
    let kind = r.header("Content-Type");
    if !kind.split(';').next().unwrap_or("").trim().eq_ignore_ascii_case("application/x-www-form-urlencoded") {
        return Some(Vec::new());
    }
    let body = r.read_body(10 << 20).await.ok()?;
    well_encoded(&body).then(|| url::form_urlencoded::parse(&body).into_owned().collect())
}

impl Api {
    /// The connections, so a caller can choose an id. The listed type carries no credential.
    pub async fn list_accounts(self: &Arc<Self>, _: &mut Req, w: &mut Writer) {
        let Ok(list) = self.store.run(|db| db.list_connections()).await else { return w.error(500, "cannot read connections").await };
        w.json(&intact_core::object! {"accounts": list}).await;
    }

    /// Stores a new connection from the dashboard form. A registered provider may need an account id (Cloudflare),
    /// no key at all, or an OAuth sign-in. Any other id is a custom provider and comes with its base URL.
    pub async fn create_account(self: &Arc<Self>, r: &mut Req, w: &mut Writer) {
        let Some(form) = post_form(r).await else { return w.error(400, "bad form").await };
        let value = |name: &str| form.iter().find(|(k, _)| k == name).map_or("", |(_, v)| v.as_str());
        let prov = value("provider").trim().to_owned();
        // A pasted key often carries a newline or a stray space, which no provider accepts in a header.
        let mut secret = value("secret").trim().to_owned();
        let mut base_url = value("base_url").trim().trim_end_matches('/').to_owned();
        let mut account_id = String::new();
        if prov.is_empty() {
            return w.error(400, "provider is required").await;
        }
        match provider::lookup(&prov) {
            Some(p) if p.setup == "account" => {
                value("account_id").trim().clone_into(&mut account_id);
                if account_id.is_empty() || secret.is_empty() {
                    return w.error(400, "account id and key are required").await;
                }
                base_url = p.with_account(&account_id);
            }
            Some(p) if p.setup == "oauth" => {
                return w.error(400, "this provider's accounts sign in with OAuth; they cannot be added with a key").await;
            }
            Some(p) if p.setup == "none" => secret.clear(),
            Some(_) => {
                if secret.is_empty() {
                    return w.error(400, "key is required").await;
                }
            }
            None => {
                if !custom_id(&prov) {
                    return w.error(400, "provider id must be lowercase letters, digits or -").await;
                }
                if !provider::http_url(&base_url) {
                    return w.error(400, "a custom provider needs an http(s) base URL").await;
                }
                // A new custom endpoint becomes a declared provider, so every account of it follows its settings.
                let api = value("api").to_owned();
                let mut def =
                    Def { id: prov.clone(), kind: KIND_API_KEY.into(), api, base_url: std::mem::take(&mut base_url), ..Def::default() };
                if let Err(err) = def.normalize() {
                    return w.error(400, &err).await;
                }
                if self.store.run(move |db| db.put_provider_def(&def)).await.is_err() {
                    return w.error(500, "cannot store the provider").await;
                }
                self.load_defs().await;
            }
        }
        let label = value("label").to_owned();
        let stored = self
            .store
            .run(move |db| {
                let c = db.create_connection(&prov, &label, &secret)?;
                let mut rest = if base_url.is_empty() { Ok(()) } else { db.set_base_url(&c.id, &base_url) };
                if rest.is_ok() && !account_id.is_empty() {
                    rest = db.set_meta(&c.id, &[("accountId".to_owned(), account_id)].into());
                }
                // A base URL or account id that did not store leaves a connection that routes to a broken target.
                if rest.is_err() {
                    let _ = db.delete_connection(&c.id);
                }
                rest
            })
            .await;
        match stored {
            Ok(()) => w.redirect(&r.method, 302, "/").await,
            Err(_) => w.error(500, "cannot create connection").await,
        }
    }

    pub async fn delete_account(self: &Arc<Self>, r: &mut Req, w: &mut Writer) {
        let id = r.var("id").to_owned();
        match self.store.run(move |db| db.delete_connection(&id)).await {
            Ok(()) => w.redirect(&r.method, 302, "/").await,
            Err(_) => w.error(404, "unknown connection").await,
        }
    }

    /// The daily token counters, newest day first.
    pub async fn usage(self: &Arc<Self>, _: &mut Req, w: &mut Writer) {
        let Ok(rows) = self.store.run(|db| db.usage()).await else { return w.error(500, "cannot read usage").await };
        w.json(&intact_core::object! {"usage": rows}).await;
    }

    /// The model list of the provider for one connection, as the provider answers it. The dashboard holds a session
    /// and no bearer token, so intact reads it.
    pub async fn models_for_account(self: &Arc<Self>, r: &mut Req, w: &mut Writer) {
        let Some(conn) = self.connection(r.var("id")).await else { return w.error(404, "unknown connection").await };
        if provider_for(&conn).is_none() {
            return w.error(404, "provider not supported in this build").await;
        }
        let Ok(mut answer) = self.get_models(&r.ctx, &conn).await else { return w.error(502, "upstream unreachable").await };
        w.set("Content-Type", "application/json");
        w.write_header(answer.status);
        while let Ok(Some(chunk)) = r.ctx.run(answer.chunk()).await {
            if w.write(&chunk).await.is_err() {
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_custom_id_is_short_and_plain() {
        for (id, want) in [("a", true), ("my-llm2", true), ("", false), ("-a", false), ("A", false), ("a_b", false), ("é", false)] {
            assert_eq!(custom_id(id), want, "{id}");
        }
        assert!(custom_id(&"a".repeat(40)) && !custom_id(&"a".repeat(41)));
        assert!(well_encoded(b"a=%20&b=+") && !well_encoded(b"a=%2") && !well_encoded(b"a=%zz") && !well_encoded(b"a;b"));
    }
}
