//! The request filters: the compiled rules of each provider, and the routes that change them.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use serde::Serialize;
use serde_json::json;

use super::Api;
use super::catalog::provider_for;
use super::contentguard::unsafe_filter;
use super::http::{Req, Writer};
use super::profiles::read_object;
use intact_core::util::{Mutex, quote};
use intact_core::{log, object};
use intact_parts::{filter, provider};
use intact_store::{ERR_FILTER_NOT_FOUND, Filter};

/// The compiled rules by provider, "*" for all of them. `None` until the first request; built again after each change.
#[derive(Default)]
pub struct FilterCache(Mutex<Option<HashMap<String, Vec<filter::Rule>>>>);

/// One provider for the management API and MCP. The fields are in the order of their names.
#[derive(Serialize)]
pub struct ProviderSummary {
    accounts: usize,
    active: usize,
    id: String,
    supported: bool,
}

impl Api {
    /// The rules for the requests to a provider, in their order: those of all, those of the original that a copy
    /// copies, then its own.
    pub async fn rules_for(&self, provider: &str) -> Arc<[filter::Rule]> {
        if self.filters.0.lock().is_none() {
            self.reload_filters().await;
        }
        let base = provider::base(provider);
        let base = (base != provider).then_some(base.as_str());
        let rules = self.filters.0.lock();
        let of = |id: &str| rules.as_ref().and_then(|by| by.get(id)).into_iter().flatten().cloned();
        ["*"].into_iter().chain(base).chain([provider]).flat_map(of).collect()
    }

    /// Compiles the stored filters. A rule that no longer compiles is skipped and logged: it must not block every
    /// request.
    pub async fn reload_filters(&self) {
        let stored = self.store.run(|db| db.list_filters()).await.unwrap_or_else(|err| {
            log!("load filters: {err}");
            Vec::new()
        });
        let mut by: HashMap<String, Vec<filter::Rule>> = HashMap::new();
        for f in stored.into_iter().filter(|f| f.enabled) {
            // A body-wiping rule that was stored before the guard existed must not apply now.
            if let Some(why) = unsafe_filter(&f.kind, &f.pattern) {
                log!("skip unsafe filter {} ({} {}): {why}", f.id, f.kind, quote(&f.pattern));
                continue;
            }
            match filter::compile(&f.kind, &f.pattern) {
                Ok(rule) => by.entry(f.provider).or_default().push(rule),
                Err(err) => log!("skip filter {}: {err}", f.id),
            }
        }
        *self.filters.0.lock() = Some(by);
    }

    /// Stores a rule and applies it. The routes, MCP and the reviews all come through here, so none of them can
    /// install a rule that strips an essential field from every request.
    pub async fn put_filter(&self, mut f: Filter) -> Result<Filter, String> {
        let rule = filter::compile(&f.kind, &f.pattern)?;
        if let Some(why) = unsafe_filter(&f.kind, &rule.pattern) {
            return Err(why.to_owned());
        }
        f.pattern = rule.pattern;
        let saved = self.store.run(move |db| db.save_filter(f)).await.map_err(|err| err.to_string())?;
        self.reload_filters().await;
        Ok(saved)
    }

    /// Whether an enabled rule is already stored for that provider. A review asks before it installs: a second row
    /// doubles the alert and grows the table on every pass.
    pub async fn filter_in_place(&self, provider: &str, kind: &str, pattern: &str) -> bool {
        let stored = self.store.run(|db| db.list_filters()).await.unwrap_or_default();
        stored.iter().any(|f| f.enabled && f.provider == provider && f.kind == kind && f.pattern == pattern)
    }

    pub async fn list_filters(self: &Arc<Self>, _: &mut Req, w: &mut Writer) {
        match self.store.run(|db| db.list_filters()).await {
            Ok(list) => w.json(&object! {"filters": list}).await,
            Err(_) => w.error(500, "cannot read filters").await,
        }
    }

    /// Creates a filter (no id), or replaces the one with that id.
    pub async fn save_filter(self: &Arc<Self>, r: &mut Req, w: &mut Writer) {
        let Some(f) = read_object::<Filter>(r, 64 << 10).await else { return w.error(400, "bad json").await };
        if let Err(err) = filter::compile(&f.kind, &f.pattern) {
            return w.error(400, &err).await;
        }
        if let Some(why) = unsafe_filter(&f.kind, &f.pattern) {
            return w.error(400, why).await;
        }
        match self.put_filter(f).await {
            Ok(saved) => w.json(&saved).await,
            Err(err) if err == ERR_FILTER_NOT_FOUND => w.error(404, "unknown filter").await,
            Err(_) => w.error(500, "cannot save filter").await,
        }
    }

    pub async fn delete_filter(self: &Arc<Self>, r: &mut Req, w: &mut Writer) {
        let id = r.var("id").to_owned();
        if self.store.run(move |db| db.delete_filter(&id)).await.is_err() {
            return w.error(404, "unknown filter").await;
        }
        self.reload_filters().await;
        w.json(&json!({"ok": true})).await;
    }

    /// Every known provider with its accounts. One without an account is supported when intact knows it.
    pub async fn provider_summary(&self) -> Vec<ProviderSummary> {
        let connections = self.store.run(|db| db.list_connections()).await.unwrap_or_default();
        // The accounts, the active ones, and whether one can be reached.
        let mut all: BTreeMap<String, (usize, usize, bool)> = BTreeMap::new();
        for c in &connections {
            let of = all.entry(c.provider.clone()).or_default();
            of.0 += 1;
            of.1 += usize::from(c.is_active);
            of.2 |= provider_for(c).is_some();
        }
        for id in provider::ids() {
            all.entry(id).or_insert((0, 0, true));
        }
        all.into_iter().map(|(id, (accounts, active, supported))| ProviderSummary { accounts, active, id, supported }).collect()
    }

    pub async fn api_providers(self: &Arc<Self>, _: &mut Req, w: &mut Writer) {
        w.json(&object! {"providers": self.provider_summary().await}).await;
    }
}

#[cfg(test)]
mod tests {
    use super::super::contentguard::tests::{ACCEPTED_FIELDS, ACCEPTED_LINES, REFUSED_FIELDS, REFUSED_LINES};
    use super::super::oauth::tests::api;
    use super::*;

    fn rule(provider: &str, kind: &str, pattern: &str) -> Filter {
        Filter { provider: provider.into(), kind: kind.into(), pattern: pattern.into(), enabled: true, ..Filter::default() }
    }

    async fn applied(api: &Api, provider: &str) -> Vec<String> {
        api.rules_for(provider).await.iter().map(|r| format!("{}:{}", r.kind, r.pattern)).collect()
    }

    /// A rule that was stored before the guard existed, or that was written straight into the database.
    #[tokio::test(flavor = "current_thread")]
    async fn a_stored_rule_reaches_a_request_only_when_it_is_safe_and_on() {
        let api = api(&[]).await;
        let clear = |db: &mut intact_store::Db| {
            for f in db.list_filters().unwrap() {
                db.delete_filter(&f.id).unwrap();
            }
        };
        api.store.run(clear).await;
        let off = Filter { enabled: false, ..rule("groq", filter::FIELD, "off") };
        for f in [
            rule("groq", filter::FIELD, "messages.*.content"),
            rule("groq", filter::SYSTEM, "^.{2,}$"),
            rule("groq", filter::FIELD, "anti_cheat"),
            rule("codex", filter::FIELD, "other"),
            rule("", filter::HEADER, "x-all"),
            off,
        ] {
            api.store.run(move |db| db.save_filter(f)).await.unwrap();
        }
        api.reload_filters().await;
        assert_eq!(applied(&api, "groq").await, ["header:X-All", "field:anti_cheat"]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn every_door_asks_the_guard() {
        let api = api(&[]).await;
        let before = applied(&api, "groq").await.len();
        let unsafe_rules = REFUSED_FIELDS.map(|p| (filter::FIELD, p)).into_iter().chain(REFUSED_LINES.map(|p| (filter::SYSTEM, p)));
        for (kind, pattern) in unsafe_rules {
            assert!(api.put_filter(rule("groq", kind, pattern)).await.is_err(), "{kind} {pattern:?}");
        }
        assert_eq!(applied(&api, "groq").await.len(), before);
        let safe_rules = ACCEPTED_FIELDS.map(|p| (filter::FIELD, p)).into_iter().chain(ACCEPTED_LINES.map(|p| (filter::SYSTEM, p)));
        for (kind, pattern) in safe_rules {
            api.put_filter(rule("groq", kind, pattern)).await.unwrap();
            assert!(api.filter_in_place("groq", kind, pattern).await);
        }
        assert_eq!(applied(&api, "groq").await.len(), before + ACCEPTED_FIELDS.len() + ACCEPTED_LINES.len());
        let unknown = Filter { id: "gone".into(), ..rule("groq", filter::FIELD, "x") };
        assert_eq!(api.put_filter(unknown).await.unwrap_err(), ERR_FILTER_NOT_FOUND);
    }
}
