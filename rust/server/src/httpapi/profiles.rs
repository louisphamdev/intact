//! The profiles: named groups of the accounts of one provider. A call of "<provider>-<name>/<model>" is served by
//! the members alone; the prefix of the provider keeps serving every account.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use super::Api;
use super::accounts::custom_id;
use super::catalog::{ModelEntry, provider_for};
use super::ctx::Ctx;
use super::http::{Req, Writer};
use super::rotation::{FALLBACK, with_standby_last};
use super::variants::{Groups, group_variants, split_variant};
use intact_parts::provider;
use intact_store::{Connection, DbError, ERR_NOT_FOUND, ERR_PROFILE_EXISTS, Profile, ProfileUpdate};
use intact_translate::ANTIGRAVITY;

/// `json.Decoder.Decode` into a struct: an object, or null for the zero value.
pub async fn read_object<T: DeserializeOwned + Default>(r: &mut Req, limit: usize) -> Option<T> {
    match r.read_json::<Value>(limit).await? {
        Value::Null => Some(T::default()),
        value @ Value::Object(_) => serde_json::from_value(value).ok(),
        _ => None,
    }
}

/// The fields that a create or an update names.
#[derive(Deserialize, Default)]
struct Fields {
    provider: Option<String>,
    name: Option<String>,
    members: Option<Vec<String>>,
    models: Option<Vec<String>>,
}

/// Whether a profile serves a model: with no list of its own, everything that its provider does; with one, the
/// model or the base that it is a level variant of must be listed.
pub fn profile_serves(profile: &Profile, model: &str) -> bool {
    let listed = |id: &str| profile.models.iter().any(|m| m == id);
    let base = split_variant(model).0;
    profile.models.is_empty() || listed(model) || (base != model && listed(base))
}

/// Whether the list of a profile covers a model id of the catalog, where `groups` are the folded bases.
fn has_model(want: &[String], id: &str, groups: &Groups) -> bool {
    let listed = |id: &str| want.iter().any(|m| m == id);
    let base = split_variant(id).0;
    listed(id) || (!groups.contains_key(id) && base != id && listed(base))
}

/// The answer to a read of a profile that failed.
async fn no_profile(w: &mut Writer, err: &DbError) {
    match err.message.as_str() {
        ERR_NOT_FOUND => w.error(404, "no profile has that id").await,
        _ => w.error(500, "cannot read the profile").await,
    }
}

impl Api {
    /// The profile that the prefix of a model names. A real provider's prefix wins, so ask only after that.
    pub async fn route_profile(&self, model: &str) -> Option<Profile> {
        let (prefix, _) = model.split_once('/').filter(|(prefix, _)| !prefix.is_empty())?;
        let list = self.store.run(|db| db.list_profiles()).await.ok()?;
        list.into_iter().find(|p| format!("{}-{}", p.provider, p.name) == prefix)
    }

    /// The models of a profile under its own prefix, in the order of the provider.
    pub async fn profile_entries(self: &Arc<Self>, ctx: &Ctx, profile: &Profile) -> Vec<ModelEntry> {
        let ids = self.profile_model_ids(ctx, profile).await.unwrap_or_default();
        let mut entries = self.entries_of(&profile.provider, &ids);
        let prefix = format!("{}/", profile.provider);
        for e in &mut entries {
            let id = e.id.strip_prefix(&prefix).unwrap_or(&e.id);
            e.id = format!("{}-{}/{id}", profile.provider, profile.name);
        }
        entries
    }

    /// The models that a profile serves. With its own list they come from the stored model table, which is what the
    /// list is checked against. `None` where Go has a nil list.
    async fn profile_model_ids(self: &Arc<Self>, ctx: &Ctx, profile: &Profile) -> Option<Vec<String>> {
        if profile.models.is_empty() {
            return Some(self.provider_models(ctx, &profile.provider).await).filter(|ids| !ids.is_empty());
        }
        let id = profile.provider.clone();
        let list = self.store.run(move |db| db.list_models(&id)).await.ok()?;
        let entry = self.cat.get(&profile.provider);
        let none = Groups::new();
        let groups = entry.as_ref().map_or(&none, |e| &e.groups);
        Some(list.into_iter().filter(|m| m.active && has_model(&profile.models, &m.model, groups)).map(|m| m.model).collect())
    }

    /// The active members, in their order. A member that is gone or switched off does not serve.
    pub async fn profile_members(&self, profile: &Profile) -> Vec<Connection> {
        let list = self.store.run(|db| db.list_connections()).await.unwrap_or_default();
        let by_id: HashMap<&str, &Connection> =
            list.iter().filter(|c| c.provider == profile.provider).map(|c| (c.id.as_str(), c)).collect();
        profile.members.iter().filter_map(|id| by_id.get(id.as_str())).filter(|c| c.is_active).map(|c| (*c).clone()).collect()
    }

    /// Why the fields of a profile do not fit the routing. An empty name keeps the current one, and so does a list
    /// that is not named.
    async fn check_profile(&self, prov: &str, name: &str, members: &[String], models: &[String]) -> Result<(), String> {
        if prov.is_empty() {
            return Err("provider is required".into());
        }
        if !self.known_provider(prov).await {
            return Err(format!("provider {prov} is not registered"));
        }
        if !name.is_empty() {
            if !custom_id(name) {
                return Err("profile name must be lowercase letters, digits or -".into());
            }
            // A real provider's prefix wins the routing, so such a profile would never be reached.
            if provider::lookup(&format!("{prov}-{name}")).is_some() {
                return Err(format!("a provider named {prov}-{name} already exists; pick another profile name"));
            }
        }
        if !members.is_empty() {
            let list = self.store.run(|db| db.list_connections()).await.unwrap_or_default();
            let by_id: HashMap<&str, &Connection> = list.iter().map(|c| (c.id.as_str(), c)).collect();
            for id in members {
                let Some(c) = by_id.get(id.as_str()) else { return Err(format!("no account has the id {id}")) };
                if c.provider != prov {
                    return Err(format!("account {} serves {}, not {prov}", c.label, c.provider));
                }
            }
        }
        // A profile cannot name a model that no account of it serves.
        if !models.is_empty() {
            let id = prov.to_owned();
            let list = self.store.run(move |db| db.list_models(&id)).await.unwrap_or_default();
            let known: HashSet<&str> = list.iter().map(|m| m.model.as_str()).collect();
            for id in models {
                let base = split_variant(id).0;
                if !known.contains(id.as_str()) && (base == id || !known.contains(base)) {
                    return Err(format!("model {id} is not in {prov}'s model list"));
                }
            }
        }
        Ok(())
    }

    pub async fn list_profiles(self: &Arc<Self>, _: &mut Req, w: &mut Writer) {
        let Ok(list) = self.store.run(|db| db.list_profiles()).await else { return w.error(500, "cannot read profiles").await };
        w.json(&intact_core::object! {"profiles": list}).await;
    }

    pub async fn create_profile(self: &Arc<Self>, r: &mut Req, w: &mut Writer) {
        let Some(b) = read_object::<Fields>(r, 1 << 20).await else { return w.error(400, "bad json").await };
        let (prov, name) = (b.provider.unwrap_or_default(), b.name.unwrap_or_default());
        let (members, models) = (b.members.unwrap_or_default(), b.models.unwrap_or_default());
        if name.is_empty() {
            return w.error(400, "name is required").await;
        }
        if let Err(refusal) = self.check_profile(&prov, &name, &members, &models).await {
            return w.error(400, &refusal).await;
        }
        let (p, n) = (prov.clone(), name.clone());
        match self.store.run(move |db| db.create_profile(&p, &n, &members, &models)).await {
            Ok(profile) => w.json(&profile).await,
            Err(err) if err.message == ERR_PROFILE_EXISTS => w.error(409, &format!("{prov} already has a profile named {name}")).await,
            Err(_) => w.error(500, "cannot store the profile").await,
        }
    }

    /// Changes the name, the members, the models or any of them.
    pub async fn update_profile(self: &Arc<Self>, r: &mut Req, w: &mut Writer) {
        let Some(b) = read_object::<Fields>(r, 1 << 20).await else { return w.error(400, "bad json").await };
        let id = r.var("id").to_owned();
        let key = id.clone();
        let p = match self.store.run(move |db| db.profile(&key)).await {
            Ok(p) => p,
            Err(err) => return no_profile(w, &err).await,
        };
        let name = b.name.clone().unwrap_or_default();
        let checked =
            self.check_profile(&p.provider, &name, b.members.as_deref().unwrap_or_default(), b.models.as_deref().unwrap_or_default());
        if let Err(refusal) = checked.await {
            return w.error(400, &refusal).await;
        }
        let change = ProfileUpdate { name: b.name, members: b.members, models: b.models };
        match self.store.run(move |db| db.update_profile(&id, change)).await {
            Ok(p) => w.json(&p).await,
            // Go has lost the provider of the profile by now, so the message starts with a space.
            Err(err) if err.message == ERR_PROFILE_EXISTS => w.error(409, &format!(" already has a profile named {name}")).await,
            Err(err) if err.message == ERR_NOT_FOUND => w.error(404, "no profile has that id").await,
            Err(_) => w.error(500, "cannot store the profile").await,
        }
    }

    /// The accounts stay: a profile is a routing group, never the accounts themselves.
    pub async fn delete_profile(self: &Arc<Self>, r: &mut Req, w: &mut Writer) {
        let id = r.var("id").to_owned();
        let key = id.clone();
        match self.store.run(move |db| db.delete_profile(&key)).await {
            Ok(()) => w.json(&json!({"deleted": id})).await,
            Err(err) if err.message == ERR_NOT_FOUND => w.error(404, "no profile has that id").await,
            Err(_) => w.error(500, "cannot delete the profile").await,
        }
    }

    /// The models of a profile; with ?refresh=1 the provider is first asked through one of its own accounts.
    pub async fn profile_models_handler(self: &Arc<Self>, r: &mut Req, w: &mut Writer) {
        let id = r.var("id").to_owned();
        let p = match self.store.run(move |db| db.profile(&id)).await {
            Ok(p) => p,
            Err(err) => return no_profile(w, &err).await,
        };
        if !r.query_value("refresh").is_empty() && self.fetch_profile_models(&r.ctx, &p).await {
            self.catalog_ids(&r.ctx, &p.provider).await; // refresh the shared cache too
        }
        let models = self.profile_model_ids(&r.ctx, &p).await;
        w.json(&json!({"models": models})).await;
    }

    /// Reads the model list through the first member of the profile. Whether it answered.
    async fn fetch_profile_models(self: &Arc<Self>, ctx: &Ctx, profile: &Profile) -> bool {
        let members = self.profile_members(profile).await;
        let Some(first) = members.first() else { return false };
        let Some(p) = provider_for(first) else { return false };
        if p.api == ANTIGRAVITY {
            self.antigravity_models(ctx, first).await.map(|(ids, _)| group_variants(&ids)).is_some()
        } else {
            p.no_model_list || self.fetch_model_ids(ctx, first).await.is_some()
        }
    }

    /// Whose turn it is inside the profile, on its own cursor.
    pub async fn profile_rotation_handler(self: &Arc<Self>, r: &mut Req, w: &mut Writer) {
        let id = r.var("id").to_owned();
        let p = match self.store.run(move |db| db.profile(&id)).await {
            Ok(p) => p,
            Err(err) => return no_profile(w, &err).await,
        };
        let rotation = self.rotation(&p.provider).await;
        let members = rotation.ordered(self.profile_members(&p).await);
        if members.is_empty() {
            return w.json(&intact_core::object! {"rotation": rotation}).await;
        }
        if rotation.mode == FALLBACK {
            let (members, _) = with_standby_last(members, |_| 0);
            return w.json(&intact_core::object! {"next": members[0].id, "rotation": rotation}).await;
        }
        let (index, used) = self.cursors.peek(&format!("p:{}@{}", p.provider, p.name));
        let (members, next) = with_standby_last(members, |n| index % n);
        w.json(&intact_core::object! {"next": members[next].id, "rotation": rotation, "used": used}).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::httpapi::oauth::tests::api;
    use crate::httpapi::variants::VariantSet;
    use intact_parts::provider::Def;

    #[test]
    fn a_profile_serves_its_list_and_the_levels_of_it() {
        let profile = |models: &[&str]| Profile { models: models.iter().map(|m| (*m).into()).collect(), ..Default::default() };
        let p = profile(&["g", "h-low"]);
        for (model, want) in [("g", true), ("g-high", true), ("h-low", true), ("h", false), ("h-high", false), ("x", false)] {
            assert_eq!(profile_serves(&p, model), want, "{model}");
        }
        assert!(profile_serves(&profile(&[]), "anything"));
        let groups = Groups::from([("g-low".to_owned(), VariantSet::default())]);
        assert!(has_model(&p.models, "g-high", &groups) && !has_model(&p.models, "g-low", &groups));
    }

    async fn post(api: &Arc<Api>, body: String) -> u16 {
        let mut r = Req::internal(Ctx::default(), "/api/profiles", body);
        r.host = "127.0.0.1".into();
        let mut w = Writer::memory();
        api.handle("/api/profiles", &mut r, &mut w).await;
        w.status()
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_profile_that_cannot_route_is_refused() {
        let api = api(&[]).await;
        let other = api.store.run(|db| db.create_connection("openai", "three", "k3")).await.unwrap().id;
        for body in [
            r#"{"provider":"","name":"lite"}"#.to_owned(),
            r#"{"provider":"nope","name":"lite"}"#.to_owned(),
            r#"{"provider":"groq","name":""}"#.to_owned(),
            r#"{"provider":"groq","name":"Lite"}"#.to_owned(),
            format!(r#"{{"provider":"groq","name":"lite","members":["{other}"]}}"#),
            r#"{"provider":"groq","name":"lite","members":["zzz"]}"#.to_owned(),
            "[]".to_owned(),
        ] {
            assert_eq!(post(&api, body.clone()).await, 400, "{body}");
        }
        // A prefix that a provider owns: that provider would win the routing. The registry is global, and a server
        // that another test starts clears it, so the check gets a few tries.
        let mut def = Def { id: "groq-taken".into(), base_url: "http://127.0.0.1:9/v1".into(), ..Def::default() };
        def.normalize().unwrap();
        api.store.run(move |db| db.put_provider_def(&def)).await.unwrap();
        let mut refused = false;
        for _ in 0..20 {
            api.load_defs().await;
            refused |= post(&api, r#"{"provider":"groq","name":"taken"}"#.to_owned()).await == 400;
            if refused {
                break;
            }
        }
        assert!(refused);
    }
}
