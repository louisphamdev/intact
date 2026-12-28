//! The model lists of the providers, cached, and what intact answers on /v1/models.

use std::collections::{BTreeSet, HashMap};
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use serde::Serialize;
use serde_json::Value;
use tokio::sync::watch;
use tokio::time::Instant;

use super::Api;
use super::autotest::AutoRun;
use super::ctx::Ctx;
use super::http::{Req, Writer};
use super::modelinfo::{Infos, fold_infos, model_infos};
use super::variants::{Groups, group_variants};
use intact_core::gojson::{self, text};
use intact_core::log;
use intact_core::net::{Answer, Call, set_header};
use intact_core::object;
use intact_core::util::{Mutex, first_non_empty, quote, rfc3339};
use intact_parts::provider::{self, Provider};
use intact_store::Connection;
use intact_translate::ANTIGRAVITY;

/// A failed fetch is tried again sooner than a good one expires.
const TTL: Duration = Duration::from_secs(600);
const FAIL_TTL: Duration = Duration::from_secs(60);
/// The fetch outlives the caller that started it, so it has a bound of its own.
const FETCH_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Clone)]
pub struct CatalogEntry {
    pub ids: Vec<String>,
    pub ok: bool,
    /// When intact read the list.
    pub read_at: jiff::Timestamp,
    at: Instant,
    /// The models folded from level variants (Antigravity).
    pub groups: Groups,
    /// The last list answer of the provider, as it came.
    pub raw: Option<Bytes>,
    pub info: Infos,
}

/// A running list fetch. It holds the ids once it ends.
type Fetch = watch::Receiver<Option<Vec<String>>>;

#[derive(Default)]
pub struct Catalog {
    entries: Mutex<HashMap<String, Arc<CatalogEntry>>>,
    /// Concurrent misses share one upstream call.
    running: Mutex<HashMap<String, Fetch>>,
}

impl Catalog {
    pub fn get(&self, provider: &str) -> Option<Arc<CatalogEntry>> {
        self.entries.lock().get(provider).cloned()
    }

    pub fn forget(&self, provider: &str) {
        self.entries.lock().remove(provider);
    }

    /// A fetch that brings nothing keeps the ids of before: an empty list would drop every model of a provider that
    /// is out of reach for a moment.
    fn put(&self, provider: &str, mut entry: CatalogEntry) -> Vec<String> {
        let mut entries = self.entries.lock();
        if let Some(old) = entries.get(provider)
            && entry.ids.is_empty()
            && !old.ids.is_empty()
        {
            entry = CatalogEntry { ok: false, at: entry.at, read_at: entry.read_at, ..(**old).clone() };
        }
        let ids = entry.ids.clone();
        entries.insert(provider.to_owned(), Arc::new(entry));
        ids
    }
}

/// The top-level "model" of a JSON body.
pub fn body_model(body: &[u8]) -> Option<String> {
    gojson::parse_as(&body[gojson::top_level_value(body, "model")?]).ok()
}

/// How to reach one connection: its registered provider, with the base URL of the connection when it sets one, or a
/// generic upstream for a custom provider. `None` when it cannot be reached: an unknown provider, or a URL that
/// still misses its account id.
pub fn provider_for(connection: &Connection) -> Option<Provider> {
    let mut found = provider::lookup(&connection.provider);
    if !connection.base_url.is_empty() {
        match &mut found {
            Some(p) => p.base_url.clone_from(&connection.base_url),
            None => {
                found = Some(provider::generic_api(
                    &connection.provider,
                    &connection.base_url,
                    connection.meta.get("api").map_or("", String::as_str),
                ))
            }
        }
    }
    found.filter(|p| !p.base_url.is_empty() && !p.base_url.contains("{accountId}"))
}

/// One model for both vocabularies: OpenAI reads object, created and owned_by, Anthropic reads type, display_name
/// and created_at.
#[derive(Clone, Serialize, Default)]
pub struct ModelEntry {
    pub id: String,
    object: &'static str,
    created: i64,
    owned_by: String,
    #[serde(rename = "type")]
    kind: &'static str,
    display_name: String,
    created_at: String,
    #[serde(skip_serializing_if = "is_zero")]
    context_length: i64,
    #[serde(skip_serializing_if = "is_zero")]
    max_input_tokens: i64,
    #[serde(skip_serializing_if = "is_zero")]
    max_output_tokens: i64,
    /// Where the client is advised to compress, below context_length for a Codex model.
    #[serde(skip_serializing_if = "is_zero")]
    compact_window: i64,
    /// A caller whose User-Agent starts with it is the provider's own client: only the credential changes.
    #[serde(skip_serializing_if = "String::is_empty")]
    bifrost_ua: String,
}

fn is_zero(n: &i64) -> bool {
    *n == 0
}

/// Runs the futures at the same time and keeps their order.
async fn all<T>(work: impl IntoIterator<Item = impl Future<Output = T>>) -> Vec<T> {
    let mut work: Vec<_> = work.into_iter().map(|f| (Box::pin(f), None)).collect();
    std::future::poll_fn(|cx| {
        let mut waiting = false;
        for (future, result) in work.iter_mut().filter(|(_, result)| result.is_none()) {
            match future.as_mut().poll(cx) {
                std::task::Poll::Ready(value) => *result = Some(value),
                std::task::Poll::Pending => waiting = true,
            }
        }
        if waiting { std::task::Poll::Pending } else { std::task::Poll::Ready(()) }
    })
    .await;
    work.into_iter().filter_map(|(_, result)| result).collect()
}

impl Api {
    /// The active connections of one provider.
    pub async fn active_connections(&self, provider: &str) -> Vec<Connection> {
        let mut list = self.store.run(|db| db.list_connections()).await.unwrap_or_default();
        list.retain(|c| c.provider == provider && c.is_active);
        list
    }

    /// The providers with an active account that can be reached, in order.
    pub async fn active_providers(&self) -> Vec<String> {
        let list = self.store.run(|db| db.list_connections()).await.unwrap_or_default();
        let active = list.into_iter().filter(|c| c.is_active && provider_for(c).is_some()).map(|c| c.provider);
        active.collect::<BTreeSet<_>>().into_iter().collect()
    }

    /// Whether an id is a registered provider, or a custom one that a stored connection defines.
    pub async fn known_provider(&self, id: &str) -> bool {
        if provider::lookup(id).is_some() {
            return true;
        }
        let list = self.store.run(|db| db.list_connections()).await.unwrap_or_default();
        list.iter().any(|c| c.provider == id && !c.base_url.is_empty())
    }

    /// Reads a "<provider>/<model>" prefix. The provider is "" unless the prefix is a known one, because model ids
    /// have slashes of their own (meta-llama/llama-3.3-70b-instruct at openrouter).
    pub async fn split_model<'a>(&self, model: &'a str) -> (&'a str, &'a str) {
        match model.split_once('/') {
            Some((provider, rest)) if !provider.is_empty() && self.known_provider(provider).await => (provider, rest),
            _ => ("", model),
        }
    }

    /// The model lists of the active providers, read at the same time when they are stale.
    async fn all_lists(self: &Arc<Self>, ctx: &Ctx) -> Vec<(String, Vec<String>)> {
        let providers = self.active_providers().await;
        let lists = all(providers.iter().map(|p| self.provider_models(ctx, p))).await;
        providers.into_iter().zip(lists).collect()
    }

    /// The providers with an active account whose model list has the model.
    pub async fn providers_serving(self: &Arc<Self>, ctx: &Ctx, model: &str) -> Vec<String> {
        let lists = self.all_lists(ctx).await.into_iter();
        lists.filter(|(p, ids)| ids.iter().any(|id| id == self.variant_base(p, model))).map(|(p, _)| p).collect()
    }

    /// The models that a provider serves: what it lists, minus the ones that the operator switched off.
    pub async fn provider_models(self: &Arc<Self>, ctx: &Ctx, provider: &str) -> Vec<String> {
        let mut ids = self.catalog_ids(ctx, provider).await;
        let id = provider.to_owned();
        let off = self.store.run(move |db| db.inactive_models(&id)).await;
        ids.retain(|id| !off.contains(id));
        ids
    }

    /// Everything that a provider lists, from the cache while it is fresh and from one shared fetch when it is not.
    pub async fn catalog_ids(self: &Arc<Self>, ctx: &Ctx, provider: &str) -> Vec<String> {
        let entry = self.cat.get(provider);
        if let Some(entry) = &entry
            && entry.at.elapsed() < if entry.ok { TTL } else { FAIL_TTL }
        {
            return entry.ids.clone();
        }
        self.fetch_catalog(ctx, provider).await
    }

    /// Reads the list of a provider again, however fresh the cache is.
    pub async fn refresh_catalog(self: &Arc<Self>, ctx: &Ctx, provider: &str) -> Vec<String> {
        self.fetch_catalog(ctx, provider).await
    }

    /// Runs one list fetch per provider. It is detached from the caller, so it still fills the cache when the caller
    /// goes away, and a caller that gives up gets the list that was there.
    async fn fetch_catalog(self: &Arc<Self>, ctx: &Ctx, provider: &str) -> Vec<String> {
        let stale = self.cat.get(provider);
        let mut fetch = {
            let mut running = self.cat.running.lock();
            // A fetch whose task died has closed its channel.
            match running.get(provider).filter(|f| f.has_changed().is_ok()) {
                Some(fetch) => fetch.clone(),
                None => {
                    let (done, fetch) = watch::channel(None);
                    running.insert(provider.to_owned(), fetch.clone());
                    let (api, provider, ctx) = (Arc::clone(self), provider.to_owned(), ctx.detached().within(FETCH_TIMEOUT));
                    tokio::spawn(async move {
                        let entry = api.fetch_entry(&ctx, &provider).await;
                        let ids = api.cat.put(&provider, entry);
                        api.cat.running.lock().remove(&provider);
                        done.send_replace(Some(ids));
                    });
                    fetch
                }
            }
        };
        let ids = tokio::select! {
            ids = fetch.wait_for(Option::is_some) => ids.ok().and_then(|ids| ids.clone()),
            () = ctx.done() => None,
        };
        ids.unwrap_or_else(|| stale.map_or_else(Vec::new, |e| e.ids.clone()))
    }

    /// Reads the list of a provider and records it in the database: a live list drops the models that are gone, a
    /// fallback list does not. New models start by the policy of the provider; under AutoTest they are tested in
    /// the background.
    async fn fetch_entry(self: &Arc<Self>, ctx: &Ctx, provider: &str) -> CatalogEntry {
        let mut entry = CatalogEntry {
            ids: Vec::new(),
            ok: false,
            read_at: jiff::Timestamp::now(),
            at: Instant::now(),
            groups: Groups::new(),
            raw: None,
            info: Infos::new(),
        };
        if let Some(connection) = self.active_connections(provider).await.first() {
            let p = provider_for(connection).unwrap_or_default();
            if p.api == ANTIGRAVITY {
                if let Some((ids, raw)) = self.antigravity_models(ctx, connection).await {
                    (entry.ids, entry.groups) = group_variants(&ids);
                    (entry.raw, entry.ok) = (Some(raw.into()), true);
                }
            } else if p.no_model_list {
                // Declared without a list: the declared models are the list.
                (entry.ids, entry.ok) = (p.models, true);
            } else if let Some((ids, raw)) = self.fetch_model_ids(ctx, connection).await {
                (entry.ids, entry.raw, entry.ok) = (ids, Some(raw), true);
            }
        }
        let live = entry.ok && !entry.ids.is_empty();
        if entry.ids.is_empty()
            && let Some(p) = provider::lookup(provider).filter(|p| !p.models.is_empty())
        {
            (entry.ids, entry.ok) = (p.models, true);
        }
        if !entry.ids.is_empty() {
            let policy = self.model_policy(provider).await;
            let auto_test_on = policy.auto_test;
            let (id, ids) = (provider.to_owned(), entry.ids.clone());
            match self.store.run(move |db| db.sync_models(&id, &ids, live, Some(&|model: &str| policy.starts_on(model)))).await {
                Err(err) => log!("models {provider}: {err}"),
                Ok(added) if auto_test_on && !added.is_empty() => {
                    if let Some(run) = self.auto.start(provider) {
                        tokio::spawn(auto_test(Arc::clone(self), run, provider.to_owned(), added));
                    }
                }
                Ok(_) => {}
            }
        }
        entry.info = fold_infos(entry.raw.as_deref().map(model_infos).unwrap_or_default(), &entry.groups);
        (entry.read_at, entry.at) = (jiff::Timestamp::now(), Instant::now());
        entry
    }

    /// Reads the model list of one account: its ids, and the answer as it came.
    pub async fn fetch_model_ids(self: &Arc<Self>, ctx: &Ctx, connection: &Connection) -> Option<(Vec<String>, Bytes)> {
        let mut answer = self.get_models(ctx, connection).await.ok()?;
        if answer.status != 200 {
            return None;
        }
        let raw = ctx.run(answer.read(8 << 20)).await.ok()?;
        Some((listed_ids(&raw)?, raw.into()))
    }

    /// Sends GET <base>/models for one account.
    pub async fn get_models(self: &Arc<Self>, ctx: &Ctx, connection: &Connection) -> Result<Answer, String> {
        let p = provider_for(connection).ok_or("provider not reachable")?;
        let secret = self.secret_for(ctx, &connection.id).await?;
        let secret = self.exchanged(ctx, &p, &connection.id, secret).await?;
        let base = self.overridden(&connection.provider).unwrap_or_else(|| p.base_url.clone());
        let mut url = if !p.models_url.is_empty() {
            p.models_url.replace("{accountId}", connection.meta.get("accountId").map_or("", String::as_str))
        } else if !p.models_path.is_empty() {
            format!("{}{}", base.strip_suffix("/v1").unwrap_or(&base), p.models_path)
        } else {
            format!("{base}/models")
        };
        if !p.models_query.is_empty() {
            url = format!("{url}?{}", p.models_query);
        }
        let mut call = Call::get(url).attempts(2);
        for (name, value) in p.defaults.iter().chain(&p.identity) {
            set_header(&mut call.headers, name, value);
        }
        if !p.auth_header.is_empty() {
            set_header(&mut call.headers, &p.auth_header, &format!("{}{secret}", p.auth_prefix));
        }
        ctx.run(call.header("Accept-Encoding", "identity").send()).await
    }

    // ---------- /v1/models ----------

    /// Every model that an active account serves, named "<provider>/<model>", so the id that a client picks routes
    /// back to one provider. The models of each profile follow under the prefix of the profile.
    pub async fn model_entries(self: &Arc<Self>, ctx: &Ctx) -> Vec<ModelEntry> {
        let mut data = Vec::new();
        for (provider, ids) in self.all_lists(ctx).await {
            data.extend(self.entries_of(&provider, &ids));
        }
        for profile in self.store.run(|db| db.list_profiles()).await.unwrap_or_default() {
            if provider_for(&Connection { provider: profile.provider.clone(), ..Default::default() }).is_some() {
                data.extend(self.profile_entries(ctx, &profile).await);
            }
        }
        data
    }

    /// The entries of one provider. A list has no creation date, so `created` is when intact read it.
    pub fn entries_of(&self, provider: &str, ids: &[String]) -> Vec<ModelEntry> {
        let entry = self.cat.get(provider);
        let at = entry.as_ref().map_or_else(jiff::Timestamp::now, |e| e.read_at);
        let bifrost_ua = provider::lookup(provider).unwrap_or_default().bifrost_ua;
        let entry_of = |id: &String| {
            let info = entry.as_ref().and_then(|e| e.info.get(id)).cloned().unwrap_or_default();
            let id = format!("{provider}/{id}");
            ModelEntry {
                display_name: id.clone(),
                id,
                object: "model",
                created: at.as_second(),
                owned_by: provider.to_owned(),
                kind: "model",
                created_at: rfc3339(at),
                context_length: info.context,
                max_input_tokens: info.input,
                max_output_tokens: info.output,
                compact_window: info.compact,
                bifrost_ua: bifrost_ua.clone(),
            }
        };
        ids.iter().map(entry_of).collect()
    }

    /// GET /v1/models
    pub async fn models(self: &Arc<Self>, r: &mut Req, w: &mut Writer) {
        let data = self.model_entries(&r.ctx).await;
        let id = |entry: Option<&ModelEntry>| entry.map_or("", |e| e.id.as_str()).to_owned();
        let (first, last) = (id(data.first()), id(data.last()));
        w.json(&object! {"object": "list", "data": data, "has_more": false, "first_id": first, "last_id": last}).await;
    }

    /// One entry of the list, by "<provider>/<model>" or by a bare id that only one provider lists.
    pub async fn model(self: &Arc<Self>, r: &mut Req, w: &mut Writer) {
        let want = r.var("model");
        let (prefix, rest) = self.split_model(want).await;
        // A prefixed id needs the list of one provider only: to wait for the refresh of every provider would pass
        // the 3 s that llm-switcher gives its Bifrost lookup.
        let entries = if let Some(profile) = self.route_profile(want).await {
            self.profile_entries(&r.ctx, &profile).await
        } else if !prefix.is_empty() && self.active_providers().await.iter().any(|p| p == prefix) {
            self.entries_of(prefix, &self.provider_models(&r.ctx, prefix).await)
        } else {
            self.model_entries(&r.ctx).await
        };
        if let Some(entry) = entries.iter().find(|e| e.id == want) {
            return w.json(entry).await;
        }
        let bare: Vec<_> = entries.iter().filter(|e| e.id.strip_suffix(want).is_some_and(|front| front.ends_with('/'))).collect();
        if let [one] = bare[..] {
            return w.json(one).await;
        }
        // A client that picks the level itself (the Antigravity CLI sends gemini-3.8-flash-high) names a variant of a
        // folded base.
        let base = if prefix.is_empty() { rest } else { self.variant_base(prefix, rest) };
        if base != rest
            && let Some(entry) = entries.iter().find(|e| e.id == format!("{prefix}/{base}"))
        {
            return w.json(&ModelEntry { id: want.to_owned(), ..entry.clone() }).await;
        }
        let message = format!("model {} is not served", quote(want));
        w.api_error(404, "model_not_found", "model", &message).await;
    }
}

/// A function of its own, because the test asks the catalog again, and a future must not hold its own type.
fn auto_test(api: Arc<Api>, run: AutoRun, provider: String, models: Vec<String>) -> super::BoxFuture<'static, ()> {
    Box::pin(async move { api.auto_test_held(run, &provider, Some(models), false).await })
}

/// The ids in a list answer, in the shape of any provider. `None` when it is no list.
fn listed_ids(raw: &[u8]) -> Option<Vec<String>> {
    let list = gojson::parse(raw).ok()?;
    let items = |v: &Value| v.as_array().cloned().unwrap_or_default();
    let mut ids: Vec<String> = Vec::new();
    let mut add = |names: &[&str]| {
        let id = first_non_empty(names);
        if !id.is_empty() {
            ids.push(id.to_owned());
        }
    };
    for m in &items(&list["data"]) {
        // Copilot lists embedding models, and models that the plan has not enabled.
        let kind = text(&m["capabilities"]["type"]);
        if (kind.is_empty() || kind == "chat") && (m["policy"].is_null() || text(&m["policy"]["state"]) == "enabled") {
            add(&[text(&m["id"]), text(&m["name"])]);
        }
    }
    // The model search of Cloudflare.
    for m in &items(&list["result"]) {
        add(&[text(&m["name"])]);
    }
    // Some lists are a bare array of models (Together).
    for m in &items(if list.is_array() { &list } else { &list["models"] }) {
        add(&[text(m), text(&m["slug"]), text(&m["id"]), text(&m["name"])]);
    }
    // The OpenAI-shaped list of Google names a model "models/<id>", and calls take <id>.
    for id in &mut ids {
        if let Some(short) = id.strip_prefix("models/") {
            *id = short.to_owned();
        }
    }
    ids.sort();
    (list.is_object() || list.is_array() || list.is_null()).then_some(ids)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_list_is_read_in_the_shape_of_each_provider() {
        for (raw, want) in [
            (
                r#"{"data":[{"id":"b"},{"name":"a"},{"id":"e","capabilities":{"type":"embeddings"}},{"id":"p","policy":{"state":"disabled"}},{"id":"q","policy":{"state":"enabled"}}]}"#,
                &["a", "b", "q"][..],
            ),
            (r#"{"models":["x",{"slug":"s","id":"i"},{"id":"i"},{"name":"models/n"},""]}"#, &["i", "n", "s", "x"]),
            (r#" [{"id":"t"},"u"]"#, &["t", "u"]),
            (r#"{"result":[{"name":"@cf/m"},{}]}"#, &["@cf/m"]),
            ("{}", &[]),
        ] {
            assert_eq!(listed_ids(raw.as_bytes()).unwrap(), want, "{raw}");
        }
        assert_eq!(listed_ids(b"nonsense"), None);
    }

    #[test]
    fn a_failed_fetch_keeps_the_list_of_before() {
        let entry = |ids: &[&str], ok| CatalogEntry {
            ids: ids.iter().map(|s| (*s).into()).collect(),
            ok,
            read_at: jiff::Timestamp::now(),
            at: Instant::now(),
            groups: Groups::new(),
            raw: None,
            info: Infos::new(),
        };
        let cat = Catalog::default();
        assert_eq!(cat.put("p", entry(&["a"], true)), ["a"]);
        assert_eq!(cat.put("p", entry(&[], false)), ["a"]);
        assert!(!cat.get("p").unwrap().ok);
        assert_eq!(cat.put("p", entry(&["b"], true)), ["b"]);
    }

    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn futures_run_together_and_keep_their_order() {
        let delays = [30, 10, 20];
        let start = tokio::time::Instant::now();
        let got = all(delays.map(|ms| async move {
            tokio::time::sleep(Duration::from_millis(ms)).await;
            ms
        }))
        .await;
        assert_eq!(got, delays);
        assert!(start.elapsed() < Duration::from_millis(35));
    }
}
