//! Who sent a request, and which models they may call.

/// `admin` is set only by the master token, a signed-in session, and no-auth mode; no key name can set it.
#[derive(Clone, Default, Debug)]
pub struct Principal {
    pub admin: bool,
    /// The dashboard key. "" for admin callers and internal jobs.
    pub key_id: String,
    /// A label for drift and logs; never used for access.
    pub name: String,
    /// The "<provider>/<model>" ids that a dashboard key may call; empty allows every model.
    pub models: Vec<String>,
}

/// The name of a request that intact makes for itself: a review, a replay, a model test.
pub const INTACT_JOB: &str = "intact-review";

impl Principal {
    pub fn admin(name: &str) -> Self {
        Self { admin: true, name: name.into(), ..Self::default() }
    }

    /// It owns no key and it is not admin.
    pub fn job() -> Self {
        Self { name: INTACT_JOB.into(), ..Self::default() }
    }

    /// Admin callers, intact's own jobs, and keys with no model list may call any model.
    pub fn allows_all_models(&self) -> bool {
        self.key_id.is_empty() || self.models.is_empty() || self.models.iter().any(|m| m == "*")
    }

    /// Whether this caller may call `model`, as the caller named it.
    pub fn allows_model(&self, provider: &str, upstream_model: &str, model: &str) -> bool {
        if provider.is_empty() { self.allows_bare_model(model) } else { self.allows_provider_model(provider, upstream_model) }
    }

    /// Matches the id exactly, case included, as the upstream sees it: "-high" on an allowed id is another model.
    pub fn allows_provider_model(&self, provider: &str, model: &str) -> bool {
        self.allows_all_models() || self.models.iter().any(|m| m.strip_prefix(provider).and_then(|m| m.strip_prefix('/')) == Some(model))
    }

    /// Whether some allowed "<provider>/<model>" has this id.
    pub fn allows_bare_model(&self, model: &str) -> bool {
        self.allows_all_models() || self.models.iter().any(|m| m.split_once('/').is_some_and(|(_, rest)| rest == model))
    }

    /// The label of a caller for drift and the error log: the name of its API key, "env", or "internal" for
    /// intact's own calls and an open server.
    pub fn client(&self) -> &str {
        if self.name.is_empty() { "internal" } else { &self.name }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_key_calls_only_the_models_on_its_list() {
        let key = |models: &[&str]| Principal {
            key_id: "k".into(),
            models: models.iter().map(|m| (*m).to_owned()).collect(),
            ..Default::default()
        };
        let p = key(&["a/m", "b/x/y"]);
        assert!(p.allows_model("a", "m", "a/m") && p.allows_model("b", "x/y", "b/x/y") && p.allows_model("", "", "x/y"));
        assert!(!p.allows_model("a", "m-high", "a/m-high") && !p.allows_model("a", "M", "a/M") && !p.allows_model("", "", "a/m"));
        assert!(key(&[]).allows_bare_model("q") && key(&["*"]).allows_provider_model("a", "q") && Principal::job().allows_all_models());
    }
}
