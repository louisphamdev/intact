//! The routes of the drift observer.

use std::sync::Arc;

use serde::Deserialize;
use serde_json::json;

use super::Api;
use super::http::{Req, Writer};
use super::profiles::read_object;
use intact_contract::drift::{REQUEST, RESPONSE};
use intact_core::gojson::null_is_zero;
use intact_core::object;
use intact_parts::provider;
use intact_store::ShapeChangeFilter;

/// Whether the traffic of a provider is observed.
pub fn watched(provider: &str) -> bool {
    provider::lookup(provider).is_some_and(|p| p.watch)
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Ids {
    #[serde(deserialize_with = "null_is_zero")]
    ids: Vec<i64>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Seed {
    #[serde(deserialize_with = "null_is_zero")]
    direction: String,
    #[serde(deserialize_with = "null_is_zero")]
    provider: String,
    #[serde(deserialize_with = "null_is_zero")]
    endpoint: String,
    #[serde(deserialize_with = "null_is_zero")]
    sse: bool,
    #[serde(deserialize_with = "null_is_zero")]
    documents: Vec<String>,
}

impl Api {
    /// The recorded changes, newest first: ?provider, direction (request|response), unacked=1, since=<id>, limit.
    pub async fn drift_changes(self: &Arc<Self>, r: &mut Req, w: &mut Writer) {
        let filter = ShapeChangeFilter {
            provider: r.query_value("provider"),
            direction: r.query_value("direction"),
            unacked: matches!(r.query_value("unacked").as_str(), "1" | "true"),
            since_id: r.query_value("since").parse().unwrap_or(0),
            limit: r.query_value("limit").parse().unwrap_or(0),
        };
        let read = self.store.run(move |db| db.list_shape_changes(&filter).map(|list| (list, db.count_unacked_shape_changes())));
        let Ok((mut changes, unacked)) = read.await else { return w.error(500, "cannot read changes").await };
        if !r.ctx.principal.admin {
            changes.iter_mut().for_each(|change| change.sample.clear());
        }
        w.json(&object! {"changes": changes, "unacked": unacked}).await;
    }

    /// Marks changes as seen: {"ids":[…]}, or every change with no ids. A body that cannot be read must never reach
    /// the second one.
    pub async fn drift_ack(self: &Arc<Self>, r: &mut Req, w: &mut Writer) {
        let Some(Ids { ids }) = read_object(r, 64 << 10).await else { return w.error(400, "bad json").await };
        match self.store.run(move |db| db.ack_shape_changes(&ids)).await {
            Ok(acked) => w.json(&json!({"acked": acked})).await,
            Err(_) => w.error(500, "cannot acknowledge").await,
        }
    }

    /// The learned fields: ?provider, direction, endpoint.
    pub async fn drift_fields(self: &Arc<Self>, r: &mut Req, w: &mut Writer) {
        let [direction, provider, endpoint] = ["direction", "provider", "endpoint"].map(|name| r.query_value(name));
        w.json(&object! {"fields": self.drift.fields(&direction, &provider, &endpoint)}).await;
    }

    /// Learns reference documents, such as the capture of a real tool, and records no change. A stream document holds
    /// its whole event stream.
    pub async fn drift_seed(self: &Arc<Self>, r: &mut Req, w: &mut Writer) {
        let Some(seed) = read_object::<Seed>(r, 64 << 20).await else { return w.error(400, "bad json").await };
        if ![REQUEST, RESPONSE].contains(&seed.direction.as_str()) || seed.provider.is_empty() || seed.endpoint.is_empty() {
            return w.error(400, "direction (request|response), provider and endpoint are required").await;
        }
        let mut learned = 0;
        for document in seed.documents {
            learned += self.drift.seed(&seed.direction, &seed.provider, &seed.endpoint, document.into(), seed.sse).await;
        }
        self.drift.flush().await;
        w.json(&json!({"learned": learned})).await;
    }
}

#[cfg(test)]
mod tests {
    use super::super::ctx::Ctx;
    use super::super::oauth::tests::{api, connect, upstream};
    use super::super::principal::Principal;
    use super::*;

    #[test]
    fn a_documented_api_is_not_watched() {
        for (provider, want) in [("claude", true), ("codex", true), ("github", true), ("groq", false), ("nobody", false)] {
            assert_eq!(watched(provider), want, "{provider}");
        }
    }

    /// The Go test TestDriftLearnsClientsApartAndSkipsArguments: one client always sends max_tokens and the other never
    /// does, so neither of them is a change.
    #[tokio::test(flavor = "current_thread")]
    async fn clients_are_learned_apart_and_arguments_not_at_all() {
        let answer = r#"{"choices":[{"message":{"content":"x","tool_calls":[{"function":{"name":"f","arguments":"{}"}}]}}],"meta":{"args":{"deep":{"x":1}}}}"#;
        let github = upstream(move |_| std::future::ready((200, answer.to_owned()))).await;
        let exchange = upstream(|_| std::future::ready((200, r#"{"token":"t","expires_at":4102444800}"#.to_owned()))).await;
        let api = api(&[("github", &github), ("copilot-token", &exchange)]).await;
        connect(&api, "github", "k").await;
        for _ in 0..30 {
            for (name, limit) in [("alpha", r#""max_tokens":5,"#), ("beta", "")] {
                let key = Principal { key_id: name.into(), name: name.into(), ..Principal::default() };
                let body = format!(r#"{{"model":"github/gpt-4.1",{limit}"messages":[]}}"#);
                let (mut r, mut w) = (Req::internal(Ctx::default().by(key), "/v1/chat/completions", body), Writer::memory());
                api.v1(&mut r, &mut w).await;
                assert_eq!(w.status(), 200);
            }
        }
        api.drift.flush().await;
        let changes = api.store.run(|db| db.list_shape_changes(&ShapeChangeFilter::default())).await.unwrap();
        assert!(changes.iter().all(|c| c.direction != REQUEST), "{changes:?}");
        let sent = api.drift.fields(REQUEST, "github", "");
        for client in ["alpha", "beta"] {
            let key = format!("request|github|chat/completions@{client}|");
            let limit = sent.iter().any(|f| f.key == key && f.path == "max_tokens");
            assert!(sent.iter().any(|f| f.key == key) && limit == (client == "alpha"), "{client}: {sent:?}");
        }
        let answered = api.drift.fields(RESPONSE, "github", "");
        assert!(answered.iter().any(|f| f.path.starts_with("meta")), "{answered:?}");
        assert!(answered.iter().all(|f| !f.path.contains("deep") && !f.path.contains(".x")), "{answered:?}");
    }
}
