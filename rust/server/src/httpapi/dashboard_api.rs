//! The dashboard API.

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::json;

use super::Api;
use super::http::{Req, Writer};
use super::profiles::read_object;
use intact_core::gojson::{self, Raw};
use intact_parts::provider::{self, KIND_OAUTH_CODE, KIND_OAUTH_DEVICE};

/// The providers that have a logo in internal/web/icons.
const ICONS: [&str; 10] =
    ["antigravity", "claude", "cloudflare-ai", "codex", "github", "groq", "nvidia", "openrouter", "typesafe", "zencore"];

/// The dashboard preferences that the server keeps, so every browser shows the same view.
const UI_SETTINGS: [&str; 1] = ["quota-view"];

#[derive(Deserialize, Default)]
#[serde(default)]
struct Change {
    active: Option<bool>,
    standby: Option<bool>,
    provider: Option<String>,
    label: Option<String>,
}

/// What a new connection of a provider needs.
#[derive(Serialize, Default)]
struct ProviderInfo {
    id: String,
    setup: String,
    /// "oauth" for an account that signs in as a real tool, "apikey" for a documented API reached with a key.
    auth: &'static str,
    icon: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    declared: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    name: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    color: String,
    #[serde(rename = "iconUrl", skip_serializing_if = "String::is_empty")]
    icon_url: String,
    #[serde(skip_serializing_if = "str::is_empty")]
    flow: &'static str,
    #[serde(skip_serializing_if = "String::is_empty")]
    api: String,
    /// The built-in original of a copy, whose icon and sign-in it uses.
    #[serde(skip_serializing_if = "String::is_empty")]
    of: String,
}

fn provider_info(id: String) -> ProviderInfo {
    let p = provider::lookup(&id).unwrap_or_default();
    let auth = if p.setup == "oauth" || !p.exchange.is_empty() { "oauth" } else { "apikey" };
    let setup = if p.setup.is_empty() { "key".to_owned() } else { p.setup };
    let icon = ICONS.contains(&provider::base(&id).as_str());
    let mut info = ProviderInfo { setup, auth, icon, ..ProviderInfo::default() };
    if let Some(d) = provider::declared(&id) {
        info.flow = match d.kind.as_str() {
            KIND_OAUTH_CODE => "code",
            KIND_OAUTH_DEVICE => "device",
            _ => "",
        };
        (info.declared, info.name, info.color, info.icon_url, info.api, info.of) = (true, d.name, d.color, d.icon, d.api, d.of);
    }
    info.id = id;
    info
}

impl Api {
    /// {"active":bool,"standby":bool}; a standby that is left out keeps the current mark.
    pub async fn set_active(self: &Arc<Self>, r: &mut Req, w: &mut Writer) {
        let Some(body) = read_object::<Change>(r, 1 << 10).await else { return w.error(400, "bad json").await };
        let (id, active, standby) = (r.var("id").to_owned(), body.active.unwrap_or_default(), body.standby);
        let key = id.clone();
        if self.store.run(move |db| db.set_active(&key, active)).await.is_err() {
            return w.error(404, "unknown connection").await;
        }
        // Off means never called, so it drops a standby mark: switched on again without one, the account takes turns
        // like any other.
        if !active || standby.is_some() {
            let standby = active && standby == Some(true);
            if self.store.run(move |db| db.set_standby(&id, standby)).await.is_err() {
                return w.error(500, "cannot update connection").await;
            }
        }
        w.json(&json!({"ok": true, "active": active})).await;
    }

    /// Moves an account between a built-in provider and its copies, which reach the same upstream; a move anywhere
    /// else would send the credential to another service.
    pub async fn set_provider(self: &Arc<Self>, r: &mut Req, w: &mut Writer) {
        let Some(body) = read_object::<Change>(r, 1 << 10).await else { return w.error(400, "bad json").await };
        let to = body.provider.unwrap_or_default();
        let Some(c) = self.connection(r.var("id")).await else { return w.error(404, "unknown connection").await };
        if provider::lookup(&to).is_none() || provider::base(&to) != provider::base(&c.provider) {
            return w.error(400, "an account moves only between a provider and its copies").await;
        }
        let target = to.clone();
        if self.store.run(move |db| db.set_provider(&c.id, &target)).await.is_err() {
            return w.error(500, "cannot update connection").await;
        }
        w.json(&json!({"ok": true, "provider": to})).await;
    }

    /// The providers that this build can proxy, so the dashboard can offer them and mark a stored connection that it
    /// cannot reach.
    pub async fn list_providers(self: &Arc<Self>, _: &mut Req, w: &mut Writer) {
        let providers: Vec<_> = provider::ids().into_iter().map(provider_info).collect();
        w.json(&intact_core::object! {"providers": providers}).await;
    }

    /// The models of a provider from the catalog of /v1/models.
    pub async fn provider_model_list(self: &Arc<Self>, r: &mut Req, w: &mut Writer) {
        let prov = r.var("id");
        let models = self.provider_models(&r.ctx, prov).await;
        let ok = self.cat.get(prov).is_some_and(|e| e.ok);
        w.json(&json!({"models": models, "ok": ok})).await;
    }

    /// {"label":"…"}
    pub async fn set_label(self: &Arc<Self>, r: &mut Req, w: &mut Writer) {
        let label = read_object::<Change>(r, 4 << 10).await.and_then(|b| b.label).unwrap_or_default().trim().to_owned();
        if label.is_empty() {
            return w.error(400, "a label is required").await;
        }
        let id = r.var("id").to_owned();
        match self.store.run(move |db| db.set_label(&id, &label)).await {
            Ok(()) => w.json(&json!({"ok": true})).await,
            Err(_) => w.error(404, "unknown connection").await,
        }
    }

    pub async fn get_ui_setting(self: &Arc<Self>, r: &mut Req, w: &mut Writer) {
        let key = r.var("key");
        if !UI_SETTINGS.contains(&key) {
            return w.error(404, "unknown setting").await;
        }
        let key = format!("ui.{key}");
        let Ok(value) = self.store.run(move |db| db.get_setting(&key)).await else { return w.error(500, "cannot read setting").await };
        w.set("Content-Type", "application/json");
        let _ = w.write(if value.is_empty() { b"{}" } else { value.as_bytes() }).await;
    }

    /// The body must be JSON; it is kept as it came.
    pub async fn set_ui_setting(self: &Arc<Self>, r: &mut Req, w: &mut Writer) {
        let key = r.var("key");
        if !UI_SETTINGS.contains(&key) {
            return w.error(404, "unknown setting").await;
        }
        let key = format!("ui.{key}");
        let body = r.read_body(256 << 10).await.ok();
        let Some(value) = body.and_then(|body| gojson::parse_first::<Raw>(&body).ok()) else { return w.error(400, "bad json").await };
        if self.store.run(move |db| db.set_setting(&key, value.get())).await.is_err() {
            return w.error(500, "cannot save setting").await;
        }
        w.json(&json!({"ok": true})).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_logo_file_is_listed() {
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../../internal/web/icons");
        let mut files: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .filter_map(|e| e.unwrap().file_name().into_string().unwrap().strip_suffix(".png").map(str::to_owned))
            .collect();
        files.sort();
        assert_eq!(files, ICONS);
    }
}
