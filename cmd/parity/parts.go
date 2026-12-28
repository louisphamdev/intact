//go:build parity || parity_parts

package main

import (
	"archive/tar"
	"bytes"
	"context"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"io"
	"math"
	"math/rand"
	"mime"
	"net/http"
	"net/http/httptest"
	"regexp"
	"strings"
	"time"

	"github.com/louisphamdev/intact/internal/agsecret"
	"github.com/louisphamdev/intact/internal/auth"
	"github.com/louisphamdev/intact/internal/filter"
	"github.com/louisphamdev/intact/internal/oauth"
	"github.com/louisphamdev/intact/internal/provider"
	"github.com/louisphamdev/intact/internal/servertools"
	"github.com/louisphamdev/intact/internal/usage"
	"github.com/louisphamdev/intact/internal/websearch"
	"github.com/ulikunitz/xz"
)

// ---- random values

type ptMap = map[string]any

func ptPick[T any](r *rand.Rand, all ...T) T { return all[r.Intn(len(all))] }

func ptChance(r *rand.Rand, percent int) bool { return r.Intn(100) < percent }

func ptJoin(r *rand.Rand, most int, parts ...string) string {
	var b strings.Builder
	for n := r.Intn(most + 1); n > 0; n-- {
		b.WriteString(ptPick(r, parts...))
	}
	return b.String()
}

func ptList(r *rand.Rand, most int, one func() any) []any {
	out := []any{}
	for n := r.Intn(most + 1); n > 0; n-- {
		out = append(out, one())
	}
	return out
}

// ptObj is an object with each key present most of the time.
func ptObj(r *rand.Rand, fields ptMap) ptMap {
	keys := make([]string, 0, len(fields))
	for k := range fields {
		keys = append(keys, k)
	}
	sortStringsPt(keys)
	out := ptMap{}
	for _, k := range keys {
		if ptChance(r, 85) {
			out[k] = fields[k]
		}
	}
	return out
}

func sortStringsPt(s []string) {
	for i := 1; i < len(s); i++ {
		for j := i; j > 0 && s[j] < s[j-1]; j-- {
			s[j], s[j-1] = s[j-1], s[j]
		}
	}
}

func ptText(r *rand.Rand) string {
	return ptJoin(r, 6, "a", "B", " ", "\n", "\n\n", "é", "日", "😀", "<", ">", "&", "\"", "\\", "\u2028", ".", "the query", "x-anthropic-billing-header: cc=1", "\t", "1", "_", "-", "{", "}")
}

func ptScalar(r *rand.Rand) any {
	return ptPick[any](r, nil, true, false, 0, 1, -3, 42, 1.5, "", "a", "x y", json.Number("1.50"), json.Number("10000000000000001"), []any{}, ptMap{})
}

func ptURL(r *rand.Rand) string {
	if ptChance(r, 4) {
		return ptText(r)
	}
	scheme := ptPick(r, "http://", "https://", "http://", "https://", "HTTP://", "ftp://", "javascript:", "http:", "http:/", "http:///", "//", "", " https://", "data:image/", "1http://", ":", "ht-tp+x.1://")
	host := ptPick(r, "example.com", "api.example.com", "Example.COM", "127.0.0.1", "[::1]", "[::1", "[fe80::1%25en0]", "[1.2.3.4]", "[::ffff:1.2.3.4]", "a b", "host%41", "%c3%a9.com", "%zz", "%2", "user@host", "u ser@host", "us%er@host", "us%4@host", "u:p@ss@host", "bücher.de", "a|b", "a\"b", "a<b>", "a{b}", "a^b", "a`b", "", "a:b", "x]", "a[", "@", "é@h", "{accountId}.dev")
	port := ptPick(r, "", "", "", ":0", ":8080", ":", ":x", ":-1", ":80:90")
	path := ptPick(r, "", "", "/", "/v1", "/v1/", "/{accountId}/v1", "/%41", "/%g1", "/a b", "?q=%zz", "#f%zz", "#ok", "?", "??", "/é?x#y", "\x01", "\x7f", "  ")
	return scheme + host + port + path
}

// ---- provider

func ptProvider(p provider.Provider) ptMap {
	all := ptMap{"id": p.ID, "base_url": p.BaseURL, "auth_header": p.AuthHeader, "auth_prefix": p.AuthPrefix, "identity": p.Identity,
		"defaults": p.Defaults, "api": p.API, "setup": p.Setup, "models": p.Models, "exchange": p.Exchange,
		"request_id_header": p.RequestIDHeader, "account_header": p.AccountHeader, "session_header": p.SessionHeader,
		"models_query": p.ModelsQuery, "models_path": p.ModelsPath, "models_url": p.ModelsURL, "no_model_list": p.NoModelList,
		"quota_url": p.QuotaURL, "bifrost_ua": p.BifrostUA, "credential_beta": p.CredentialBeta, "test_system": p.TestSystem,
		"replay_reasoning": p.ReplayReasoning, "stream_only": p.StreamOnly, "watch": p.Watch}
	for k, v := range all {
		raw, _ := json.Marshal(v)
		switch string(raw) {
		case `""`, "null", "{}", "[]", "false":
			delete(all, k)
		}
	}
	return all
}

// ptSorted turns a struct into a map, so its keys print in byte order.
func ptSorted(v any) any {
	raw, _ := json.Marshal(v)
	d := json.NewDecoder(bytes.NewReader(raw))
	d.UseNumber()
	var out any
	_ = d.Decode(&out)
	return out
}

func ptID(r *rand.Rand) string {
	return ptPick(r, "quotaco", "my-co", "a", "0", "x-copy", "groq", "claude", "codex", "antigravity", "github", "cloudflare-ai", "typesafe", "nvidia", "openrouter", "nope", "A-B", " Spaced ", "-bad", "a_b", "é", "İstanbul", "ΑΣ", "K", "", strings.Repeat("a", 40), strings.Repeat("a", 41))
}

func ptDef(r *rand.Rand) ptMap {
	good := ptChance(r, 60)
	url := func() string {
		if good {
			return ptPick(r, "https://api.co/v1", "https://api.co/v1/", "http://127.0.0.1:8794/v1", " https://h/{accountId}/v1 ", "https://h/{accountId}/quota", "https://h/q")
		}
		return ptURL(r)
	}
	d := ptMap{"id": ptPick(r, "quotaco", "my-co", "antigravity-lite"), "baseUrl": url()}
	if !good {
		d["id"] = ptID(r)
	}
	opt := func(percent int, key string, value any) {
		if ptChance(r, percent) {
			d[key] = value
		}
	}
	opt(30, "name", ptPick(r, "", "Name", "<é>"))
	opt(20, "color", ptPick(r, "#aaBB09", "#12345", "#1234567", "red", "#gggggg", ""))
	opt(20, "icon", ptPick(r, "https://x/i.png", "data:image/png;base64,AA", "http://x/i.png", "data:text/html,x", ""))
	opt(70, "kind", ptPick[any](r, "", "apikey", "oauth-code", "oauth-device", "oauth-code", "oauth-device", "other", nil))
	opt(70, "api", ptPick(r, "", "openai", "openai", "anthropic", "responses", "typesafe", "gemini"))
	opt(20, "authHeader", ptPick(r, "", "X-Key"))
	opt(20, "authPrefix", ptPick(r, "", "Token "))
	header := ptPick(r, "X-A", "anthropic-version", "Anthropic-Version", "x b", "", " ", "a:b", "a\r\n", "é\u00a0 ", "\t")
	if good {
		header = ptPick(r, "X-A", "anthropic-version", "Anthropic-Version")
	}
	opt(25, "headers", ptMap{header: "v", "Ok": "w"})
	opt(20, "identity", ptPick[any](r, ptMap{"User-Agent": "ua/1"}, ptMap{}, nil))
	opt(35, "modelsUrl", ptPick(r, "", "none", url()))
	opt(35, "models", ptPick[any](r, []any{}, []any{" m1 ", "", "m2"}, []any{"  "}, nil))
	opt(30, "quotaUrl", ptPick(r, "", " "+url()+" ", url()))
	opt(20, "replayReasoning", ptChance(r, 60))
	opt(20, "streamOnly", ptChance(r, 60))
	opt(15, "testSystem", "You are Codex.")
	opt(10, "builtin", true)
	opt(10, "of", ptPick(r, "antigravity", "claude", "groq", "nope", "quotaco", ""))
	kind, _ := d["kind"].(string)
	if strings.HasPrefix(kind, "oauth") || ptChance(r, 20) {
		o := ptMap{"clientId": "cid", "tokenUrl": "https://a/token", "authorizeUrl": "https://a/auth", "redirectUri": "http://localhost/cb", "deviceCodeUrl": "https://a/device"}
		if !good || ptChance(r, 30) {
			o[ptPick(r, "clientId", "tokenUrl", "authorizeUrl", "redirectUri", "deviceCodeUrl", "verifyUrl")] = ptPick(r, "", "javascript:x", "/rel", "https://ok.dev/x")
		}
		if ptChance(r, 30) {
			o["noPkce"], o["jsonToken"], o["extra"] = ptChance(r, 50), ptChance(r, 50), ptMap{"access_type": "offline"}
			o["clientSecret"], o["scope"] = "s", "a b"
		}
		opt(95, "oauth", o)
	}
	return d
}

func ptDefs(r *rand.Rand) []any {
	return ptList(r, 3, func() any {
		d := ptDef(r)
		if ptChance(r, 70) {
			d["id"] = ptPick(r, "quotaco", "x-copy", "my-co", "zz")
		}
		return d
	})
}

func ptDeclare(raw json.RawMessage) {
	provider.SetDeclared(arg[[]provider.Def](raw))
}

// ---- filter

func ptPattern(r *rand.Rand) string {
	return ptJoin(r, 6, "^", "$", ".", ".*", "+", "?", "*", "{2}", "{1,}", "{,2}", "{", "}", "{1001}", "{01}", "{1,2}?", "(", ")", "(?:", "(?i)", "(?x)", "(?s:", "(?-m:", "(?P<n>", "|", "[", "]", "[^", "-", "&&", "~~", "--", "[:alpha:]", "[:^digit:]", "[[:space:]]",
		"\\d", "\\D", "\\w", "\\W", "\\s", "\\S", "\\b", "\\B", "\\.", "\\<", "\\>", "\\{", "\\Q", "\\E", "\\101", "\\1", "\\0", "\\x41", "\\x{e9}", "\\pL", "\\p{Greek}", "\\z", "\\A", "\\Z", "\\k", "\\]", "\\\\", "\\-",
		"a", "b", "c", "k", "s", "1", " ", "é", "x-anthropic-", "billing", ":", "\n")
}

func ptSystem(r *rand.Rand) string {
	return ptJoin(r, 8, "x-anthropic-billing-header: cc=1", "\n", "\n\n", "\n\n\n", "a", "b", "aaa", "abc", " ", "\t", "\v", "\r", "é", "éa", "١", "K", "ſ", "\u212a", "<", ">", "{", "}", "&", "~", "-", "1", "_", "A", ".", "[", "]", "\\", "billing", "  ")
}

func ptSchema(r *rand.Rand, depth int) any {
	if depth > 2 || ptChance(r, 15) {
		return ptScalar(r)
	}
	return ptObj(r, ptMap{"type": "object", "$id": "x", "example": ptScalar(r),
		"properties": ptPick[any](r, ptObj(r, ptMap{"example": ptSchema(r, depth+1), "$id": ptSchema(r, depth+1), "a": ptSchema(r, depth+1)}), ptSchema(r, depth+1)),
		"items":      ptPick[any](r, ptSchema(r, depth+1), []any{ptSchema(r, depth+1)})})
}

func ptContent(r *rand.Rand, text func(*rand.Rand) string) any {
	return ptPick[any](r, text(r), text(r), []any{ptObj(r, ptMap{"type": "text", "text": text(r)}), ptObj(r, ptMap{"text": ptPick[any](r, text(r), 5)}), ptScalar(r)}, []any{}, ptScalar(r))
}

func ptRequest(r *rand.Rand, text func(*rand.Rand) string, depth int) ptMap {
	message := func() any {
		if ptChance(r, 8) {
			return ptScalar(r)
		}
		return ptObj(r, ptMap{"role": ptPick[any](r, "system", "developer", "user", "assistant", 1), "content": ptContent(r, text),
			"cache_control": ptMap{"t": 1}})
	}
	tool := func() any {
		if ptChance(r, 8) {
			return ptScalar(r)
		}
		return ptObj(r, ptMap{"name": "f", "input_schema": ptSchema(r, 0), "parameters": ptSchema(r, 0),
			"function":             ptPick[any](r, ptObj(r, ptMap{"parameters": ptSchema(r, 0), "strict": true}), ptScalar(r)),
			"functionDeclarations": ptPick[any](r, []any{ptObj(r, ptMap{"parameters": ptSchema(r, 0), "parametersJsonSchema": ptSchema(r, 0)})}, ptScalar(r))})
	}
	fields := ptMap{"model": "m", "n": json.Number(ptPick(r, "1.50", "0", "-0", "1e+5", "123456789012345678")), "thinking": ptScalar(r),
		"system": ptContent(r, text), "instructions": ptContent(r, text),
		"messages": ptList(r, 3, message), "input": ptPick[any](r, ptList(r, 3, message), text(r)),
		"systemInstruction": ptPick[any](r, ptObj(r, ptMap{"role": "user", "parts": ptContent(r, text)}), ptMap{}, ptScalar(r)),
		"tools":             ptList(r, 3, tool)}
	out := ptMap{}
	keys := []string{"input", "instructions", "messages", "model", "n", "system", "systemInstruction", "thinking", "tools"}
	for _, k := range keys {
		if ptChance(r, 40) {
			out[k] = fields[k]
		}
	}
	if depth == 0 && ptChance(r, 25) {
		out["request"] = ptPick[any](r, ptRequest(r, text, 1), ptScalar(r))
	}
	return out
}

func ptBody(r *rand.Rand, v any) string {
	raw, _ := json.Marshal(v)
	switch r.Intn(25) {
	case 0:
		return string(raw) + ptPick(r, " x", "{}", "]", " 1")
	case 1:
		return ptPick(r, "", "null", "[1]", "\"a\"", "12", "{", "not json", "{\"a\":1,\"a\":2}", " \n{}")
	case 2:
		if len(raw) > 1 {
			return string([]rune(string(raw))[:r.Intn(len([]rune(string(raw))))])
		}
	}
	return string(raw)
}

func ptRules(r *rand.Rand) []any {
	return ptList(r, 3, func() any {
		kind := ptPick(r, "field", "field", "schema", "system", "system", "header")
		switch kind {
		case "field":
			n := 1 + r.Intn(3)
			parts := make([]string, n)
			for i := range parts {
				parts[i] = ptPick(r, "*", "messages", "content", "tools", "function", "parameters", "thinking", "cache_control", "request", "systemInstruction", "parts", "system", "n", "strict", "a", "text")
			}
			return []any{kind, strings.Join(parts, ".")}
		case "schema":
			return []any{kind, ptPick(r, "example", "$id", "type", "properties", "a", "items")}
		case "header":
			return []any{kind, ptPick(r, "anthropic-beta", "X-ÉA", "a b", "x-app")}
		}
		return []any{kind, ptPick(r, "^x-anthropic-billing-header:.*$", "a+", "^a.*$", "\\bbilling\\b", "\\s+$", "(?i)k", "^$", "é", ".")}
	})
}

func ptCompile(raw json.RawMessage) ([]filter.Rule, any) {
	var rules []filter.Rule
	for _, pair := range arg[[][2]string](raw) {
		rule, err := filter.Compile(pair[0], pair[1])
		if err != nil {
			return nil, ptRuleError(err)
		}
		rules = append(rules, rule)
	}
	return rules, nil
}

// The text after "bad expression:" is the one of each regexp engine.
func ptRuleError(err error) any {
	message := err.Error()
	if strings.HasPrefix(message, "bad expression:") {
		message = "bad expression:"
	}
	return ptMap{"error": message}
}

// ---- usage

func ptUsageValue(r *rand.Rand) any {
	return ptPick[any](r, 0, 1, 5, 100, 4446, 100000, -2, nil, json.Number("1.5"), "7")
}

func ptUsageObject(r *rand.Rand) any {
	if ptChance(r, 5) {
		return ptScalar(r)
	}
	out := ptMap{}
	for _, k := range []string{"prompt_tokens", "completion_tokens", "input_tokens", "output_tokens", "cache_read_input_tokens", "cache_creation_input_tokens", "promptTokenCount", "candidatesTokenCount", "thoughtsTokenCount", "cachedContentTokenCount"} {
		if ptChance(r, 25) {
			out[k] = ptPick[any](r, 0, 1, 5, 100, 4446, ptUsageValue(r))
		}
	}
	for _, k := range []string{"prompt_tokens_details", "input_tokens_details"} {
		if ptChance(r, 15) {
			out[k] = ptPick[any](r, ptMap{"cached_tokens": ptPick(r, 0, 3, 900)}, ptMap{}, nil, ptMap{"cached_tokens": ptUsageValue(r)}, ptScalar(r))
		}
	}
	return out
}

func ptUsagePart(r *rand.Rand) ptMap {
	out := ptMap{}
	if ptChance(r, 40) {
		out["model"] = ptPick[any](r, "m", "claude-é", "", nil, "m2", 3)
	}
	if ptChance(r, 15) {
		out["modelVersion"] = ptPick[any](r, "gemini-3", "", nil)
	}
	if ptChance(r, 45) {
		out["usage"] = ptUsageObject(r)
	}
	if ptChance(r, 20) {
		out["usageMetadata"] = ptUsageObject(r)
	}
	return out
}

func ptEnvelope(r *rand.Rand) any {
	out := ptUsagePart(r)
	for _, k := range []string{"message", "response"} {
		if ptChance(r, 15) {
			out[k] = ptPick[any](r, ptUsagePart(r), ptUsagePart(r), ptUsagePart(r), nil, "text")
		}
	}
	if ptChance(r, 10) {
		out["content"] = ptPick(r, "see data:image/png", "data: {}")
	}
	return out
}

func ptStream(r *rand.Rand) string {
	if ptChance(r, 30) {
		return ptPick(r, "", " ", "\u00a0", "\v\n") + ptBody(r, ptEnvelope(r))
	}
	var b strings.Builder
	for n := r.Intn(5); n >= 0; n-- {
		raw, _ := json.Marshal(ptEnvelope(r))
		switch r.Intn(10) {
		case 0:
			b.WriteString("event: x\n")
		case 1:
			b.WriteString("data: [DONE]\n\n")
		case 2:
			b.WriteString(ptPick(r, "data:\n", "data: {\n", "  data:{}  \r\n", ": ping\n", "data"))
		}
		b.WriteString(ptPick(r, "data: ", "data:", "  data: ", "\u00a0data:\u00a0", ""))
		b.Write(raw)
		b.WriteString(ptPick(r, "\n", "\n\n", "\r\n", ""))
	}
	return b.String()
}

// ---- auth

func ptSecret(r *rand.Rand) string {
	switch r.Intn(6) {
	case 0:
		return ptPick(r, "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ", "AEBAGBAFAYDQQCIKBMGA2DQPCA======", "aebagbaf aydqqcik bmga2dqpca", "", "====", "A", "AAA", "1890", "ſı", "ﬀAAAAAAA")
	case 1:
		return ptJoin(r, 20, "A", "b", "2", "7", "=", " ", "\t", "\n", "0", "1", "8", "é", "\u00a0", "ſ", "-")
	}
	return ptJoin(r, 40, "A", "B", "C", "M", "Z", "a", "z", "2", "3", "7", "Q")
}

func ptTime(r *rand.Rand) int64 {
	return ptPick[int64](r, 0, 29, 30, 59, 1_700_000_000, 1_800_000_000+int64(r.Intn(100000)), int64(r.Intn(100000)))
}

func ptMangle(r *rand.Rand, s string) string {
	switch r.Intn(8) {
	case 0:
		if len(s) > 0 {
			return s[:r.Intn(len(s))]
		}
	case 1:
		return s + ptPick(r, "0", " ", ".", "a")
	case 2:
		return ptPick(r, " ", "\n", "") + s + ptPick(r, " ", "\t", "")
	case 3:
		return ptPick(r, "", "x", ".", "a.b", "000000", "é")
	case 4:
		return "1" + s
	}
	return s
}

// ---- websearch

func ptTool(r *rand.Rand) any {
	if ptChance(r, 8) {
		return ptScalar(r)
	}
	return ptObj(r, ptMap{"type": ptPick[any](r, "web_search_20250305", "web_search", "", "custom", "function", nil, 1),
		"name": ptPick[any](r, "web_search", "WebSearch", "Read", "websearch", ""), "input_schema": ptPick[any](r, nil, ptMap{}, ptMap{"type": "object"}, false)})
}

func ptSearchText(r *rand.Rand) string {
	if ptChance(r, 8) {
		return strings.Repeat(ptPick(r, "é", "ab ", "日"), 150+r.Intn(400))
	}
	return ptPick(r, "", " ", "Perform a web search for the query: ", "PERFORM A WEB SEARCH FOR THE QUERY:", "  perform a web search for the query:  ", "perform a web search", "İ") + ptText(r)
}

func ptSearchBody(r *rand.Rand) string {
	body := ptMap{}
	if ptChance(r, 70) {
		body["tools"] = ptPick[any](r, ptList(r, 3, func() any { return ptTool(r) }), ptList(r, 3, func() any { return ptTool(r) }), nil, "x")
	}
	if ptChance(r, 40) {
		body["tool_choice"] = ptPick[any](r, ptMap{"type": "auto"}, ptMap{"type": "tool", "name": "web_search"}, ptMap{"name": "WebSearch"}, ptMap{"name": "Read"}, "auto", nil)
	}
	if ptChance(r, 50) {
		body["system"] = ptPick[any](r, ptText(r), []any{ptMap{"type": "text", "text": "a"}}, []any{}, nil, 3)
	}
	if ptChance(r, 80) {
		body["messages"] = ptList(r, 3, func() any {
			if ptChance(r, 8) {
				return ptScalar(r)
			}
			return ptObj(r, ptMap{"role": ptPick(r, "user", "user", "assistant", "system"), "content": ptContent(r, ptSearchText)})
		})
	}
	body["n"] = json.Number(ptPick(r, "1.50", "10000000000000001"))
	return ptBody(r, body)
}

func ptResults(r *rand.Rand) []any {
	return ptList(r, 3, func() any {
		return ptMap{"Title": ptText(r), "URL": ptPick(r, "https://a", "", ptText(r)), "Snippet": ptPick(r, "", ptText(r)), "Age": ptPick(r, "", "2 days")}
	})
}

// ptAnswer is the answer of a search service.
func ptAnswer(r *rand.Rand, name string) string {
	entry := func() any {
		if ptChance(r, 5) {
			return ptScalar(r)
		}
		out := ptMap{}
		for _, k := range []string{"title", "url", "content", "publishedDate", "description", "age", "link", "snippet", "date", "text", "Title", "URL"} {
			if ptChance(r, 50) {
				out[k] = ptPick[any](r, ptText(r), "2026-11-29T08:00:00", "T1", "", nil, "x", "y")
			}
		}
		if ptChance(r, 3) {
			out["title"] = 5
		}
		return out
	}
	list := ptPick[any](r, ptList(r, 4, entry), ptList(r, 4, entry), ptList(r, 4, entry), nil, "x")
	body := ptMap{}
	key := map[string]string{"serper": "organic"}[name]
	if key == "" {
		key = "results"
	}
	if name == "brave" {
		body["web"] = ptPick[any](r, ptMap{"results": list}, ptMap{"results": list}, ptMap{}, nil, 1)
	} else {
		body[key] = list
	}
	if name == "searxng" && ptChance(r, 50) {
		body["unresponsive_engines"] = ptPick[any](r, []any{[]any{"google", "CAPTCHA"}, []any{"bing", nil, true, 3}}, []any{}, []any{nil}, []any{[]any{ptMap{"a": []any{1}}}}, nil, []any{"x"})
	}
	return ptBody(r, body)
}

func ptServe(status int, body string) *httptest.Server {
	return httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.WriteHeader(status)
		_, _ = io.WriteString(w, body)
	}))
}

// ---- agsecret

const ptSecretA = "GOCSPX-right0000000000000000000000"

func ptScript(r *rand.Rand) string {
	id := ptPick(r, agsecret.ClientID, agsecret.ClientID, agsecret.ClientID, "884354919052-x.apps.googleusercontent.com", strings.ReplaceAll(agsecret.ClientID, ".", "x"))
	name := ptPick(r, "_fe", "$a", "A9_", "é", "1a", "")
	secret := ptPick(r, ptSecretA, "GOCSPX-short", "GOCSPX-fake_with-a-dash_and_an_underscore", "GOCSPX-é00000000000000000000000")
	return ptJoin(r, 3, "x=1;", "\"GOCSPX-wrong0000000000000000000000\";", "\n") + `"` + id + ptPick(r, `",`, `",`, `", `, `";`) + name + ptPick(r, `="`, `="`, `='`) + secret + `"` + ptJoin(r, 2, ",z=2", "é")
}

func ptPackage(r *rand.Rand) []byte {
	var tb bytes.Buffer
	tw := tar.NewWriter(&tb)
	format := ptPick(r, tar.FormatUnknown, tar.FormatGNU, tar.FormatPAX, tar.FormatUSTAR)
	for n := r.Intn(3); n >= 0; n-- {
		name := ptPick(r, "./usr/share/antigravity/resources/app/out/main.js", "./usr/share/antigravity/resources/app/out/main.js", "./a/package.json", "resources/app/out/main.js", "./"+strings.Repeat("d/", 70)+"resources/app/out/main.js", "./é/resources/app/out/main.js", "./x/")
		body := ptScript(r)
		kind := byte(tar.TypeReg)
		if strings.HasSuffix(name, "/") {
			kind, body = tar.TypeDir, ""
		}
		if err := tw.WriteHeader(&tar.Header{Name: name, Mode: 0o644, Size: int64(len(body)), Typeflag: kind, Format: format}); err == nil {
			_, _ = tw.Write([]byte(body))
		}
	}
	_ = tw.Close()
	var xb bytes.Buffer
	xw, _ := xz.NewWriter(&xb)
	_, _ = xw.Write(tb.Bytes())
	_ = xw.Close()
	data := xb.Bytes()
	if ptChance(r, 5) {
		data = []byte("not xz at all")
	}
	var ab bytes.Buffer
	ab.WriteString(ptPick(r, "!<arch>\n", "!<arch>\n", "!<arch>\n", "!<arch>\n", "!<arch>\n", "!<nope>\n"))
	member := func(name string, body []byte) {
		size := fmt.Sprint(len(body))
		if ptChance(r, 2) {
			size = ptPick(r, "-1", "x", "999999")
		}
		fmt.Fprintf(&ab, "%-16s%-12d%-6d%-6d%-8s%-10s`\n", name, 0, 0, 0, "100644", size)
		ab.Write(body)
		if len(body)%2 == 1 {
			ab.WriteByte('\n')
		}
	}
	member("debian-binary", []byte("2.0\n"))
	member("control.tar.xz", []byte(ptPick(r, "odd", "even", "")))
	member(ptPick(r, "data.tar.xz", "data.tar.xz", "data.tar.xz", "data.tar.xz/", "data.tar.gz"), data)
	out := ab.Bytes()
	if ptChance(r, 5) {
		out = out[:r.Intn(len(out))]
	}
	return out
}

// ---- servertools

func ptPage(r *rand.Rand) string {
	return ptJoin(r, 14, "<title>", "</title>", "<TITLE a=1>", "<p>", "</p>", "<br>", "<br/>", "<div class=\"x\">", "</li>", "<h1>", "</h7>", "<pre>", "<param>", "<script>", "</script >", "<style>", "</style>", "<head>", "</head>", "<header>", "<svg>", "</svg>", "<scripté>", "<!--", "-->", "<", ">", "<a href='x>y'>",
		"text", " ", "  \t", "\n", "\n \n", "\r", "\v", "\u00a0", "é", "&", "&amp;", "&lt;", "&gt", "&amp", "&notit;", "&nbsp;", "&ampx", "&#", "&#x", "&#;", "&#65;", "&#x41", "&#x80;", "&#0;", "&#xD800;", "&#4294967361;", "&#99999999;", "&AElig", "&acE;", "&nvlt;", "&zzz;", ";", "&frac34;", "&frac34x", "&é;")
}

func ptDomains(r *rand.Rand) []any {
	return ptList(r, 2, func() any {
		return ptPick(r, "example.com", " Example.COM ", "api.example.com", "example.com/path", "other.org", "", "/", "com", "127.0.0.1", "::1")
	})
}

func ptSimpleURL(r *rand.Rand) string {
	if ptChance(r, 5) {
		return "https://example.com/" + strings.Repeat("a", 220+r.Intn(20))
	}
	scheme := ptPick(r, "http://", "https://", "HTTPS://", "ftp://", "http:", "", "//")
	user := ptPick(r, "", "", "", "u@", "u:p@", "@")
	host := ptPick(r, "example.com", "API.Example.com", "docs.api.example.com", "badexample.com", "other.org", "127.0.0.1", "[::1]", "", "a b")
	return scheme + user + host + ptPick(r, "", ":80", ":x", ":") + ptPick(r, "", "/", "/a?b#c", "/%zz", "/é", " ")
}

func ptFetchConfig(a, b json.RawMessage) servertools.FetchConfig {
	return servertools.FetchConfig{Allowed: arg[[]string](a), Blocked: arg[[]string](b)}
}

func ptToolName(r *rand.Rand) string {
	return ptPick(r, "get_weather", "search_files", "send_email", "Read", "é_tool", "a", "", "web_fetch", "tool_search_tool_regex")
}

func ptDescription(r *rand.Rand) string {
	return ptJoin(r, 8, "Get ", "the ", "weather ", "files ", "email ", "a ", "person ", "location ", "Straße ", "ΟΔΟΣ ", "١٢ ", "x2 ", "data_base ", "query. ", "İ ", "ǅ ", "ⅷ ", "city ")
}

func ptDefinition(r *rand.Rand) ptMap {
	property := func() any {
		return ptPick[any](r, ptMap{"description": ptDescription(r)}, ptMap{"type": "string"}, 1)
	}
	return ptObj(r, ptMap{"name": ptToolName(r), "description": ptDescription(r),
		"input_schema": ptPick[any](r, ptMap{"properties": ptObj(r, ptMap{"location": property(), "query": property(), "b": property()})}, ptMap{"type": "object"}, nil)})
}

func ptDefinitions(r *rand.Rand) []any {
	return ptList(r, 6, func() any { return ptDefinition(r) })
}

func ptBlock(r *rand.Rand) any {
	id := ptPick(r, "a", "b")
	switch r.Intn(12) {
	case 0:
		return ptObj(r, ptMap{"type": "text", "text": ptPick(r, "", "see https://seen.invalid/a, and http://u:p@h.invalid/x.", ptText(r))})
	case 1:
		return ptObj(r, ptMap{"type": "thinking", "thinking": ptPick(r, "", "hm"), "signature": ptPick(r, "", "sig")})
	case 2:
		return ptObj(r, ptMap{"type": ptPick(r, "tool_use", "server_tool_use"), "id": id, "name": ptPick(r, "tool_search_tool_regex", "find", "web_fetch", "Read", "get_weather"), "input": ptPick[any](r, ptMap{}, ptMap{"pattern": "weather"}, ptMap{"url": "https://seen.invalid/a"}, nil)})
	case 3:
		return ptObj(r, ptMap{"type": "web_search_tool_result", "tool_use_id": id, "content": []any{ptMap{"url": ptPick(r, "https://found.invalid/y.", "")}, 2}})
	case 4:
		return ptObj(r, ptMap{"type": "mcp_tool_use", "id": id, "name": "echo", "server_name": "demo", "input": ptMap{"text": "a"}})
	case 5:
		return ptObj(r, ptMap{"type": "mcp_tool_result", "tool_use_id": id, "is_error": ptChance(r, 50), "content": ptContent(r, ptText)})
	case 6:
		return ptObj(r, ptMap{"type": "tool_search_tool_result", "tool_use_id": id, "content": ptPick[any](r,
			ptMap{"type": "tool_search_tool_search_result", "tool_references": ptList(r, 3, func() any { return ptMap{"type": "tool_reference", "tool_name": ptToolName(r)} })},
			ptMap{"type": "tool_search_tool_result_error", "error_message": "bad"}, nil)})
	case 7:
		return ptObj(r, ptMap{"type": "web_fetch_tool_result", "tool_use_id": id, "content": ptPick[any](r,
			ptObj(r, ptMap{"type": "web_fetch_result", "url": ptPick(r, "https://read.invalid/p!", ""), "content": ptObj(r, ptMap{"title": ptPick(r, "", "T"), "source": ptMap{"data": ptText(r)}})}),
			ptMap{"type": "web_fetch_tool_result_error", "error_code": "unavailable"}, "x")})
	case 8:
		return ptObj(r, ptMap{"type": "tool_result", "tool_use_id": id, "content": ptPick[any](r, "https://result.invalid/z", []any{ptMap{"type": "text", "text": "http://block.invalid/t)"}}, []any{ptMap{"type": "tool_reference", "tool_name": ptToolName(r)}, ptMap{"type": "text", "text": "x"}}, []any{}, nil)})
	}
	return ptPick[any](r, ptScalar(r), ptMap{"type": "other"})
}

func ptPlanMessage(r *rand.Rand) any {
	if ptChance(r, 5) {
		return ptScalar(r)
	}
	return ptObj(r, ptMap{"role": ptPick(r, "user", "assistant"), "extra": 1,
		"content": ptPick[any](r, "read https://seen.invalid/a now", ptList(r, 4, func() any { return ptBlock(r) }), ptList(r, 4, func() any { return ptBlock(r) }), []any{}, nil)})
}

// ptPlanBody has no MCP server, and every page it may fetch is refused before a connection.
func ptPlanBody(r *rand.Rand) ptMap {
	tools := []any{}
	if ptChance(r, 70) {
		tools = append(tools, ptObj(r, ptMap{"type": ptPick(r, "tool_search_tool_regex_20251119", "tool_search_tool_bm25_20251119"), "name": ptPick(r, "find", "")}))
	}
	if ptChance(r, 60) {
		fetch := ptObj(r, ptMap{"type": "web_fetch_20250910", "name": ptPick(r, "web_fetch", ""), "max_uses": ptPick[any](r, 0, 1, 2, json.Number("1.5"), "2"), "blocked_domains": []any{"h.invalid"}})
		fetch["type"] = "web_fetch_20250910"
		fetch["allowed_domains"] = []any{"allowed.invalid"}
		tools = append(tools, fetch)
	}
	if ptChance(r, 15) {
		tools = append(tools, ptMap{"type": "mcp_toolset", "mcp_server_name": "demo"})
	}
	for n := r.Intn(5); n > 0; n-- {
		if ptChance(r, 8) {
			tools = append(tools, ptScalar(r))
			continue
		}
		d := ptDefinition(r)
		if ptChance(r, 60) {
			d["defer_loading"] = ptPick[any](r, true, true, false, "true")
		}
		tools = append(tools, d)
	}
	if ptChance(r, 2) {
		for i := 0; i < 205; i++ {
			tools = append(tools, ptMap{"name": fmt.Sprintf("t%d", i), "defer_loading": true})
		}
	}
	body := ptMap{"model": "m", "n": json.Number("10000000000000001")}
	if ptChance(r, 90) {
		body["tools"] = tools
	}
	if ptChance(r, 90) {
		body["messages"] = ptList(r, 5, func() any { return ptPlanMessage(r) })
	}
	if ptChance(r, 40) {
		body["stream"] = ptPick[any](r, true, false, "yes")
	}
	if ptChance(r, 30) {
		body["tool_choice"] = ptPick[any](r, ptMap{"type": "any"}, ptMap{"type": "tool", "name": "find"}, ptMap{"type": "auto"}, nil)
	}
	if ptChance(r, 8) {
		body["mcp_servers"] = []any{ptPick[any](r, ptMap{"name": "demo"}, ptMap{"url": "https://x"}, 1)}
	}
	return body
}

func ptModelAnswer(r *rand.Rand) string {
	block := func() any {
		switch r.Intn(5) {
		case 0:
			return ptMap{"type": "tool_use", "id": "t1", "name": ptPick(r, "find", "tool_search_tool_regex", "tool_search_tool_bm25"), "input": ptPick[any](r,
				ptMap{"pattern": ptPick(r, "weather", "EMAIL|files", "(", "", strings.Repeat("a", 201)), "query": ptPick(r, "weather city", "email a person", "", strings.Repeat("é", 251)), "limit": ptPick[any](r, 0, 1, 2, -1, json.Number("1.5"))}, ptMap{}, nil, "x")}
		case 1:
			return ptMap{"type": "tool_use", "id": "t2", "name": "web_fetch", "input": ptMap{"url": ptPick(r, "https://unseen.invalid/", "https://seen.invalid/a", " https://seen.invalid/a. ", "http://u:p@h.invalid/x", "https://found.invalid/y", "https://read.invalid/p", "https://result.invalid/z", "http://block.invalid/t", "", "https://seen.invalid/"+strings.Repeat("a", 250))}}
		case 2:
			return ptMap{"type": "tool_use", "id": "t3", "name": ptPick(r, "Read", "get_weather", ""), "input": ptMap{"a": 1}}
		case 3:
			return ptMap{"type": "text", "text": ptText(r)}
		}
		return ptBlock(r)
	}
	usage := func() any {
		return ptObj(r, ptMap{"input_tokens": ptPick[any](r, 10, 0, json.Number("1.5")), "output_tokens": 5,
			"service_tier": ptPick[any](r, "standard", 1), "server_tool_use": ptPick[any](r, ptMap{"web_search_requests": 1, "x": "y"}, "no"), "note": "x"})
	}
	message := ptObj(r, ptMap{"id": "msg_1", "model": ptPick[any](r, "m", nil), "content": ptPick[any](r, ptList(r, 4, block), ptList(r, 4, block), []any{}, "x", nil),
		"stop_reason": ptPick[any](r, "tool_use", "end_turn", nil, 1), "stop_sequence": ptPick[any](r, nil, "s"), "usage": ptPick[any](r, usage(), usage(), nil)})
	return ptBody(r, message)
}

var ptIDs = regexp.MustCompile(`(srvtoolu_|mcptoolu_)[0-9a-f]{24}`)

// The text after it is the one of each regexp engine.
var ptRegexpText = regexp.MustCompile(`(error parsing regexp: )(?:[^"\\]|\\.)*`)

func ptSame(out []byte) string {
	return ptRegexpText.ReplaceAllString(ptIDs.ReplaceAllString(string(out), "${1}X"), "${1}X")
}

func ptPlan(a []json.RawMessage) any {
	p, err := servertools.Prepare(context.Background(), []byte(arg[string](a[0])))
	if err != nil {
		return ptMap{"error": err.Error()}
	}
	request, _ := p.Request()
	out := []any{p.Stream, string(request)}
	if preface := arg[[]any](a[2]); len(preface) == 2 {
		call, _ := preface[0].(map[string]any)
		result, _ := preface[1].(map[string]any)
		p.Preface(call, result, 2)
	}
	for _, answer := range arg[[]string](a[1]) {
		next, final, err := p.Advance(context.Background(), []byte(answer))
		if err != nil {
			out = append(out, "not JSON")
			break
		}
		if next != nil {
			out = append(out, ptSame(next))
			continue
		}
		raw, _ := json.Marshal(final)
		out = append(out, ptSame(raw))
		break
	}
	return out
}

func ptHeader(r *rand.Rand) string {
	return ptPick(r, "text/html", "TEXT/HTML; charset=utf-8", " text/plain ;x=1", "application/json", "application/ld+json", "application/atom+xml", "application/pdf", "image/png", "application/javascript", "application/xml", "application/xhtml+xml", "", "text", "text/", "/html", "a b/c", "text/html/x", "text/é", "text/plain; bad", "video/mp4;", "+json", "x+xml", ";a=b", "application/json ; charset=\"a;b\"")
}

func init() {
	add := func(name string, f func(a []json.RawMessage) any, gen func(r *rand.Rand) []any) {
		functions[name] = f
		generators = append(generators, func(r *rand.Rand) (string, []any) { return name, gen(r) })
	}
	text := func(a json.RawMessage) string { return arg[string](a) }

	add("provider.Normalize", func(a []json.RawMessage) any {
		provider.SetDeclared(nil)
		d := arg[provider.Def](a[0])
		if err := d.Normalize(); err != nil {
			return ptMap{"error": err.Error()}
		}
		return ptMap{"ok": ptSorted(d), "provider": ptProvider(d.Provider())}
	}, func(r *rand.Rand) []any { return []any{ptDef(r)} })
	add("provider.Provider", func(a []json.RawMessage) any {
		return ptProvider(arg[provider.Def](a[0]).Provider())
	}, func(r *rand.Rand) []any { return []any{ptDef(r)} })
	add("provider.httpURL", func(a []json.RawMessage) any { return provider.ParityHTTPURL(text(a[0])) },
		func(r *rand.Rand) []any { return []any{ptURL(r)} })
	add("provider.Lookup", func(a []json.RawMessage) any {
		ptDeclare(a[0])
		defer provider.SetDeclared(nil)
		id, ua := text(a[1]), text(a[2])
		p, ok := provider.Lookup(id)
		return ptMap{"ok": ok, "provider": ptProvider(p), "bifrost": p.Bifrost(ua), "builtin": provider.Builtin(id), "base": provider.Base(id),
			"ids": provider.IDs(), "bifrostIds": provider.BifrostProviderIDs(), "account": p.WithAccount(ua)}
	}, func(r *rand.Rand) []any {
		return []any{ptDefs(r), ptPick(r, "quotaco", "x-copy", "my-co", "zz", "claude", "codex", "antigravity", "github", "groq", "nvidia", "cloudflare-ai", "openrouter", "typesafe", "nope", ""),
			ptPick(r, "", "claude-cli/2.1 (x)", "codex_cli_rs/0.1", "codex_exec/1", "codex_exec", "xcodex_exec/1", "antigravity/cli/1", " curl")}
	})
	add("provider.GenericAPI", func(a []json.RawMessage) any {
		return ptProvider(provider.GenericAPI(text(a[0]), text(a[1]), text(a[2])))
	}, func(r *rand.Rand) []any {
		return []any{ptID(r), ptURL(r), ptPick(r, "", "openai", "anthropic", "responses", "typesafe")}
	})

	add("filter.Compile", func(a []json.RawMessage) any {
		rule, err := filter.Compile(text(a[0]), text(a[1]))
		if err != nil {
			return ptRuleError(err)
		}
		return ptMap{"pattern": rule.Pattern, "headers": len(filter.Headers([]filter.Rule{rule}))}
	}, func(r *rand.Rand) []any {
		kind := ptPick(r, "field", "schema", "system", "system", "system", "header", "nope", "")
		pattern := ptPick(r, "", "  ", "a.b", "a..b", ".a", " *.x ", "anthropic-BETA", "x y", "é-a", "a-é", "-a-", "\"q\"\n", ptText(r))
		if kind == "system" {
			pattern = ptPattern(r)
		}
		return []any{kind, pattern}
	})
	add("filter.System", func(a []json.RawMessage) any {
		rule, err := filter.Compile(filter.System, text(a[0]))
		if err != nil {
			return ptRuleError(err)
		}
		body, changed := filter.Apply([]byte(text(a[1])), []filter.Rule{rule})
		return ptMap{"changed": changed, "body": string(body)}
	}, func(r *rand.Rand) []any {
		raw, _ := json.Marshal(ptMap{"system": ptSystem(r)})
		return []any{ptPattern(r), string(raw)}
	})
	add("filter.Apply", func(a []json.RawMessage) any {
		rules, failed := ptCompile(a[0])
		if failed != nil {
			return failed
		}
		body, changed := filter.Apply([]byte(text(a[1])), rules)
		return ptMap{"changed": changed, "body": string(body)}
	}, func(r *rand.Rand) []any { return []any{ptRules(r), ptBody(r, ptRequest(r, ptSystem, 0))} })
	add("filter.SystemTexts", func(a []json.RawMessage) any { return append([]string{}, filter.SystemTexts([]byte(text(a[0])))...) },
		func(r *rand.Rand) []any { return []any{ptBody(r, ptRequest(r, ptSystem, 0))} })

	add("usage.Parse", func(a []json.RawMessage) any {
		c := usage.Parse([]byte(text(a[0])))
		return []any{c.Model, c.InputTokens, c.OutputTokens, c.CachedTokens, c.Found}
	}, func(r *rand.Rand) []any { return []any{ptStream(r)} })

	add("auth.ValidateSecret", func(a []json.RawMessage) any {
		err := auth.ValidateSecret(text(a[0]))
		code, _ := auth.ParityTOTPAt(text(a[0]), arg[int64](a[1]))
		if err != nil {
			return ptMap{"error": err.Error(), "code": code}
		}
		return ptMap{"code": code}
	}, func(r *rand.Rand) []any { return []any{ptSecret(r), ptTime(r)} })
	add("auth.MatchStep", func(a []json.RawMessage) any {
		c := auth.NewConfig(text(a[0]), "", []byte("k"), 1)
		return auth.ParityCheckCodeAt(c, text(a[1]), arg[int64](a[2]))
	}, func(r *rand.Rand) []any {
		secret, now := ptSecret(r), ptTime(r)+100
		code, _ := auth.ParityTOTPAt(secret, now+ptPick[int64](r, 0, -30, 30, -60, 60, 7))
		return []any{secret, ptMangle(r, code), now}
	})
	add("auth.CheckCode", func(a []json.RawMessage) any {
		c := auth.NewConfig(text(a[0]), "", []byte("k"), 1)
		out := []bool{}
		for _, try := range arg[[][]json.RawMessage](a[1]) {
			out = append(out, auth.ParityCheckCodeAt(c, text(try[0]), arg[int64](try[1])))
		}
		return out
	}, func(r *rand.Rand) []any {
		secret, now := "GEZDGNBVGY3TQOJQ"+ptJoin(r, 8, "A", "7"), ptTime(r)+1000
		tries := []any{}
		for n := r.Intn(6); n >= 0; n-- {
			now += ptPick[int64](r, 0, 0, 30, 90)
			code, _ := auth.ParityTOTPAt(secret, now+ptPick[int64](r, 0, -30, 30, 0))
			tries = append(tries, []any{code, now})
		}
		return []any{secret, tries}
	})
	add("auth.Session", func(a []json.RawMessage) any {
		key, token, now := []byte(text(a[0])), text(a[1]), arg[int64](a[2])
		c := auth.NewConfig("", "", key, arg[int64](a[3]))
		id, ok := c.DeviceID(token)
		return ptMap{"signed": auth.ParitySignSession(key, now), "valid": auth.ParityValidSession(key, token, now), "device": []any{id, ok}}
	}, func(r *rand.Rand) []any {
		key, now := ptPick(r, "k", "server-secret-key", "é"+ptText(r)), ptTime(r)
		if key == "" {
			key = "k"
		}
		token := auth.ParitySignSession([]byte(ptPick(r, key, key, key, "other")), now+ptPick[int64](r, -5, 0, 1, 3600))
		if ptChance(r, 40) {
			payload := ptPick(r, "abc", "+9999999999", "-1", "", "1e3", "99999999999999999999", "id-é", "0123abcd", " 5")
			token = payload + "." + auth.ParitySign([]byte(key), payload)
		}
		return []any{key, ptMangle(r, token), now, ptPick[int64](r, 1, 3600)}
	})
	add("auth.CheckAPIToken", func(a []json.RawMessage) any {
		return auth.NewConfig("", text(a[0]), []byte("k"), 1).CheckAPIToken(text(a[1]))
	}, func(r *rand.Rand) []any {
		token := ptPick(r, "machine-token", "", "é", "t ")
		return []any{token, ptPick(r, "Bearer "+token, "Bearer "+token, "bearer "+token, "Bearer", "Bearer ", "", token, "Bearer "+token+"x", "Bearer x", "Bearé "+token)}
	})

	add("oauth.Refresh", func(a []json.RawMessage) any {
		server := ptServe(200, text(a[0]))
		defer server.Close()
		access, refresh, expires, err := oauth.Refresh(context.Background(), server.URL, "c", "s", "r", false)
		if err != nil {
			message := err.Error()
			if strings.HasPrefix(message, "decode token response:") {
				message = "decode token response:"
			}
			return ptMap{"error": message}
		}
		return []any{access, refresh, int64(math.Round(time.Until(expires).Seconds()))}
	}, func(r *rand.Rand) []any {
		body := ptObj(r, ptMap{"access_token": ptPick[any](r, "at", "é", "", nil, 1), "refresh_token": ptPick[any](r, "rt", "", nil, 2),
			"expires_in": ptPick[any](r, 3600, 60, 0, -5, nil, json.Number("60.0"), "60"), "other": 1})
		return []any{ptBody(r, body)}
	})

	add("websearch.Hosted", func(a []json.RawMessage) any {
		body := []byte(text(a[0]))
		return []any{websearch.Hosted(body), websearch.Query(body)}
	}, func(r *rand.Rand) []any { return []any{ptSearchBody(r)} })
	add("websearch.IsHostedTool", func(a []json.RawMessage) any { return websearch.IsHostedTool(arg[any](a[0])) },
		func(r *rand.Rand) []any { return []any{ptTool(r)} })
	add("websearch.Rewrite", func(a []json.RawMessage) any {
		out, err := websearch.Rewrite([]byte(text(a[0])), text(a[1]), arg[[]websearch.Result](a[2]), text(a[3]))
		if err != nil {
			return "error"
		}
		return string(out)
	}, func(r *rand.Rand) []any {
		return []any{ptSearchBody(r), ptText(r), ptResults(r), ptPick(r, "", "", "the key was refused")}
	})
	add("websearch.Search", func(a []json.RawMessage) any {
		name := text(a[0])
		server := ptServe(200, text(a[1]))
		defer server.Close()
		s, err := websearch.New(websearch.Config{Provider: name, Key: "k", BaseURL: server.URL, Count: arg[int](a[2])})
		if err != nil {
			return ptMap{"error": err.Error()}
		}
		found, err := s.Search(context.Background(), "q", 0)
		if err != nil {
			message := err.Error()
			if !strings.HasPrefix(message, "searxng found nothing") {
				message = "decode"
			}
			return ptMap{"error": message}
		}
		out := []any{}
		for _, f := range found {
			out = append(out, []any{f.Title, f.URL, f.Snippet, f.Age})
		}
		return out
	}, func(r *rand.Rand) []any {
		name := ptPick(r, "searxng", "searxng", "brave", "tavily", "serper", "exa")
		return []any{name, ptAnswer(r, name), ptPick(r, 0, 1, 2, 20, 21, -1)}
	})

	add("agsecret.FromScript", func(a []json.RawMessage) any { return agsecret.FromScript([]byte(text(a[0]))) },
		func(r *rand.Rand) []any { return []any{ptScript(r)} })
	add("agsecret.newestPackage", func(a []json.RawMessage) any { return agsecret.ParityNewestPackage([]byte(text(a[0]))) },
		func(r *rand.Rand) []any {
			return []any{ptJoin(r, 20, "Package: antigravity\n", "Package: other\n", "Version: 1.9.0-1\n", "Version: 1.23.2-1\n", "Version: 1.23\n", "Version: x\n", "Filename: a.deb\n", "Filename: b.deb\n", "Filename: \n", "\n", "\n", "Package:antigravity\n", "junk\n")}
		})
	add("agsecret.newer", func(a []json.RawMessage) any { return agsecret.ParityNewer(text(a[0]), text(a[1])) },
		func(r *rand.Rand) []any {
			version := func() string {
				return ptJoin(r, 5, "1", "2", "10", "0", ".", "-", "~rc", "é", "99999999999999999999")
			}
			return []any{version(), version()}
		})
	add("agsecret.FromDeb", func(a []json.RawMessage) any {
		raw, _ := hex.DecodeString(text(a[0]))
		secret, err := agsecret.FromDeb(bytes.NewReader(raw))
		if err != nil {
			message := err.Error()
			// The text after these is the one of each decoder.
			if strings.HasPrefix(message, "data.tar.xz:") {
				message = "data.tar.xz:"
			}
			// A cut archive gives one decoder a part of the script and the other nothing.
			if strings.HasPrefix(message, "read ") || strings.HasPrefix(message, "the package has no resources") {
				message = "no script read"
			}
			return ptMap{"error": message}
		}
		return secret
	}, func(r *rand.Rand) []any { return []any{hex.EncodeToString(ptPackage(r))} })

	add("servertools.Wants", func(a []json.RawMessage) any {
		body := []byte(text(a[0]))
		out, dropped := servertools.FillClientTools(body)
		return ptMap{"wants": servertools.Wants(body), "body": string(out), "dropped": strings.Join(dropped, "|")}
	}, func(r *rand.Rand) []any {
		tool := func() any {
			if ptChance(r, 8) {
				return ptScalar(r)
			}
			return ptObj(r, ptMap{"type": ptPick[any](r, "bash_20250124", "text_editor_20250124", "text_editor_20241022", "text_editor_20250728", "memory_20250818", "web_search_20250305", "web_fetch_20250910", "tool_search_tool_regex_1", "mcp_toolset", "advisor_1", "computer_1", "custom", "", nil),
				"name": ptPick(r, "bash", "web_search", "é", ""), "description": ptPick[any](r, "", "mine", nil, 1), "input_schema": ptPick[any](r, nil, nil, ptMap{}, ptMap{"type": "object"})})
		}
		body := ptMap{"n": json.Number("1.50")}
		if ptChance(r, 90) {
			body["tools"] = ptList(r, 4, tool)
		}
		if ptChance(r, 20) {
			body["mcp_servers"] = ptPick[any](r, []any{}, []any{1}, nil, "x")
		}
		return []any{ptBody(r, body)}
	})
	add("servertools.MessageSSE", func(a []json.RawMessage) any {
		return string(servertools.MessageSSE(arg[map[string]any](a[0])))
	}, func(r *rand.Rand) []any {
		block := func() any {
			if ptChance(r, 10) {
				return ptScalar(r)
			}
			return ptObj(r, ptMap{"type": ptPick(r, "text", "thinking", "tool_use", "server_tool_use", "mcp_tool_use", "mcp_tool_result", ""),
				"text": ptPick[any](r, "", ptText(r), 1), "thinking": ptPick(r, "", "hm"), "signature": ptPick(r, "", "s"), "id": "i",
				"input": ptPick[any](r, ptMap{}, ptMap{"a": ptText(r)}, nil, []any{}, "x", 0)})
		}
		usage := ptObj(r, ptMap{"input_tokens": 3, "output_tokens": ptPick[any](r, 9, 0, "x"), "server_tool_use": ptPick[any](r, ptMap{"a": 1}, nil), "service_tier": "s"})
		return []any{ptObj(r, ptMap{"id": "m", "model": "x", "stop_reason": ptPick[any](r, "end_turn", nil), "stop_sequence": nil,
			"usage": ptPick[any](r, usage, usage, nil), "content": ptPick[any](r, ptList(r, 4, block), ptList(r, 4, block), nil)})}
	})
	add("servertools.htmlToText", func(a []json.RawMessage) any {
		t, title := servertools.ParityHTMLToText(text(a[0]))
		return []any{t, title}
	}, func(r *rand.Rand) []any { return []any{ptPage(r)} })
	add("servertools.checkURL", func(a []json.RawMessage) any {
		return servertools.ParityCheckURL(text(a[0]), ptFetchConfig(a[1], a[2]))
	}, func(r *rand.Rand) []any { return []any{ptSimpleURL(r), ptDomains(r), ptDomains(r)} })
	add("servertools.publicIP", func(a []json.RawMessage) any { return servertools.ParityPublicIP(text(a[0])) },
		func(r *rand.Rand) []any {
			v4 := fmt.Sprintf("%d.%d.%d.%d", ptPick(r, 0, 8, 10, 100, 127, 169, 172, 192, 224, 239, 240, 255), ptPick(r, 0, 16, 31, 32, 63, 64, 127, 128, 168, 254), r.Intn(256), r.Intn(256))
			v6 := ptPick(r, "::", "::1", "fe80::1", "febf::1", "fec0::1", "fc00::1", "fd12::1", "ff02::1", "ff0e::1", "2606:4700::1111", "64:ff9b::7f00:1", "2002:7f00:1::", "::ffff:"+v4, "::"+v4)
			return []any{ptPick(r, v4, v4, v6)}
		})
	add("servertools.textual", func(a []json.RawMessage) any {
		media, _, _ := mime.ParseMediaType(text(a[0]))
		return []any{media, servertools.ParityTextual(media)}
	}, func(r *rand.Rand) []any { return []any{ptHeader(r)} })
	add("servertools.search", func(a []json.RawMessage) any {
		defs := arg[[]map[string]any](a[0])
		texts := []string{}
		for _, d := range defs {
			texts = append(texts, servertools.ParitySearchable(d))
		}
		hits, err := servertools.ParitySearch(defs, text(a[1]), arg[int](a[2]), arg[bool](a[3]))
		if err != nil {
			return ptMap{"error": strings.SplitN(err.Error(), ":", 2)[0]}
		}
		return ptMap{"texts": texts, "hits": strings.Join(hits, "|")}
	}, func(r *rand.Rand) []any {
		regex := ptChance(r, 50)
		query := ptDescription(r)
		if regex {
			query = ptPick(r, "weather", "EMAIL", "get_.*|send_", "ſ", "straße|STRASSE", "οδοσ", "\\bfile\\b", "^get", "(", "a{1001}", "(?=a)", ptPattern(r))
		}
		if ptChance(r, 3) {
			query = strings.Repeat("é", ptPick(r, 100, 101, 250, 251))
		}
		return []any{ptDefinitions(r), query, ptPick(r, 1, 2, 5), regex}
	})
	add("servertools.Plan", ptPlan, func(r *rand.Rand) []any {
		answers := []string{}
		for n := r.Intn(4); n >= 0; n-- {
			answers = append(answers, ptModelAnswer(r))
		}
		if ptChance(r, 2) {
			one := `{"content":[{"type":"tool_use","name":"web_fetch","input":{}}],"usage":{"input_tokens":1}}`
			for i := 0; i < 12; i++ {
				answers = append(answers, one)
			}
		}
		preface := []any{}
		if ptChance(r, 15) {
			preface = []any{ptMap{"type": "server_tool_use", "name": "web_search"}, ptMap{"type": "web_search_tool_result", "content": []any{ptMap{"url": "https://found.invalid/y"}}}}
		}
		return []any{ptBody(r, ptPlanBody(r)), answers, preface}
	})
}
