package httpapi

import (
	"io"
	"net/http"
	"net/http/httptest"
	"path/filepath"
	"strings"
	"testing"

	"github.com/louisphamdev/intact/internal/provider"
	"github.com/louisphamdev/intact/internal/store"
)

func TestProviderIdentityRemainsPinnedAfterFilters(t *testing.T) {
	var gotUA string
	up := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		gotUA = r.Header.Get("User-Agent")
		w.Header().Set("Content-Type", "text/event-stream")
		io.WriteString(w, "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_1\",\"status\":\"completed\",\"output\":[]}}\n\n")
	}))
	defer up.Close()

	s, err := store.Open(filepath.Join(t.TempDir(), "xingchi.db"))
	if err != nil {
		t.Fatal(err)
	}
	defer s.Close()
	defer provider.SetDeclared(nil)

	d := provider.Def{ID: "xingchi-test", Kind: provider.KindAPIKey, API: "responses", BaseURL: up.URL,
		ModelsURL: "none", Models: []string{"gpt-6.1-sol"}, Identity: map[string]string{"User-Agent": "Hermes Agent"}}
	if err := s.PutProviderDef(d); err != nil {
		t.Fatal(err)
	}
	provider.SetDeclared([]provider.Def{d})
	if _, err := s.CreateConnection("xingchi-test", "test", "test-credential"); err != nil {
		t.Fatal(err)
	}
	if _, err := s.SaveFilter(store.Filter{Provider: "*", Kind: "header", Pattern: "User-Agent", Enabled: true}); err != nil {
		t.Fatal(err)
	}

	h := New(s, map[string]string{"xingchi-test": up.URL})
	req := loopbackRequest("POST", "/v1/responses", strings.NewReader(`{"model":"xingchi-test/gpt-6.1-sol","input":"OK","stream":false}`))
	req.Header.Set("User-Agent", "client-supplied/1.0")
	rec := httptest.NewRecorder()
	h.ServeHTTP(rec, req)
	if rec.Code >= 400 {
		t.Fatalf("status=%d body=%s", rec.Code, rec.Body.String())
	}
	if gotUA != "Hermes Agent" {
		t.Fatalf("upstream User-Agent=%q, want pinned identity", gotUA)
	}
}

func TestProxyForwardsPathBodyAndAuthUnchanged(t *testing.T) {
	var gotPath, gotAuth, gotBody, gotQuery, gotCT string
	up := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		gotPath = r.URL.Path
		gotQuery = r.URL.RawQuery
		gotAuth = r.Header.Get("Authorization")
		gotCT = r.Header.Get("Content-Type")
		b, _ := io.ReadAll(r.Body)
		gotBody = string(b)
		w.Header().Set("Content-Type", "application/json")
		w.Write([]byte(`{"upstream":"said this"}`))
	}))
	defer up.Close()

	s, err := store.Open(filepath.Join(t.TempDir(), "t.db"))
	if err != nil {
		t.Fatal(err)
	}
	defer s.Close()
	_, err = s.CreateConnection("groq", "test", "gsk-abc")
	if err != nil {
		t.Fatal(err)
	}

	h := New(s, map[string]string{"groq": up.URL})
	// The provider prefix is the only byte range intact changes.
	body := `{"model":"llama-3.3-70b-versatile","messages":[]}`
	req := loopbackRequest("POST", "/v1/chat/completions?beta=1",
		strings.NewReader(`{"model":"groq/llama-3.3-70b-versatile","messages":[]}`))
	req.Header.Set("Content-Type", "application/json")
	rec := httptest.NewRecorder()
	h.ServeHTTP(rec, req)

	if rec.Code != http.StatusOK {
		t.Fatalf("status = %d, body = %s", rec.Code, rec.Body.String())
	}
	if gotPath != "/chat/completions" {
		t.Errorf("upstream path = %q, want /chat/completions", gotPath)
	}
	if gotQuery != "beta=1" {
		t.Errorf("query = %q, want beta=1: the query string must survive", gotQuery)
	}
	if gotBody != body {
		t.Errorf("body was altered:\n got %s\nwant %s", gotBody, body)
	}
	if gotCT != "application/json" {
		t.Errorf("Content-Type = %q, want it forwarded", gotCT)
	}
	if gotAuth != "Bearer gsk-abc" {
		t.Errorf("auth header = %q", gotAuth)
	}
	if rec.Body.String() != `{"upstream":"said this"}` {
		t.Errorf("response was altered: %s", rec.Body.String())
	}
}

// A caller must never be able to override the credential this proxy attaches.
func TestProxyReplacesAnyIncomingAuthorization(t *testing.T) {
	var gotAuth string
	var authCount int
	up := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		gotAuth = r.Header.Get("Authorization")
		authCount = len(r.Header.Values("Authorization"))
		w.WriteHeader(http.StatusOK)
	}))
	defer up.Close()

	s, _ := store.Open(filepath.Join(t.TempDir(), "t.db"))
	defer s.Close()
	s.CreateConnection("groq", "test", "gsk-real")

	h := New(s, map[string]string{"groq": up.URL})
	req := loopbackRequest("POST", "/v1/chat/completions", strings.NewReader(`{"model":"groq/m"}`))
	req.Header.Set("Authorization", "Bearer attacker-supplied")
	rec := httptest.NewRecorder()
	h.ServeHTTP(rec, req)

	if gotAuth != "Bearer gsk-real" {
		t.Errorf("auth = %q, want the stored credential to win", gotAuth)
	}
	if authCount != 1 {
		t.Errorf("Authorization appeared %d times, want exactly 1", authCount)
	}
}

// A streamed response must reach the caller as it arrives, not after the upstream
// has finished. Buffering would break every SSE client.
func TestProxyStreamsWithoutBuffering(t *testing.T) {
	release := make(chan struct{})
	up := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "text/event-stream")
		w.WriteHeader(http.StatusOK)
		w.(http.Flusher).Flush()
		io.WriteString(w, "data: first\n\n")
		w.(http.Flusher).Flush()
		<-release
		io.WriteString(w, "data: second\n\n")
	}))
	defer up.Close()

	s, _ := store.Open(filepath.Join(t.TempDir(), "t.db"))
	defer s.Close()
	s.CreateConnection("groq", "test", "gsk-abc")

	srv := httptest.NewServer(New(s, map[string]string{"groq": up.URL}))
	defer srv.Close()

	resp, err := http.Post(srv.URL+"/v1/stream", "application/json", strings.NewReader(`{"model":"groq/m"}`))
	if err != nil {
		t.Fatal(err)
	}
	defer resp.Body.Close()

	buf := make([]byte, len("data: first\n\n"))
	if _, err := io.ReadFull(resp.Body, buf); err != nil {
		close(release)
		t.Fatalf("first chunk did not arrive before the upstream finished: %v", err)
	}
	if string(buf) != "data: first\n\n" {
		close(release)
		t.Fatalf("first chunk = %q", buf)
	}
	close(release)
}

// A class A provider only works when the upstream believes it is talking to the
// genuine tool. Identity headers must therefore survive a caller that sends its
// own, and feature headers must not be overwritten when the caller did send one.
func TestProxyAppliesClassAIdentityAndDefaults(t *testing.T) {
	var gotUA, gotApp, gotVersion, gotBeta string
	up := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		gotUA = r.Header.Get("User-Agent")
		gotApp = r.Header.Get("X-App")
		gotVersion = r.Header.Get("Anthropic-Version")
		gotBeta = r.Header.Get("Anthropic-Beta")
		w.Write([]byte(`{}`))
	}))
	defer up.Close()

	s, err := store.Open(filepath.Join(t.TempDir(), "t.db"))
	if err != nil {
		t.Fatal(err)
	}
	defer s.Close()
	_, err = s.CreateConnection("claude", "test", "oauth-token")
	if err != nil {
		t.Fatal(err)
	}

	h := New(s, map[string]string{"claude": up.URL})
	req := loopbackRequest("POST", "/v1/messages", strings.NewReader(`{"model":"claude/m","max_tokens":1}`))
	// The caller sends its own identity and its own feature selection.
	req.Header.Set("User-Agent", "some-other-client/1.0")
	req.Header.Set("Anthropic-Beta", "caller-chose-this")
	rec := httptest.NewRecorder()
	h.ServeHTTP(rec, req)

	if rec.Code != http.StatusOK {
		t.Fatalf("status = %d, body = %s", rec.Code, rec.Body.String())
	}
	if gotUA != "claude-cli/2.1.330 (external, sdk-cli)" {
		t.Errorf("User-Agent = %q: identity must replace whatever the caller sent", gotUA)
	}
	if gotApp != "cli" {
		t.Errorf("X-App = %q, want cli", gotApp)
	}
	if gotVersion != "2023-06-01" {
		t.Errorf("Anthropic-Version = %q: a missing default must be filled", gotVersion)
	}
	if gotBeta != "caller-chose-this,claude-code-20250219,oauth-2025-04-20" {
		t.Errorf("Anthropic-Beta = %q: a default must not overwrite the caller's choice, and the credential's betas are added", gotBeta)
	}
}

func TestV1RejectsProviderWithNoAccount(t *testing.T) {
	s, _ := store.Open(filepath.Join(t.TempDir(), "t.db"))
	defer s.Close()
	h := New(s, nil)
	req := loopbackRequest("POST", "/v1/chat/completions", strings.NewReader(`{"model":"claude/m","max_tokens":1}`))
	rec := httptest.NewRecorder()
	h.ServeHTTP(rec, req)
	if rec.Code != http.StatusNotFound {
		t.Errorf("status = %d, want 404", rec.Code)
	}
	if strings.Contains(rec.Body.String(), "secret") {
		t.Error("the error body mentions the credential")
	}
}

// A stored connection of a provider this build does not know is never called.
func TestV1RefusesUnwiredProvider(t *testing.T) {
	s, _ := store.Open(filepath.Join(t.TempDir(), "t.db"))
	defer s.Close()
	s.CreateConnection("somegateway", "imported", "token")

	h := New(s, nil)
	req := loopbackRequest("POST", "/v1/chat/completions", strings.NewReader(`{"model":"somegateway/m"}`))
	rec := httptest.NewRecorder()
	h.ServeHTTP(rec, req)
	if rec.Code != http.StatusNotFound {
		t.Errorf("status = %d, want 404 for a provider this build cannot serve", rec.Code)
	}
}

// Passthrough is not a POST-only idea. A provider exposes GET endpoints too
// (model listings, quota), and a proxy that refuses them is not transparent.
func TestModelsListsEveryProviderWithItsPrefix(t *testing.T) {
	up := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.Method != "GET" || r.URL.Path != "/models" {
			t.Errorf("upstream got %s %s, want GET /models", r.Method, r.URL.Path)
		}
		w.Write([]byte(`{"data":[{"id":"llama"},{"id":"qwen"}]}`))
	}))
	defer up.Close()

	s, _ := store.Open(filepath.Join(t.TempDir(), "t.db"))
	defer s.Close()
	s.CreateConnection("groq", "a", "k")
	s.CreateConnection("nvidia", "b", "k")
	h := New(s, map[string]string{"groq": up.URL, "nvidia": up.URL})

	rec := httptest.NewRecorder()
	h.ServeHTTP(rec, loopbackRequest("GET", "/v1/models", nil))
	body := rec.Body.String()
	for _, want := range []string{`"groq/llama"`, `"groq/qwen"`, `"nvidia/llama"`} {
		if !strings.Contains(body, want) {
			t.Errorf("models = %s, missing %s", body, want)
		}
	}
}
