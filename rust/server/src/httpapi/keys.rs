//! The API keys, managed from the dashboard only: a machine that holds one key must not be able to mint more.

use std::sync::Arc;

use jiff::SignedDuration;
use serde::Deserialize;
use serde_json::json;

use super::Api;
use super::http::{BodyIn, Req, Writer};
use super::keylimit::MAX_KEY_RPM;
use super::profiles::read_object;
use super::timezone::usage_day;
use intact_core::util::rfc3339;
use intact_store::{APIKey, Db, DbError, parse_rfc3339};

#[derive(Deserialize, Default)]
#[serde(default)]
struct KeyBody {
    name: Option<String>,
    models: Option<Vec<String>>,
    active: Option<bool>,
    trusted: Option<bool>,
    #[serde(rename = "expiresAt")]
    expires_at: Option<String>,
    rpm: Option<i64>,
}

impl Api {
    async fn key_by_id(&self, id: &str) -> Option<APIKey> {
        let keys = self.store.run(|db| db.list_api_keys()).await.ok()?;
        keys.into_iter().find(|k| k.id == id)
    }

    /// Writes one change of the key of the path and answers it.
    async fn change_key(&self, r: &Req, w: &mut Writer, change: impl FnOnce(&mut Db, &str) -> Result<(), DbError> + Send + 'static) {
        let id = r.var("id").to_owned();
        match self.store.run(move |db| change(db, &id)).await {
            Ok(()) => w.json(&json!({"ok": true})).await,
            Err(_) => w.error(404, "unknown api key").await,
        }
    }

    pub async fn list_keys(self: &Arc<Self>, _: &mut Req, w: &mut Writer) {
        let Ok(keys) = self.store.run(|db| db.list_api_keys()).await else { return w.error(500, "cannot read api keys").await };
        w.json(&intact_core::object! {"keys": keys}).await;
    }

    /// {"name": "…", "models": […]}. No models means every model. The full key is shown once.
    pub async fn create_key(self: &Arc<Self>, r: &mut Req, w: &mut Writer) {
        // A body that does not decode must not give a key for every model. No body at all is a key with defaults.
        let Ok(raw) = r.read_body(256 << 10).await else { return w.error(400, "bad json").await };
        let empty = raw.trim_ascii().is_empty();
        r.body = BodyIn::Bytes(raw);
        let body = if empty { Some(KeyBody::default()) } else { read_object::<KeyBody>(r, 256 << 10).await };
        let Some(body) = body else { return w.error(400, "bad json").await };
        let name = body.name.unwrap_or_default().trim().to_owned();
        let name = if name.is_empty() { "key".to_owned() } else { name };
        let models = body.models.unwrap_or_default();
        match self.store.run(move |db| db.create_api_key(&name, &models)).await {
            Ok(key) => w.json(&key).await,
            Err(_) => w.error(500, "cannot create api key").await,
        }
    }

    pub async fn reveal_key(self: &Arc<Self>, r: &mut Req, w: &mut Writer) {
        let id = r.var("id").to_owned();
        match self.store.run(move |db| db.reveal_api_key(&id)).await {
            Ok(key) => w.json(&json!({"key": key})).await,
            Err(_) => w.error(404, "unknown api key").await,
        }
    }

    pub async fn set_key_active(self: &Arc<Self>, r: &mut Req, w: &mut Writer) {
        let Some(body) = read_object::<KeyBody>(r, 1 << 10).await else { return w.error(400, "bad json").await };
        let on = body.active.unwrap_or_default();
        self.change_key(r, w, move |db, id| db.set_api_key_enabled(id, on)).await;
    }

    pub async fn set_key_trusted(self: &Arc<Self>, r: &mut Req, w: &mut Writer) {
        let Some(body) = read_object::<KeyBody>(r, 1 << 10).await else { return w.error(400, "bad json").await };
        let trusted = body.trusted.unwrap_or_default();
        self.change_key(r, w, move |db, id| db.set_api_key_trusted(id, trusted)).await;
    }

    /// {"models": […]}
    pub async fn set_key_models(self: &Arc<Self>, r: &mut Req, w: &mut Writer) {
        let Some(body) = read_object::<KeyBody>(r, 256 << 10).await else { return w.error(400, "bad json").await };
        let models = body.models.unwrap_or_default();
        self.change_key(r, w, move |db, id| db.set_api_key_models(id, &models)).await;
    }

    pub async fn delete_key(self: &Arc<Self>, r: &mut Req, w: &mut Writer) {
        self.change_key(r, w, |db, id| db.delete_api_key(id)).await;
    }

    /// {"expiresAt":"<RFC 3339>"|"","rpm":n}; a field that is left out keeps its value.
    pub async fn set_key_limits(self: &Arc<Self>, r: &mut Req, w: &mut Writer) {
        let Some(body) = read_object::<KeyBody>(r, 1 << 10).await else { return w.error(400, "bad json").await };
        let id = r.var("id").to_owned();
        let Some(mut key) = self.key_by_id(&id).await else { return w.error(404, "unknown api key").await };
        if let Some(end) = body.expires_at {
            key.expires_at = String::new();
            if !end.is_empty() {
                let Some(at) = parse_rfc3339(&end) else { return w.error(400, "expiresAt: an RFC 3339 time, or empty for none").await };
                key.expires_at = rfc3339(at);
            }
        }
        if let Some(rpm) = body.rpm {
            if !(0..=MAX_KEY_RPM).contains(&rpm) {
                return w.error(400, &format!("rpm: 0 (no cap) to {MAX_KEY_RPM}")).await;
            }
            key.rpm = rpm;
        }
        let (end, rpm) = (key.expires_at.clone(), key.rpm);
        match self.store.run(move |db| db.set_api_key_limits(&id, &end, rpm)).await {
            Ok(()) => w.json(&json!({"ok": true, "expiresAt": key.expires_at, "rpm": key.rpm})).await,
            Err(_) => w.error(404, "unknown api key").await,
        }
    }

    /// The last 30 days of a key by day and model, and its requests in the last minute against its cap.
    pub async fn key_usage(self: &Arc<Self>, r: &mut Req, w: &mut Writer) {
        let id = r.var("id").to_owned();
        let Some(key) = self.key_by_id(&id).await else { return w.error(404, "unknown api key").await };
        let now = jiff::Timestamp::now();
        let since = usage_day(now - SignedDuration::from_hours(29 * 24));
        let of = id.clone();
        let Ok(rows) = self.store.run(move |db| db.key_usage(&of, &since)).await else { return w.error(500, "cannot read usage").await };
        let out = intact_core::object! {
            "rows": rows, "rpm": key.rpm, "lastMinute": self.key_lim.count(&id), "expiresAt": key.expires_at,
            "lastUsed": key.last_used, "today": usage_day(now)
        };
        w.json(&out).await;
    }
}
