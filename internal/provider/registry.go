// Package provider holds the upstream table. A class B provider has a documented
// API and is reached with a plain credential. A class A provider impersonates a
// real tool, so it is only added once that tool's traffic has been captured and
// the exact headers are known.
package provider

import (
	"sort"
	"strings"
)

// Provider describes how to reach one upstream.
//
// Identity and Defaults differ in who wins. Identity names the tool and always
// replaces what the caller sent, because a class A upstream answers differently
// when it does not recognise the client. Defaults select features, so the caller
// keeps control and a default only fills a header that is absent.
//
// An empty AuthHeader means the upstream takes no credential. A BaseURL that
// holds {accountId} is completed per connection (see Setup).
type Provider struct {
	ID         string
	BaseURL    string
	AuthHeader string
	AuthPrefix string
	Identity   map[string]string
	Defaults   map[string]string
	// API is the request shape the upstream speaks: "anthropic", "typesafe", or
	// empty for OpenAI Chat Completions. intact translates between openai and
	// anthropic when the caller uses the other one.
	API string
	// Setup tells the dashboard what a new connection needs besides a label:
	// "key" (the default), "account" (a key and an account id), "none", or
	// "oauth" (an account signs in; it cannot be added with a pasted key).
	Setup string
	// Models is the list to use when the upstream has no model endpoint.
	Models []string
	// Exchange names how the stored credential becomes the bearer the upstream
	// takes: "copilot" trades a GitHub OAuth token for a Copilot token.
	Exchange string
	// RequestIDHeader, when set, carries a fresh random id on each request.
	RequestIDHeader string
	// AccountHeader, when set, carries the ChatGPT account id read from the
	// access token's claims.
	AccountHeader string
	// SessionHeader, when set, carries a stable id per connection.
	SessionHeader string
	// ModelsQuery is appended to the model list URL.
	ModelsQuery string
	// ModelsPath, when set, replaces "/models": the list lives at the base
	// without its "/v1", plus this path (Cloudflare's model search).
	ModelsPath string
	// ModelsURL, when set, is the model list's full URL ({accountId} is
	// filled like the base URL's).
	ModelsURL string
	// NoModelList: the provider has no list; Models is the list.
	NoModelList bool
	// QuotaURL, when set, is where a declared provider's quota is read (see Def).
	QuotaURL string
	// BifrostUA is the User-Agent prefix of the provider's own client. A caller
	// that sends it crosses Bifrost: intact changes only the credential.
	BifrostUA string
	// CredentialBeta lists the Anthropic-Beta values the credential cannot work
	// without; they are added to a native client's own list when it lacks them.
	CredentialBeta []string
	// TestSystem is the system prompt of intact's own test calls. Claude's
	// sign-in token gets an instant 429 unless the system prompt names Claude Code.
	TestSystem string
	// ReplayReasoning: a translated chat request carries the caller's thinking as reasoning_content
	// on its tool-call turns. Only a declared provider opts in (see Def); no built-in one does.
	ReplayReasoning bool
	// StreamOnly: every call goes out as a stream (see Def).
	StreamOnly bool
	// Watch turns on structure drift monitoring. It is set on the providers
	// reached as a real tool (OAuth, impersonated clients), whose formats move
	// with each tool release; a documented API does not need it.
	Watch bool
}

// Generic is an OpenAI-compatible upstream that a connection defines itself
// with its own id and base URL, such as a self-hosted or niche gateway.
func Generic(id, baseURL string) Provider {
	return GenericAPI(id, baseURL, "")
}

// GenericAPI is a custom upstream of a given request shape: "" or "openai"
// (Chat Completions), "responses" (OpenAI Responses), or "anthropic"
// (Messages, keyed with x-api-key as Anthropic's API is).
func GenericAPI(id, baseURL, api string) Provider {
	p := Provider{ID: id, BaseURL: baseURL, AuthHeader: "Authorization", AuthPrefix: "Bearer "}
	switch api {
	case "anthropic":
		p.API = "anthropic"
		p.AuthHeader, p.AuthPrefix = "X-Api-Key", ""
		p.Defaults = map[string]string{"Anthropic-Version": "2023-06-01"}
	case "responses":
		p.API = "responses"
	}
	return p
}

// CustomAPIs are the request shapes a custom provider can speak.
var CustomAPIs = []string{"openai", "anthropic", "responses"}

// WithAccount completes a BaseURL that holds {accountId}.
func (p Provider) WithAccount(accountID string) string {
	return strings.ReplaceAll(p.BaseURL, "{accountId}", accountID)
}

// ClaudeCLIVersion is the Claude Code version intact presents. An old version loses models
// (claude-opus-5-5 needs 2.1.280, 2026-10-01) and quota resets (ineligible:cli_version).
const ClaudeCLIVersion = "2.1.330"

// ClaudeInteractiveUserAgent names the interactive Claude Code CLI. Anthropic offers quota
// resets only to this surface: the "sdk-cli" surface below gets ineligible:surface.
const ClaudeInteractiveUserAgent = "claude-cli/" + ClaudeCLIVersion + " (external, cli)"

// Captured from Claude Code 2.1.278 on 2026-09-20. The upstream rejects an OAuth
// token without claude-code-20250219 and oauth-2025-04-20, so this list is part
// of the credential, not decoration. Details: docs/class-a-claude.md.
const claudeBeta = "claude-code-20250219,oauth-2025-04-20,context-1m-2025-08-07," +
	"interleaved-thinking-2025-05-14,thinking-token-count-2026-05-13," +
	"context-management-2025-06-27,prompt-caching-scope-2026-01-05," +
	"mid-conversation-system-2026-04-07,mid-conversation-tool-changes-2026-07-01," +
	"advanced-tool-use-2025-11-20,mid-conversation-system-clear-at-2026-08-21," +
	"effort-2025-11-24,fallback-credit-2026-06-01,thinking-binding-controls-2026-08-01," +
	"extended-cache-ttl-2025-04-11,cache-diagnosis-2026-04-07"

var registry = map[string]Provider{
	// GitHub Copilot, as the VS Code Copilot Chat extension reaches it. The
	// stored credential is the GitHub OAuth token (gho_…); it is traded for a
	// short-lived Copilot token before each call (see internal/httpapi/copilot.go).
	"github": {
		ID:         "github",
		BaseURL:    "https://api.githubcopilot.com",
		AuthHeader: "Authorization",
		AuthPrefix: "Bearer ",
		Exchange:   "copilot",
		Watch:      true,
		Identity: map[string]string{
			"Copilot-Integration-Id":              "vscode-chat",
			"Editor-Version":                      "vscode/" + CopilotVSCodeVersion,
			"Editor-Plugin-Version":               "copilot-chat/" + CopilotChatVersion,
			"User-Agent":                          "GitHubCopilotChat/" + CopilotChatVersion,
			"Openai-Intent":                       "conversation-panel",
			"X-Github-Api-Version":                CopilotAPIVersion,
			"X-Vscode-User-Agent-Library-Version": "electron-fetch",
			"X-Initiator":                         "user",
		},
		RequestIDHeader: "X-Request-Id",
	},
	// Codex, the ChatGPT backend the Codex CLI uses: the Responses API over
	// HTTP with server-sent events, with the ChatGPT OAuth access token.
	"codex": {
		ID:         "codex",
		BaseURL:    "https://chatgpt.com/backend-api/codex",
		API:        "responses",
		Watch:      true,
		AuthHeader: "Authorization",
		AuthPrefix: "Bearer ",
		BifrostUA:  "codex_cli_rs/,codex_exec/",
		Identity: map[string]string{
			"Originator": "codex_cli_rs",
			"User-Agent": "codex_cli_rs/" + CodexCLIVersion,
			"Version":    CodexCLIVersion,
		},
		Setup:         "oauth",
		AccountHeader: "ChatGPT-Account-ID",
		SessionHeader: "Session_id",
		ModelsQuery:   "client_version=" + CodexCLIVersion,
		Models: []string{"gpt-6-astra", "gpt-5.6-sol", "gpt-5.6-terra", "gpt-5.6-luna", "gpt-5.5",
			"gpt-5.4", "gpt-5.4-mini", "gpt-5.3-codex-spark"},
	},
	// Antigravity: Google's Cloud Code Assist (v1internal) as the Antigravity
	// CLI reaches it, with the Google OAuth token. The Gemini request travels
	// inside an envelope naming the account's Cloud project.
	"antigravity": {
		ID:         "antigravity",
		BaseURL:    "https://daily-cloudcode-pa.googleapis.com",
		API:        "antigravity",
		Watch:      true,
		AuthHeader: "Authorization",
		AuthPrefix: "Bearer ",
		BifrostUA:  "antigravity/cli/",
		Identity:   map[string]string{"User-Agent": AntigravityUserAgent},
		Setup:      "oauth",
	},
	"groq": {
		ID:         "groq",
		BaseURL:    "https://api.groq.com/openai/v1",
		AuthHeader: "Authorization",
		AuthPrefix: "Bearer ",
	},
	// Class B, documented OpenAI-compatible APIs: a plain Bearer credential.
	"nvidia": {
		ID:         "nvidia",
		BaseURL:    "https://integrate.api.nvidia.com/v1",
		AuthHeader: "Authorization",
		AuthPrefix: "Bearer ",
	},
	// Cloudflare Workers AI serves an OpenAI-compatible API under the account.
	"cloudflare-ai": {
		ID:         "cloudflare-ai",
		BaseURL:    "https://api.cloudflare.com/client/v4/accounts/{accountId}/ai/v1",
		AuthHeader: "Authorization",
		AuthPrefix: "Bearer ",
		Setup:      "account",
		// Workers AI has no OpenAI-style /models; its own search lists the
		// text models with their properties (reasoning, paid plan).
		ModelsPath:  "/models/search",
		ModelsQuery: "task=Text%20Generation&per_page=100",
		// Used when the search cannot be read.
		Models: []string{
			"@cf/deepseek-ai/deepseek-r1-distill-qwen-32b", "@cf/meta/llama-3.1-70b-instruct-fp8-fast",
			"@cf/meta/llama-3.1-8b-instruct-awq", "@cf/meta/llama-3.1-8b-instruct-fp8-fast",
			"@cf/meta/llama-3.2-1b-instruct", "@cf/meta/llama-3.2-3b-instruct",
			"@cf/meta/llama-3.3-70b-instruct-fp8-fast", "@cf/mistralai/mistral-small-3.1-24b-instruct",
			"@cf/moonshotai/kimi-k2.5", "@cf/moonshotai/kimi-k2.6", "@cf/qwen/qwen2.5-coder-32b-instruct",
			"@cf/qwen/qwq-32b", "@cf/zai-org/glm-4.7-flash",
		},
	},
	"openrouter": {
		ID:         "openrouter",
		BaseURL:    "https://openrouter.ai/api/v1",
		AuthHeader: "Authorization",
		AuthPrefix: "Bearer ",
	},
	// TypeSafe AI is not OpenAI-shaped (POST /systemone with a state+questions
	// body), but it uses a Bearer token and returns a usage object, so the
	// passthrough carries it without a translation layer. Captured from
	// docs.typesafe.ai on 2026-09-21.
	"typesafe": {
		ID:         "typesafe",
		BaseURL:    "https://api.typesafe.ai/v1",
		API:        "typesafe",
		Models:     []string{"jev-latest"},
		AuthHeader: "Authorization",
		AuthPrefix: "Bearer ",
	},
	"claude": {
		ID:      "claude",
		BaseURL: "https://api.anthropic.com/v1",
		API:     "anthropic",
		Watch:   true,
		Setup:   "oauth",
		// Anthropic's /models needs a live token; this list stands in without one.
		Models:         []string{"claude-opus-5", "claude-sonnet-5", "claude-fable-5-1", "claude-fable-5", "claude-haiku-4-5-20251001"},
		AuthHeader:     "Authorization",
		AuthPrefix:     "Bearer ",
		BifrostUA:      "claude-cli/",
		CredentialBeta: []string{"claude-code-20250219", "oauth-2025-04-20"},
		TestSystem:     "You are Claude Code, Anthropic's official CLI for Claude.",
		Identity: map[string]string{
			"User-Agent": "claude-cli/" + ClaudeCLIVersion + " (external, sdk-cli)",
			"X-App":      "cli",
			"Anthropic-Dangerous-Direct-Browser-Access": "true",
		},
		Defaults: map[string]string{
			"Anthropic-Version": "2023-06-01",
			"Anthropic-Beta":    claudeBeta,
		},
	},
}

// The Copilot Chat versions intact presents, from 9router's registry.
const (
	CopilotVSCodeVersion = "1.110.0"
	CopilotChatVersion   = "0.38.0"
	CopilotAPIVersion    = "2025-04-01"
)

// AntigravityUserAgent is copied verbatim from a captured Antigravity CLI. Its
// OAuth client is the one intact signs in with, so the pair stays consistent.
// cl= is the changelist the release binary embeds; it changes with the version.
const (
	AntigravityVersion   = "1.5.22"
	AntigravityUserAgent = "antigravity/cli/" + AntigravityVersion + " (aidev_client; os_type=windows; arch=amd64; cl=1034017464; auth_method=consumer)"
)

// CodexCLIVersion is the Codex CLI version intact presents; the backend hides
// models that need a newer client.
const CodexCLIVersion = "0.172.0"

// Bifrost reports that a caller with this User-Agent is the provider's own
// client, which reaches its account with only the credential changed.
func (p Provider) Bifrost(userAgent string) bool {
	for _, ua := range strings.Split(p.BifrostUA, ",") {
		if ua = strings.TrimSpace(ua); ua != "" && strings.HasPrefix(userAgent, ua) {
			return true
		}
	}
	return false
}

// Lookup returns the provider with this id.
func Lookup(id string) (Provider, bool) {
	if p, ok := registry[id]; ok {
		return p, ok
	}
	if d, ok := Declared(id); ok {
		return d.Provider(), true
	}
	return Provider{}, false
}

// Builtin reports whether id is a provider written in code.
func Builtin(id string) bool {
	_, ok := registry[id]
	return ok
}

// IDs returns the registered provider ids in sorted order.
func IDs() []string {
	out := make([]string, 0, len(registry))
	for id := range registry {
		out = append(out, id)
	}
	out = append(out, DeclaredIDs()...)
	sort.Strings(out)
	return out
}

// BifrostProviderIDs lists the providers whose own client intact recognises by User-Agent.
// The order follows the registry, so two providers claiming the same prefix would be a startup
// error rather than a coin toss.
func BifrostProviderIDs() []string {
	var ids []string
	for _, id := range IDs() {
		if p, ok := Lookup(id); ok && p.BifrostUA != "" {
			ids = append(ids, id)
		}
	}
	return ids
}
