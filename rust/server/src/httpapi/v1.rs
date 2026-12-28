//! intact has one base URL, /v1. The caller names a model and intact finds the accounts that serve it:
//!
//! - "groq/llama-3.3-70b-versatile" names the provider. intact strips the prefix from the model of the body and uses
//!   the active accounts of that provider.
//! - "groq-lite/llama-3.3-70b-versatile" names the provider's profile "lite", a named group of its accounts: only its
//!   members serve it.
//! - "llama-3.3-70b-versatile" names only the model. intact looks it up in the model list of every provider and pools
//!   the accounts of all that list it.
//!
//! The pool is rotated per model, and a busy account fails over to the next one. The rest of the path goes to the
//! provider as sent.

use std::sync::Arc;

use bytes::Bytes;
use hyper::Method;

use super::Api;
use super::affinity::session_key;
use super::catalog::body_model;
use super::compaction_trigger::compaction_trigger;
use super::drift::watched;
use super::http::{BodyError, Req, Writer};
use super::principal::INTACT_JOB;
use super::profiles::profile_serves;
use super::shapes::{any_anthropic, client_shape, count_tokens_estimate};
use super::variants::split_variant;
use intact_contract::{Capture, drift, is_valid_model_id, is_valid_trace_id};
use intact_core::{gojson, log};
use intact_translate::{self as translate, RESPONSES};
use serde_json::Value;

/// A request body is read whole before it is routed.
const MAX_BODY: usize = 64 << 20;

const TRACE_HEADER: &str = "x-intact-trace";

impl Api {
    /// Forwards a request to the accounts that serve the model named in its body.
    pub async fn v1(self: &Arc<Self>, r: &mut Req, w: &mut Writer) {
        let mut body = match r.read_body(MAX_BODY).await {
            Ok(body) => body,
            Err(BodyError::TooBig) => return w.error(413, "request body is over the 64 MiB limit").await,
            Err(BodyError::Broken) => return w.error(400, "cannot read body").await,
        };
        // Only the first "model" is read here, and the provider can read the last one: then the id that intact checks
        // is not the id that runs.
        if gojson::top_level_count(&body, "model") > 1 {
            return w.error(400, "the request names \"model\" more than once").await;
        }
        let original = body.clone();
        let path = r.var("path").to_owned();
        let shape = client_shape(&path);
        if shape == RESPONSES {
            match translate::expand_gateway_compactions(&body, true) {
                Ok(Some(expanded)) => body = expanded.into(),
                Ok(None) => {}
                Err(err) => return w.error(400, &err).await,
            }
            // The upstream refuses a call without an output, and that refusal blocks the thread.
            if let Some(healed) = translate::heal_responses_call_outputs(&body) {
                log!("responses: a call had no output; a stand-in was added");
                body = healed.into();
            }
        }
        let model = body_model(&body).unwrap_or_default();
        if model.is_empty() {
            return no_model(r, w, shape, &body).await;
        }
        if path == "messages" {
            let refusal = check_max_tokens(&body);
            if !refusal.is_empty() {
                return w.api_error(400, "", "max_tokens", refusal).await;
            }
        }
        let (mut provider, mut upstream_model) = self.split_model(&model).await;
        // A prefix that is no provider can be the profile of one: "<provider>-<profile>/<model>".
        let profile = if provider.is_empty() { self.route_profile(&model).await } else { None };
        if let Some(profile) = &profile {
            provider = &profile.provider;
            upstream_model = model.split_once('/').map_or("", |(_, rest)| rest);
            // A profile with a model list of its own serves only that list.
            if !profile_serves(profile, upstream_model) {
                let message = format!("profile {provider}-{} does not serve {upstream_model}", profile.name);
                return w.api_error(404, "model_not_found", "model", &message).await;
            }
        }
        if !r.ctx.principal.allows_model(provider, upstream_model, &model) {
            return w.error(403, "model is not permitted for this api key").await;
        }
        let trace = r.header(TRACE_HEADER);
        r.headers.remove(TRACE_HEADER);
        let capture = self.claim_capture(r, &trace, &path, provider, &model, &original).await;
        let refuse = async |capture: Option<Capture>| {
            if let Some(capture) = capture {
                capture.abort().await;
            }
        };

        let mut targets = Vec::new();
        if provider.is_empty() {
            for p in self.providers_serving(&r.ctx, &model).await {
                if r.ctx.principal.allows_provider_model(&p, &model) {
                    targets.extend(self.active_connections(&p).await);
                }
            }
        } else {
            // The switch is read for the model and for the base of its variant, without the catalog: a variant of a
            // switched-off base is refused on a cold cache too.
            let id = provider.to_owned();
            let off = self.store.run(move |db| db.inactive_models(&id)).await;
            if (off.contains(upstream_model) || off.contains(split_variant(upstream_model).0)) && r.ctx.test.is_none() {
                refuse(capture).await;
                return w.error(403, "this model is switched off in intact").await;
            }
            targets = match &profile {
                Some(profile) => self.profile_members(profile).await,
                None => self.active_connections(provider).await,
            };
            if upstream_model != model {
                match gojson::set_top_level_string(&body, "model", upstream_model) {
                    Some(renamed) => body = renamed.into(),
                    None => {
                        refuse(capture).await;
                        return w.error(400, "cannot rewrite the model").await;
                    }
                }
            }
        }
        // A test that is pinned to one account reaches that account alone, switched on or not.
        if let Some(test) = r.ctx.test.as_ref().filter(|test| !test.pin.is_empty()) {
            let pinned = self.connection(&test.pin).await;
            targets = pinned.into_iter().filter(|c| provider.is_empty() || c.provider == provider).collect();
        }
        let Some(first) = targets.first() else {
            refuse(capture).await;
            return w.api_error(404, "model_not_found", "model", "no active account serves this model").await;
        };
        // The client's own request, before intact changes anything, is what shows a tool that adds or drops a field.
        if watched(&first.provider) {
            self.drift.observe_from(drift::REQUEST, &first.provider, r.ctx.principal.client(), &path, original.clone(), false);
        }
        if path == "messages/count_tokens" && !any_anthropic(&targets) {
            refuse(capture).await;
            return w.json(&count_tokens_estimate(&body)).await;
        }
        // A known session goes back to its account. A new one takes the rotation.
        let key = session_key(r, &original);
        let mut start = 0;
        if let Some(ordered) = self.session_order(&key, &targets).await {
            targets = ordered;
        } else {
            // The accounts of a profile take turns apart from the other callers of the provider.
            let scope = profile.as_ref().map_or_else(String::new, |p| format!("@{}", p.name));
            (targets, start) = self.start_for(&model, targets, &scope).await;
        }
        // Codex asks for a compaction with a compaction_trigger item and takes nothing but one compaction item back:
        // an ordinary turn makes it refuse the thread for good.
        if shape == RESPONSES && compaction_trigger(&body) {
            let stream = translate::stream(&body);
            return self.compaction(w, r, body, targets, start, &model, stream, capture).await;
        }
        (r.ctx.caller_model, r.ctx.session_key) = (model, key);
        self.failover(w, r, body, targets, start, capture).await;
    }

    /// Opens a capture for the Contract Lab: of a request that llm-switcher traces, or a sample of a tool's own
    /// traffic.
    async fn claim_capture(&self, r: &Req, trace: &str, path: &str, provider: &str, model: &str, original: &Bytes) -> Option<Capture> {
        let p = &r.ctx.principal;
        if p.name == INTACT_JOB || !p.admin && p.key_id.is_empty() {
            return None;
        }
        let trusted = self.is_caller_trusted(p).await;
        let mut capture = if !trace.is_empty() {
            if !is_valid_trace_id(trace) || !is_valid_model_id(model) {
                return None;
            }
            self.captures.claim_traced(trace, &p.key_id, trusted, model, provider).await?
        } else if trusted {
            self.captures.claim_golden(&p.key_id, trusted, provider, &r.header("User-Agent"), path).await?
        } else {
            return None;
        };
        capture.write_req(original.clone());
        Some(capture)
    }
}

async fn no_model(r: &Req, w: &mut Writer, shape: &str, body: &[u8]) {
    if r.method != Method::POST {
        if !shape.is_empty() {
            w.set("Allow", "POST");
            return w.error(405, &format!("Method {} is not allowed on {}; use POST", r.method, r.path)).await;
        }
        if body.trim_ascii().is_empty() {
            return w.error(404, &format!("Unknown request URL: {} {}", r.method, r.path)).await;
        }
    }
    w.api_error(400, "", "model", "the request names no model; send \"model\": \"<provider>/<model>\" or a model id").await;
}

/// Why the Messages API refuses the max_tokens of a request, or "". A body that is no JSON is left to the
/// translation, which names that fault.
fn check_max_tokens(body: &[u8]) -> &'static str {
    let Ok(Value::Object(request)) = gojson::pick(body, &["max_tokens"]) else { return "" };
    match request.get("max_tokens") {
        None => "max_tokens: Field required",
        Some(Value::Number(n)) if n.as_str().parse::<i64>().is_ok_and(|n| n >= 1) => "",
        Some(_) => "max_tokens: Input should be a positive integer",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn max_tokens_is_a_positive_integer() {
        for (body, ok) in [
            (r#"{"max_tokens":5}"#, true),
            ("{}", false),
            (r#"{"max_tokens":0}"#, false),
            (r#"{"max_tokens":1.0}"#, false),
            (r#"{"max_tokens":"5"}"#, false),
            (r#"{"max_tokens":null}"#, false),
            ("[", true),
        ] {
            assert_eq!(check_max_tokens(body.as_bytes()).is_empty(), ok, "{body}");
        }
    }
}
