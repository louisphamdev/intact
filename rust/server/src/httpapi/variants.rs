//! Antigravity lists one model several times, once per thinking level: gemini-3.8-flash-high, -medium, -low, and
//! -tiered (the one the IDE uses without a level). intact lists them as one model, gemini-3.8-flash, and picks the
//! variant from the effort that the client asks for.

use std::collections::BTreeMap;
use std::sync::Arc;

use serde::Deserialize;

use super::Api;
use super::catalog::{body_model, provider_for};
use super::ctx::Ctx;
use intact_core::gojson::{self, null_is_zero};
use intact_store::Connection;
use intact_translate::ANTIGRAVITY;

/// The levels that a model id can end with, longest first, so "-extra-low" is not read as "-low".
const SUFFIXES: [&str; 5] = ["extra-low", "tiered", "medium", "high", "low"];

/// The order of the thinking levels, for the nearest match.
fn rank(level: &str) -> Option<i32> {
    ["extra-low", "low", "medium", "high"].iter().position(|l| *l == level).map(|at| at as i32)
}

/// The variants of one base model: level → upstream id. The level "" is the id without a level, when the provider
/// lists one.
#[derive(Clone, Default, Debug, PartialEq)]
pub struct VariantSet {
    pub ids: BTreeMap<String, String>,
    /// The level of a request that asks for none.
    pub default: String,
}

pub type Groups = BTreeMap<String, VariantSet>;

/// The base of an id and its level; the id itself and "" for a model without a level.
pub fn split_variant(id: &str) -> (&str, &str) {
    let split = SUFFIXES.iter().find_map(|level| {
        let base = id.strip_suffix(level)?.strip_suffix('-')?;
        (!base.is_empty()).then_some((base, *level))
    });
    split.unwrap_or((id, ""))
}

/// Folds the ids that differ only by a level into their base. The default variant is the id without a level, else
/// -tiered, else the highest level.
pub fn group_variants(ids: &[String]) -> (Vec<String>, Groups) {
    let mut groups = Groups::new();
    for id in ids {
        let (base, level) = split_variant(id);
        groups.entry(base.to_owned()).or_default().ids.insert(level.to_owned(), id.clone());
    }
    let bases = groups.keys().cloned().collect();
    for group in groups.values_mut() {
        group.default = if group.ids.contains_key("") {
            String::new()
        } else if group.ids.contains_key("tiered") {
            "tiered".into()
        } else {
            group.ids.keys().max_by_key(|level| rank(level)).cloned().unwrap_or_default()
        };
    }
    // A plain model, with nothing folded.
    groups.retain(|_, group| group.ids.len() > 1 || !group.default.is_empty());
    (bases, groups)
}

impl VariantSet {
    /// The levels in a stable order: the default, then the ranked ones from the highest, then the rest.
    pub fn levels(&self) -> Vec<String> {
        let mut all: Vec<String> = self.ids.keys().cloned().collect();
        all.sort_by_key(|level| (*level != self.default, rank(level).is_none(), rank(level).map(|r| -r)));
        all
    }

    fn id(&self, level: &str) -> &str {
        self.ids.get(level).map_or("", String::as_str)
    }

    /// The upstream id for an effort: a level that the model has, the nearest one it has, or the default for none.
    pub fn pick(&self, effort: &str) -> &str {
        let effort = match effort {
            "" | "none" | "auto" | "default" => return self.id(&self.default),
            "minimal" => "extra-low",
            "xhigh" | "max" => "high",
            other => other,
        };
        if let Some(id) = self.ids.get(effort) {
            return id;
        }
        let Some(want) = rank(effort) else { return self.id(&self.default) };
        // On a tie the higher level wins.
        let near = self.ids.keys().filter_map(|level| rank(level).map(|r| ((r - want).abs(), -r, level))).min();
        self.id(near.map_or(&self.default, |(_, _, level)| level))
    }
}

/// The thinking effort that a request asks for, in any of the shapes that intact accepts. "" when it does not say.
fn effort_of(body: &[u8]) -> String {
    #[derive(Deserialize, Default)]
    #[serde(default)]
    struct Effort {
        #[serde(deserialize_with = "null_is_zero")]
        effort: String,
    }
    #[derive(Deserialize, Default)]
    #[serde(default)]
    struct Thinking {
        #[serde(rename = "type", deserialize_with = "null_is_zero")]
        kind: String,
        #[serde(deserialize_with = "null_is_zero")]
        budget_tokens: i64,
    }
    #[derive(Deserialize, Default)]
    #[serde(default, rename_all = "camelCase")]
    struct Config {
        #[serde(deserialize_with = "null_is_zero")]
        thinking_level: String,
        thinking_budget: Option<i64>,
    }
    #[derive(Deserialize, Default)]
    #[serde(default, rename_all = "camelCase")]
    struct Generation {
        #[serde(deserialize_with = "null_is_zero")]
        thinking_config: Config,
    }
    #[derive(Deserialize, Default)]
    #[serde(default)]
    struct Request {
        #[serde(deserialize_with = "null_is_zero")]
        reasoning_effort: String,
        #[serde(deserialize_with = "null_is_zero")]
        reasoning: Effort,
        #[serde(deserialize_with = "null_is_zero")]
        output_config: Effort,
        #[serde(deserialize_with = "null_is_zero")]
        thinking: Thinking,
        #[serde(rename = "generationConfig", deserialize_with = "null_is_zero")]
        generation: Generation,
    }
    let Ok(b) = gojson::parse_first::<Request>(body) else { return String::new() };
    let budget = |tokens: i64| match tokens {
        0 => "none",
        1..=1500 => "low",
        1501..=6000 => "medium",
        _ => "high",
    };
    let config = b.generation.thinking_config;
    let named = [b.reasoning_effort, b.reasoning.effort, b.output_config.effort, config.thinking_level];
    if let Some(effort) = named.iter().find(|e| !e.is_empty()) {
        return effort.to_lowercase();
    }
    let effort = match b.thinking.kind.as_str() {
        "disabled" => "none",
        "enabled" => budget(b.thinking.budget_tokens),
        _ => config.thinking_budget.map_or("", budget),
    };
    effort.to_owned()
}

/// One try of a request: an account, and the upstream model when intact picks it. "" keeps the request's own.
#[derive(Clone)]
pub struct Attempt {
    pub conn: Connection,
    pub model: String,
}

impl Api {
    /// The listed model that an upstream id belongs to: its base when it is a folded variant, else the id itself.
    pub fn variant_base<'a>(&self, provider: &str, model: &'a str) -> &'a str {
        let (base, level) = split_variant(model);
        let folded = !level.is_empty() && self.cat.get(provider).is_some_and(|e| e.groups.get(base).is_some_and(|g| g.id(level) == model));
        if folded { base } else { model }
    }

    /// Orders the tries of a request: every account in rotation order; then, for a level variant that every account
    /// refused as busy, every account again on the default variant of the model (a -high is refused for capacity far
    /// more often than the -tiered one).
    pub async fn attempts_for(self: &Arc<Self>, ctx: &Ctx, targets: &[Connection], start: usize, body: &[u8]) -> Vec<Attempt> {
        let model = body_model(body).unwrap_or_default();
        let (mut out, mut fallback) = (Vec::with_capacity(targets.len()), Vec::new());
        for i in 0..targets.len() {
            let conn = targets[(start + i) % targets.len()].clone();
            if provider_for(&conn).is_none_or(|p| p.api != ANTIGRAVITY) {
                out.push(Attempt { conn, model: String::new() });
                continue;
            }
            self.catalog_ids(ctx, &conn.provider).await; // the variants come with the list
            let entry = self.cat.get(&conn.provider);
            let picked = entry.as_ref().and_then(|e| e.groups.get(&model)).map(|g| g.pick(&effort_of(body))).filter(|id| !id.is_empty());
            let picked = picked.unwrap_or(&model).to_owned();
            if let Some(group) = entry.as_ref().and_then(|e| e.groups.get(self.variant_base(&conn.provider, &picked))) {
                let default = group.id(&group.default);
                if !default.is_empty() && default != picked {
                    fallback.push(Attempt { conn: conn.clone(), model: default.to_owned() });
                }
            }
            out.push(Attempt { conn, model: picked });
        }
        out.append(&mut fallback);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn levels_fold_into_their_base() {
        let ids: Vec<String> =
            ["g-high", "g-low", "g-extra-low", "h", "h-low", "t-tiered", "t-high", "plain", "-low"].map(String::from).to_vec();
        let (bases, groups) = group_variants(&ids);
        assert_eq!(bases, ["-low", "g", "h", "plain", "t"]);
        assert_eq!(
            groups.iter().map(|(base, g)| (base.as_str(), g.default.as_str())).collect::<Vec<_>>(),
            [("g", "high"), ("h", ""), ("t", "tiered")]
        );
        assert_eq!(groups["g"].levels(), ["high", "low", "extra-low"]);
        assert_eq!(groups["t"].levels(), ["tiered", "high"]);
        for (effort, want) in
            [("", "g-high"), ("medium", "g-high"), ("low", "g-low"), ("minimal", "g-extra-low"), ("max", "g-high"), ("odd", "g-high")]
        {
            assert_eq!(groups["g"].pick(effort), want, "{effort}");
        }
    }

    #[test]
    fn the_effort_is_read_in_every_shape() {
        for (body, want) in [
            (r#"{"reasoning_effort":"High"}"#, "high"),
            (r#"{"reasoning":{"effort":"low"},"reasoning_effort":null}"#, "low"),
            (r#"{"output_config":{"effort":"max"}}"#, "max"),
            (r#"{"thinking":{"type":"enabled","budget_tokens":5000}}"#, "medium"),
            (r#"{"thinking":{"type":"disabled"}}"#, "none"),
            (r#"{"generationConfig":{"thinkingConfig":{"thinkingBudget":-1}}}"#, "high"),
            (r#"{"generationConfig":{"thinkingConfig":{"thinkingBudget":0}}}"#, "none"),
            (r#"{"reasoning":null}"#, ""),
            (r#"{"reasoning_effort":1}"#, ""),
        ] {
            assert_eq!(effort_of(body.as_bytes()), want, "{body}");
        }
    }
}
