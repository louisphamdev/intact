use std::collections::BTreeMap;
use std::sync::LazyLock;

use serde::Serialize;

use super::def::{declared, declared_ids};

/// How to reach one upstream.
///
/// Identity and defaults differ in who wins. Identity names the tool and always replaces what the caller sent,
/// because a class A upstream answers differently when it does not recognise the client. Defaults select
/// features, so the caller keeps control and a default only fills a header that is absent.
///
/// An empty auth_header means the upstream takes no credential. A base_url that holds {accountId} is completed
/// per connection (see setup).
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Provider {
    pub id: String,
    pub base_url: String,
    pub auth_header: String,
    pub auth_prefix: String,
    pub identity: BTreeMap<String, String>,
    pub defaults: BTreeMap<String, String>,
    /// The request shape the upstream speaks: "anthropic", "typesafe", or empty for OpenAI Chat Completions.
    pub api: String,
    /// What a new connection needs besides a label: "key" (the default), "account" (a key and an account id),
    /// "none", or "oauth" (an account signs in; it cannot be added with a pasted key).
    pub setup: String,
    /// The list to use when the upstream has no model endpoint.
    pub models: Vec<String>,
    /// How the stored credential becomes the bearer: "copilot" trades a GitHub OAuth token for a Copilot token.
    pub exchange: String,
    /// Carries a fresh random id on each request.
    pub request_id_header: String,
    /// Carries the ChatGPT account id read from the access token's claims.
    pub account_header: String,
    /// Carries a stable id per connection.
    pub session_header: String,
    /// Appended to the model list URL.
    pub models_query: String,
    /// Replaces "/models": the list lives at the base without its "/v1", plus this path (Cloudflare's search).
    pub models_path: String,
    /// The model list's full URL ({accountId} is filled like the base URL's).
    pub models_url: String,
    /// The provider has no list; models is the list.
    pub no_model_list: bool,
    /// Where a declared provider's quota is read (see Def).
    pub quota_url: String,
    /// The User-Agent prefix of the provider's own client. A caller that sends it crosses Bifrost: intact changes
    /// only the credential.
    pub bifrost_ua: String,
    /// The Anthropic-Beta values the credential cannot work without; they are added to a native client's own list.
    pub credential_beta: Vec<String>,
    /// The system prompt of intact's own test calls. Claude's sign-in token gets an instant 429 unless the
    /// system prompt names Claude Code.
    pub test_system: String,
    /// A translated chat request carries the caller's thinking as reasoning_content on its tool-call turns.
    pub replay_reasoning: bool,
    /// Every call goes out as a stream (see Def).
    pub stream_only: bool,
    /// Structure drift monitoring, for the providers reached as a real tool, whose formats move with each release.
    pub watch: bool,
}

/// An OpenAI-compatible upstream that a connection defines itself with its own id and base URL.
pub fn generic(id: &str, base_url: &str) -> Provider {
    generic_api(id, base_url, "")
}

/// A custom upstream of a given request shape: "" or "openai" (Chat Completions), "responses" (OpenAI
/// Responses), or "anthropic" (Messages, keyed with x-api-key as Anthropic's API is).
pub fn generic_api(id: &str, base_url: &str, api: &str) -> Provider {
    let mut p =
        Provider { id: s(id), base_url: s(base_url), auth_header: s("Authorization"), auth_prefix: s("Bearer "), ..Provider::default() };
    match api {
        "anthropic" => {
            p.api = s("anthropic");
            (p.auth_header, p.auth_prefix) = (s("X-Api-Key"), String::new());
            p.defaults = map([("Anthropic-Version", s("2023-06-01"))]);
        }
        "responses" => p.api = s("responses"),
        _ => {}
    }
    p
}

/// The request shapes a custom provider can speak.
pub const CUSTOM_APIS: [&str; 3] = ["openai", "anthropic", "responses"];

/// The Claude Code version intact presents. An old version loses models (claude-opus-5-5 needs 2.1.280,
/// 2026-10-01) and quota resets (ineligible:cli_version).
pub const CLAUDE_CLI_VERSION: &str = "2.1.330";

/// Names the interactive Claude Code CLI. Anthropic offers quota resets only to this surface.
pub const CLAUDE_INTERACTIVE_USER_AGENT: &str = "claude-cli/2.1.330 (external, cli)";

// Captured from Claude Code 2.1.278 on 2026-09-20. The upstream rejects an OAuth token without
// claude-code-20250219 and oauth-2025-04-20, so this list is part of the credential. See docs/class-a-claude.md.
const CLAUDE_BETA: &str = concat!(
    "claude-code-20250219,oauth-2025-04-20,context-1m-2025-08-07,interleaved-thinking-2025-05-14,",
    "thinking-token-count-2026-05-13,context-management-2025-06-27,prompt-caching-scope-2026-01-05,",
    "mid-conversation-system-2026-04-07,mid-conversation-tool-changes-2026-07-01,",
    "advanced-tool-use-2025-11-20,mid-conversation-system-clear-at-2026-08-21,effort-2025-11-24,",
    "fallback-credit-2026-06-01,thinking-binding-controls-2026-08-01,extended-cache-ttl-2025-04-11,",
    "cache-diagnosis-2026-04-07",
);

// The Copilot Chat versions intact presents, from 9router's registry.
pub const COPILOT_VSCODE_VERSION: &str = "1.110.0";
pub const COPILOT_CHAT_VERSION: &str = "0.38.0";
pub const COPILOT_API_VERSION: &str = "2025-04-01";

// Copied verbatim from a captured Antigravity CLI. Its OAuth client is the one intact signs in with, so the pair
// stays consistent. cl= is the changelist the release binary embeds; it changes with the version.
pub const ANTIGRAVITY_VERSION: &str = "1.5.22";
pub const ANTIGRAVITY_USER_AGENT: &str =
    "antigravity/cli/1.5.22 (aidev_client; os_type=windows; arch=amd64; cl=1034017464; auth_method=consumer)";

/// The Codex CLI version intact presents; the backend hides models that need a newer client.
pub const CODEX_CLI_VERSION: &str = "0.172.0";

fn s(text: &str) -> String {
    text.to_owned()
}

fn map<const N: usize>(pairs: [(&str, String); N]) -> BTreeMap<String, String> {
    pairs.into_iter().map(|(k, v)| (s(k), v)).collect()
}

fn list(all: &[&str]) -> Vec<String> {
    all.iter().map(|t| s(t)).collect()
}

static REGISTRY: LazyLock<BTreeMap<String, Provider>> = LazyLock::new(|| {
    let mut all = BTreeMap::new();
    let mut add = |p: Provider| all.insert(p.id.clone(), p);
    // GitHub Copilot, as the VS Code Copilot Chat extension reaches it. The
    // stored credential is the GitHub OAuth token (gho_…); it is traded for a
    // short-lived Copilot token before each call (see internal/httpapi/copilot.go).
    add(Provider {
        id: s("github"),
        base_url: s("https://api.githubcopilot.com"),
        auth_header: s("Authorization"),
        auth_prefix: s("Bearer "),
        exchange: s("copilot"),
        watch: true,
        identity: map([
            ("Copilot-Integration-Id", s("vscode-chat")),
            ("Editor-Version", format!("vscode/{}", COPILOT_VSCODE_VERSION)),
            ("Editor-Plugin-Version", format!("copilot-chat/{}", COPILOT_CHAT_VERSION)),
            ("User-Agent", format!("GitHubCopilotChat/{}", COPILOT_CHAT_VERSION)),
            ("Openai-Intent", s("conversation-panel")),
            ("X-Github-Api-Version", s(COPILOT_API_VERSION)),
            ("X-Vscode-User-Agent-Library-Version", s("electron-fetch")),
            ("X-Initiator", s("user")),
        ]),
        request_id_header: s("X-Request-Id"),
        ..Provider::default()
    });
    // Codex, the ChatGPT backend the Codex CLI uses: the Responses API over
    // HTTP with server-sent events, with the ChatGPT OAuth access token.
    add(Provider {
        id: s("codex"),
        base_url: s("https://chatgpt.com/backend-api/codex"),
        api: s("responses"),
        watch: true,
        auth_header: s("Authorization"),
        auth_prefix: s("Bearer "),
        bifrost_ua: s("codex_cli_rs/,codex_exec/"),
        identity: map([
            ("Originator", s("codex_cli_rs")),
            ("User-Agent", format!("codex_cli_rs/{}", CODEX_CLI_VERSION)),
            ("Version", s(CODEX_CLI_VERSION)),
        ]),
        setup: s("oauth"),
        account_header: s("ChatGPT-Account-ID"),
        session_header: s("Session_id"),
        models_query: format!("client_version={}", CODEX_CLI_VERSION),
        models: list(&[
            "gpt-6-astra",
            "gpt-5.6-sol",
            "gpt-5.6-terra",
            "gpt-5.6-luna",
            "gpt-5.5",
            "gpt-5.4",
            "gpt-5.4-mini",
            "gpt-5.3-codex-spark",
        ]),
        ..Provider::default()
    });
    // Antigravity: Google's Cloud Code Assist (v1internal) as the Antigravity
    // CLI reaches it, with the Google OAuth token. The Gemini request travels
    // inside an envelope naming the account's Cloud project.
    add(Provider {
        id: s("antigravity"),
        base_url: s("https://daily-cloudcode-pa.googleapis.com"),
        api: s("antigravity"),
        watch: true,
        auth_header: s("Authorization"),
        auth_prefix: s("Bearer "),
        bifrost_ua: s("antigravity/cli/"),
        identity: map([("User-Agent", s(ANTIGRAVITY_USER_AGENT))]),
        setup: s("oauth"),
        ..Provider::default()
    });
    add(Provider {
        id: s("groq"),
        base_url: s("https://api.groq.com/openai/v1"),
        auth_header: s("Authorization"),
        auth_prefix: s("Bearer "),
        ..Provider::default()
    });
    // Class B, documented OpenAI-compatible APIs: a plain Bearer credential.
    add(Provider {
        id: s("nvidia"),
        base_url: s("https://integrate.api.nvidia.com/v1"),
        auth_header: s("Authorization"),
        auth_prefix: s("Bearer "),
        ..Provider::default()
    });
    // Cloudflare Workers AI serves an OpenAI-compatible API under the account.
    add(Provider {
        id: s("cloudflare-ai"),
        base_url: s("https://api.cloudflare.com/client/v4/accounts/{accountId}/ai/v1"),
        auth_header: s("Authorization"),
        auth_prefix: s("Bearer "),
        setup: s("account"),
        // Workers AI has no OpenAI-style /models; its own search lists the
        // text models with their properties (reasoning, paid plan).
        models_path: s("/models/search"),
        models_query: s("task=Text%20Generation&per_page=100"),
        // Used when the search cannot be read.
        models: list(&[
            "@cf/deepseek-ai/deepseek-r1-distill-qwen-32b",
            "@cf/meta/llama-3.1-70b-instruct-fp8-fast",
            "@cf/meta/llama-3.1-8b-instruct-awq",
            "@cf/meta/llama-3.1-8b-instruct-fp8-fast",
            "@cf/meta/llama-3.2-1b-instruct",
            "@cf/meta/llama-3.2-3b-instruct",
            "@cf/meta/llama-3.3-70b-instruct-fp8-fast",
            "@cf/mistralai/mistral-small-3.1-24b-instruct",
            "@cf/moonshotai/kimi-k2.5",
            "@cf/moonshotai/kimi-k2.6",
            "@cf/qwen/qwen2.5-coder-32b-instruct",
            "@cf/qwen/qwq-32b",
            "@cf/zai-org/glm-4.7-flash",
        ]),
        ..Provider::default()
    });
    add(Provider {
        id: s("openrouter"),
        base_url: s("https://openrouter.ai/api/v1"),
        auth_header: s("Authorization"),
        auth_prefix: s("Bearer "),
        ..Provider::default()
    });
    // TypeSafe AI is not OpenAI-shaped (POST /systemone with a state+questions
    // body), but it uses a Bearer token and returns a usage object, so the
    // passthrough carries it without a translation layer. Captured from
    // docs.typesafe.ai on 2026-09-21.
    add(Provider {
        id: s("typesafe"),
        base_url: s("https://api.typesafe.ai/v1"),
        api: s("typesafe"),
        models: list(&["jev-latest"]),
        auth_header: s("Authorization"),
        auth_prefix: s("Bearer "),
        ..Provider::default()
    });
    add(Provider {
        id: s("claude"),
        base_url: s("https://api.anthropic.com/v1"),
        api: s("anthropic"),
        watch: true,
        setup: s("oauth"),
        // Anthropic's /models needs a live token; this list stands in without one.
        models: list(&["claude-opus-5", "claude-sonnet-5", "claude-fable-5-1", "claude-fable-5", "claude-haiku-4-5-20251001"]),
        auth_header: s("Authorization"),
        auth_prefix: s("Bearer "),
        bifrost_ua: s("claude-cli/"),
        credential_beta: list(&["claude-code-20250219", "oauth-2025-04-20"]),
        test_system: s("You are Claude Code, Anthropic's official CLI for Claude."),
        identity: map([
            ("User-Agent", format!("claude-cli/{} (external, sdk-cli)", CLAUDE_CLI_VERSION)),
            ("X-App", s("cli")),
            ("Anthropic-Dangerous-Direct-Browser-Access", s("true")),
        ]),
        defaults: map([("Anthropic-Version", s("2023-06-01")), ("Anthropic-Beta", s(CLAUDE_BETA))]),
        ..Provider::default()
    });
    all
});

pub(super) fn builtin_provider(id: &str) -> Option<&'static Provider> {
    REGISTRY.get(id)
}

impl Provider {
    /// Completes a base_url that holds {accountId}.
    pub fn with_account(&self, account_id: &str) -> String {
        self.base_url.replace("{accountId}", account_id)
    }

    /// Whether the caller is the provider's own client, which reaches its account with only the credential changed.
    pub fn bifrost(&self, user_agent: &str) -> bool {
        self.bifrost_ua.split(',').map(str::trim).any(|ua| !ua.is_empty() && user_agent.starts_with(ua))
    }
}

/// The provider with this id.
pub fn lookup(id: &str) -> Option<Provider> {
    builtin_provider(id).cloned().or_else(|| declared(id).map(|d| d.provider()))
}

/// Whether id is a provider written in code.
pub fn builtin(id: &str) -> bool {
    builtin_provider(id).is_some()
}

/// The provider ids in sorted order.
pub fn ids() -> Vec<String> {
    let mut out: Vec<String> = REGISTRY.keys().cloned().collect();
    out.extend(declared_ids());
    out.sort();
    out
}

/// The providers whose own client intact recognises by User-Agent, in the order of ids(), so two that claim the
/// same prefix are not a coin toss.
pub fn bifrost_provider_ids() -> Vec<String> {
    ids().into_iter().filter(|id| lookup(id).is_some_and(|p| !p.bifrost_ua.is_empty())).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_constants_that_repeat_a_version_agree_with_it() {
        assert_eq!(CLAUDE_INTERACTIVE_USER_AGENT, format!("claude-cli/{CLAUDE_CLI_VERSION} (external, cli)"));
        assert!(ANTIGRAVITY_USER_AGENT.starts_with(&format!("antigravity/cli/{ANTIGRAVITY_VERSION} ")));
        assert!(REGISTRY.values().all(|p| !p.replay_reasoning), "no built-in provider replays reasoning");
        let codex = lookup("codex").unwrap();
        assert!(codex.bifrost("codex_exec/0.160.1 (Debian)") && !codex.bifrost("xcodex_exec/1") && !codex.bifrost("codex_exec"));
    }
}
