//! The provider definitions that the operator wrote.

use std::sync::Arc;

use serde::Serialize;

use super::Api;
use super::autotest::policy_key;
use super::http::{BodyError, Req, Writer};
use super::notify::MASKED_VALUE;
use intact_core::{gojson, log};
use intact_parts::provider::{self, Def, KIND_API_KEY};

/// Hides the credentials that a declared provider carries: the OAuth client secret, and the static header values,
/// which hold an organisation key.
pub fn mask_def(mut def: Def) -> Def {
    if let Some(oauth) = &mut def.oauth
        && !oauth.client_secret.is_empty()
    {
        oauth.client_secret = MASKED_VALUE.into();
    }
    def.headers.values_mut().for_each(|value| *value = MASKED_VALUE.into());
    def
}

impl Api {
    /// Publishes the declared providers to the registry.
    pub async fn load_defs(&self) {
        match self.store.run(|db| db.provider_defs()).await {
            Ok(defs) => provider::set_declared(defs),
            Err(err) => log!("provider defs: {}", err.message),
        }
    }

    /// Turns the custom endpoints of older versions (a base URL kept on each connection) into declared providers.
    pub async fn migrate_custom_endpoints(&self) {
        let Ok(connections) = self.store.run(|db| db.list_connections()).await else { return };
        for c in connections {
            if c.base_url.is_empty() || provider::builtin(&c.provider) || provider::declared(&c.provider).is_some() {
                continue;
            }
            let api = c.meta.get("api").cloned().unwrap_or_default();
            let mut def = Def { id: c.provider.clone(), kind: KIND_API_KEY.into(), api, base_url: c.base_url, ..Def::default() };
            if let Err(err) = def.normalize() {
                log!("provider defs: cannot migrate {}: {err}", c.provider);
                continue;
            }
            if let Err(err) = self.store.run(move |db| db.put_provider_def(&def)).await {
                log!("provider defs: {}", err.message);
                continue;
            }
            self.load_defs().await;
            log!("provider defs: {} is now a declared provider", c.provider);
        }
    }

    /// Declares a provider or replaces its declaration.
    pub async fn save_def(&self, mut def: Def) -> Result<Def, String> {
        def.builtin = false;
        def.normalize()?;
        let existed = provider::declared(&def.id).is_some();
        let stored = def.clone();
        self.store.run(move |db| db.put_provider_def(&stored)).await.map_err(|e| e.message)?;
        // A new copy serves its original's models until the operator changes them.
        if !def.of.is_empty() && !existed {
            let (of, id) = (def.of.clone(), def.id.clone());
            self.store
                .run(move |db| {
                    if let Err(err) = db.copy_models(&of, &id) {
                        log!("provider defs: {id}: {}", err.message);
                    }
                    let policy = db.get_setting(&policy_key(&of)).unwrap_or_default();
                    if !policy.is_empty() {
                        let _ = db.set_setting(&policy_key(&id), &policy);
                    }
                })
                .await;
        }
        self.load_defs().await;
        // Its model list may live elsewhere now.
        self.cat.forget(&def.id);
        Ok(def)
    }

    /// Removes a declaration; a provider with accounts is kept.
    pub async fn remove_def(&self, id: &str) -> Result<(), String> {
        let connections = self.store.run(|db| db.list_connections()).await.unwrap_or_default();
        let accounts = connections.iter().filter(|c| c.provider == id).count();
        if accounts > 0 {
            return Err(format!("delete its {accounts} account(s) first"));
        }
        let id = id.to_owned();
        self.store.run(move |db| db.delete_provider_def(&id)).await.map_err(|_| "no declared provider of that id".to_owned())?;
        self.load_defs().await;
        Ok(())
    }

    pub async fn list_defs(self: &Arc<Self>, r: &mut Req, w: &mut Writer) {
        #[derive(Serialize)]
        struct List {
            providers: Vec<Def>,
        }
        let Ok(mut providers) = self.store.run(|db| db.provider_defs()).await else {
            return w.error(500, "cannot read providers").await;
        };
        if !r.ctx.principal.admin {
            providers = providers.into_iter().map(mask_def).collect();
        }
        w.json(&List { providers }).await;
    }

    pub async fn get_def(self: &Arc<Self>, r: &mut Req, w: &mut Writer) {
        let Some(mut def) = provider::declared(r.var("id")) else { return w.error(404, "no declared provider of that id").await };
        if !r.ctx.principal.admin {
            def = mask_def(def);
        }
        w.json(&def).await;
    }

    pub async fn put_def(self: &Arc<Self>, r: &mut Req, w: &mut Writer) {
        let read = match r.read_body(1 << 20).await {
            Ok(body) => gojson::parse_first::<Option<Def>>(&body),
            Err(BodyError::TooBig) => Err("http: request body too large".into()),
            Err(BodyError::Broken) => Err("unexpected EOF".into()),
        };
        let def = match read {
            Ok(def) => def.unwrap_or_default(),
            Err(err) => return w.error(400, &format!("bad json: {err}")).await,
        };
        match self.save_def(def).await {
            Ok(saved) => w.json(&saved).await,
            Err(err) => w.error(400, &err).await,
        }
    }

    pub async fn delete_def(self: &Arc<Self>, r: &mut Req, w: &mut Writer) {
        match self.remove_def(r.var("id")).await {
            Ok(()) => w.json(&serde_json::json!({"deleted": true})).await,
            Err(err) => w.error(400, &err).await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::httpapi::ctx::Ctx;
    use crate::httpapi::oauth::tests::api;
    use intact_parts::provider::OAuth;

    #[test]
    fn a_mask_hides_the_secrets_and_keeps_the_names() {
        let def = Def {
            headers: [("x-org".to_owned(), "key".to_owned())].into(),
            oauth: Some(OAuth { client_id: "id".into(), client_secret: "s".into(), ..Default::default() }),
            ..Default::default()
        };
        let masked = mask_def(def);
        assert_eq!(masked.headers["x-org"], MASKED_VALUE);
        let oauth = masked.oauth.unwrap();
        assert_eq!((oauth.client_id.as_str(), oauth.client_secret.as_str()), ("id", MASKED_VALUE));
        assert_eq!(mask_def(Def { oauth: Some(OAuth::default()), ..Default::default() }).oauth.unwrap().client_secret, "");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn only_an_admin_reads_the_credentials_of_a_def() {
        let api = api(&[]).await;
        let mut def = Def {
            id: "acme-masked".into(),
            base_url: "https://acme.example/v1".into(),
            headers: [("X-Org-Key".to_owned(), "h-secret".to_owned())].into(),
            kind: "oauth-code".into(),
            oauth: Some(OAuth {
                authorize_url: "https://acme.example/auth".into(),
                token_url: "https://acme.example/token".into(),
                redirect_uri: "https://acme.example/cb".into(),
                client_id: "cid".into(),
                client_secret: "s3cret".into(),
                ..Default::default()
            }),
            ..Def::default()
        };
        def.normalize().unwrap();
        api.store.run(move |db| db.put_provider_def(&def)).await.unwrap();
        for admin in [false, true] {
            let mut r = Req::internal(Ctx::default(), "/api/provider-defs", "");
            r.ctx.principal.admin = admin;
            let mut w = Writer::memory();
            api.list_defs(&mut r, &mut w).await;
            let body = String::from_utf8_lossy(w.body()).into_owned();
            assert_eq!((body.contains("s3cret"), body.contains("h-secret")), (admin, admin), "{body}");
        }
        let stored = api.store.run(|db| db.provider_defs()).await.unwrap();
        assert_eq!(stored[0].oauth.as_ref().unwrap().client_secret, "s3cret");
    }
}
