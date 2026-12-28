package httpapi

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"path/filepath"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/louisphamdev/intact/internal/store"
)

// fakeJev answers the review question with the cause and confidence the test
// sets per path, and records the states it was sent.
func fakeJev(verdicts map[string][2]any) (*httptest.Server, func() []map[string]any) {
	var mu sync.Mutex
	var states []map[string]any
	up := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		var b struct{ State string }
		json.NewDecoder(r.Body).Decode(&b)
		var st map[string]any
		json.Unmarshal([]byte(b.State), &st)
		mu.Lock()
		states = append(states, st)
		mu.Unlock()
		v := verdicts[st["path"].(string)]
		json.NewEncoder(w).Encode(map[string]any{"answers": map[string]any{
			"cause": map[string]any{"type": "choice", "choice": v[0], "confidence": v[1], "probabilities": map[string]float64{}}}})
	}))
	return up, func() []map[string]any { mu.Lock(); defer mu.Unlock(); return states }
}

func TestDriftReviewAcksOnlyConfidentBenignChanges(t *testing.T) {
	up, states := fakeJev(map[string][2]any{
		"stream":                    {CauseNewClient, 0.9},
		"choices[].delta":           {CauseProviderChange, 0.8},
		"tools":                     {CauseNewClient, 0.4},
		"messages[].tool_calls":     {CauseNewClient, 0.9},
		"response.parts[].args.{*}": {CauseDataNoise, 0.7},
	})
	defer up.Close()
	s, _ := store.Open(filepath.Join(t.TempDir(), "t.db"))
	defer s.Close()
	s.CreateConnection("typesafe", "jev", "k")
	a, h := newServer(s, map[string]string{"typesafe": up.URL}, nil)
	add := func(prov, dir, path, kind, client string) {
		s.AddShapeChange(store.ShapeChange{Direction: dir, Provider: prov, Endpoint: "chat/completions", Path: path, Kind: kind, Client: client})
	}
	add("codex", "request", "stream", "added", "hermes")
	add("codex", "response", "choices[].delta", "added", "")
	add("codex", "request", "tools", "added", "hermes")
	add("github", "request", "messages[].tool_calls", "added", "hermes")
	add("codex", "response", "response.parts[].args.{*}", "added", "")
	// github answered with an error after its change: no automatic ack.
	s.AddUpstreamError(store.UpstreamError{Provider: "github", Status: 400, Class: ClassRejected, QuotaLeft: -1})
	n, err := a.reviewPending(context.Background())
	if err != nil || n != 5 {
		t.Fatalf("reviewed %d, %v", n, err)
	}
	list, _ := s.ListShapeChanges(store.ShapeChangeFilter{})
	got := map[string]string{}
	for _, c := range list {
		state := "kept"
		if c.Acked && c.AutoAcked {
			state = "acked"
		}
		got[c.Path] = c.Verdict + " " + state
	}
	want := map[string]string{
		"stream":                    CauseNewClient + " acked",
		"choices[].delta":           CauseProviderChange + " kept",
		"tools":                     CauseNewClient + " kept",
		"messages[].tool_calls":     CauseNewClient + " kept",
		"response.parts[].args.{*}": CauseDataNoise + " acked",
	}
	for p, w := range want {
		if got[p] != w {
			t.Errorf("%s: %q, want %q", p, got[p], w)
		}
	}
	// The facts intact sends.
	for _, st := range states() {
		f := st["facts"].(map[string]any)
		switch st["path"] {
		case "response.parts[].args.{*}":
			if f["inside_tool_call_arguments"] != true {
				t.Errorf("args facts = %v", f)
			}
		case "choices[].delta":
			if f["streamed_answer"] != true || f["a_client_started_streaming_or_tools_this_hour"] != true {
				t.Errorf("delta facts = %v", f)
			}
		case "messages[].tool_calls":
			if f["failed_answers_since"].(float64) != 1 || f["client"] != "hermes" {
				t.Errorf("github facts = %v", f)
			}
		}
	}
	// Nothing left to judge; switched off, nothing is judged.
	if n, _ := a.reviewPending(context.Background()); n != 0 {
		t.Errorf("judged again: %d", n)
	}
	rec := httptest.NewRecorder()
	h.ServeHTTP(rec, loopbackRequest("POST", "/drift/review", strings.NewReader(`{"enabled":false}`)))
	add("codex", "request", "stream_options", "added", "hermes")
	if n, _ := a.reviewPending(context.Background()); n != 0 {
		t.Errorf("judged while off: %d", n)
	}
}

func TestDriftLearnsClientsApartAndSkipsArguments(t *testing.T) {
	var body string
	up := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		b, _ := io.ReadAll(r.Body)
		body = string(b)
		w.Header().Set("Content-Type", "application/json")
		w.Write([]byte(`{"choices":[{"message":{"content":"x","tool_calls":[{"function":{"name":"f","arguments":"{}"}}]}}],"meta":{"args":{"deep":{"x":1}}}}`))
	}))
	defer up.Close()
	_ = body
	s, _ := store.Open(filepath.Join(t.TempDir(), "t.db"))
	defer s.Close()
	s.CreateConnection("github", "g", "k")
	kA, _ := s.CreateAPIKey("alpha", nil)
	kB, _ := s.CreateAPIKey("beta", nil)
	fa, _ := s.RevealAPIKey(kA.ID)
	fb, _ := s.RevealAPIKey(kB.ID)
	a, h := newServer(s, map[string]string{"github": up.URL}, nil)
	call := func(key, b string) {
		req := loopbackRequest("POST", "/v1/chat/completions", strings.NewReader(b))
		req.Header.Set("Authorization", "Bearer "+key)
		h.ServeHTTP(httptest.NewRecorder(), req)
	}
	// alpha always sends max_tokens, beta never: learned apart, neither is a change.
	for i := 0; i < 30; i++ {
		call(fa, `{"model":"github/gpt-4.1","max_tokens":5,"messages":[]}`)
		call(fb, `{"model":"github/gpt-4.1","messages":[]}`)
	}
	// Let the background observer finish.
	for i := 0; i < 50; i++ {
		a.drift.Drain()
		sleepMs(20)
	}
	list, _ := s.ListShapeChanges(store.ShapeChangeFilter{})
	for _, c := range list {
		if c.Direction == "request" {
			t.Errorf("request change from mixed clients: %+v", c)
		}
	}
	fields := a.drift.Fields("request", "github", "")
	keys := map[string]bool{}
	for _, f := range fields {
		keys[f.Key] = true
		if strings.Contains(f.Path, "deep") {
			t.Errorf("learned inside arguments: %s", f.Path)
		}
	}
	if !keys["request|github|chat/completions@alpha|"] || !keys["request|github|chat/completions@beta|"] {
		t.Errorf("keys = %v", keys)
	}
	for _, f := range a.drift.Fields("response", "github", "") {
		if strings.Contains(f.Path, "deep") || strings.Contains(f.Path, ".x") {
			t.Errorf("learned inside args: %s", f.Path)
		}
	}
}

func TestDriftResolverSettlesEverything(t *testing.T) {
	jev, _ := fakeJev(map[string][2]any{
		"usage.cached":    {CauseOptionalFlap, 0.4},
		"choices[].x_new": {CauseProviderChange, 0.9},
		"anti_cheat":      {CauseNewClient, 0.8},
		"tools":           {CauseNewClient, 0.3},
		"stream":          {CauseNewClient, 0.95},
	})
	defer jev.Close()
	// The resolver: a chat model that answers per path.
	actions := map[string]string{
		"usage.cached":    `{"cause":"optional_field_flap","action":"acknowledge","reason":"optional usage field"}`,
		"choices[].x_new": `{"cause":"provider_format_change","action":"acknowledge","reason":"a new answer field; passed through"}`,
		"anti_cheat":      `{"cause":"new_client_usage","action":"blacklist","reason":"the provider rejects it"}`,
		"tools":           `{"cause":"new_client_usage","action":"blacklist","reason":"try stripping"}`,
		"stream":          `{"cause":"new_client_usage","action":"acknowledge","reason":"streaming client"}`,
	}
	var asked []string
	chat := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		var b struct {
			Messages []struct{ Content string }
		}
		json.NewDecoder(r.Body).Decode(&b)
		var st map[string]any
		json.Unmarshal([]byte(b.Messages[1].Content), &st)
		p := st["path"].(string)
		asked = append(asked, p)
		ans, _ := json.Marshal("Here you go:\n" + actions[p])
		w.Write([]byte(`{"choices":[{"message":{"content":` + string(ans) + `}}]}`))
	}))
	defer chat.Close()
	s, _ := store.Open(filepath.Join(t.TempDir(), "t.db"))
	defer s.Close()
	s.CreateConnection("typesafe", "jev", "k")
	s.CreateConnection("groq", "g", "k")
	a, h := newServer(s, map[string]string{"typesafe": jev.URL, "groq": chat.URL}, nil)
	post := func(body string) *httptest.ResponseRecorder {
		rec := httptest.NewRecorder()
		h.ServeHTTP(rec, loopbackRequest("POST", "/drift/review", strings.NewReader(body)))
		return rec
	}
	// Config is checked.
	for body, want := range map[string]string{
		`{"decisionModel":"groq/llama"}`:          "decisionModel",
		`{"resolverModel":"typesafe/jev-latest"}`: "resolverModel",
		`{"decisionModel":"","enabled":true}`:     "",
		`{"ackConfidence":0.2}`:                   "ackConfidence",
	} {
		rec := post(body)
		if want != "" && (rec.Code != 400 || !strings.Contains(rec.Body.String(), want)) {
			t.Errorf("%s -> %d %s", body, rec.Code, rec.Body.String())
		}
		if want == "" && strings.Contains(rec.Body.String(), `"enabled":true`) {
			t.Errorf("on without a decision model: %s", rec.Body.String())
		}
	}
	if rec := post(`{"enabled":true,"decisionModel":"typesafe/jev-latest","resolverModel":"groq/llama-3.3-70b"}`); rec.Code != 200 {
		t.Fatalf("config: %s", rec.Body.String())
	}
	add := func(dir, path, kind string) {
		s.AddShapeChange(store.ShapeChange{Direction: dir, Provider: "codex", Endpoint: "chat/completions", Path: path, Kind: kind, Client: "hermes"})
	}
	add("response", "usage.cached", "returned")
	add("response", "choices[].x_new", "added")
	add("request", "anti_cheat", "added")
	add("request", "tools", "added")
	add("request", "stream", "added")
	// a refusal since that names the field: the evidence a blacklist needs
	s.AddUpstreamError(store.UpstreamError{Provider: "codex", Status: 400, Class: ClassRejected, QuotaLeft: -1,
		Message: "anti_cheat: Extra inputs are not permitted",
		At:      time.Now().Add(10 * time.Second).UTC().Format(time.RFC3339)})
	n, err := a.reviewPending(context.Background())
	if err != nil || n != 5 {
		t.Fatalf("judged %d, %v", n, err)
	}
	list, _ := s.ListShapeChanges(store.ShapeChangeFilter{})
	for _, c := range list {
		if !c.Acked {
			t.Errorf("left open: %+v", c)
		}
		// Answers failed since, so even Jev's sure verdict on stream goes to
		// the resolver.
		if c.VerdictBy != "groq/llama-3.3-70b" || !c.Resolved {
			t.Errorf("%s not resolved: %+v", c.Path, c)
		}
		if c.Path == "tools" && !strings.Contains(c.VerdictNote, "not blacklisted: the request needs tools") {
			t.Errorf("tools note = %q", c.VerdictNote)
		}
		if c.Path == "anti_cheat" && !strings.Contains(c.VerdictNote, "blacklisted anti_cheat") {
			t.Errorf("anti_cheat note = %q", c.VerdictNote)
		}
	}
	filters, _ := s.ListFilters()
	var got []string
	for _, f := range filters {
		if strings.HasPrefix(f.Note, "drift review") {
			got = append(got, f.Provider+":"+f.Pattern)
		}
	}
	if strings.Join(got, ",") != "codex:anti_cheat" {
		t.Errorf("filters = %v", got)
	}
	if len(asked) != 5 {
		t.Errorf("resolver asked %v", asked)
	}
}

func TestDriftReviewWaitsForOwnerOnKeyTraffic(t *testing.T) {
	jev, _ := fakeJev(map[string][2]any{
		"injected_field": {CauseNewClient, 0.4},
	})
	defer jev.Close()

	chat := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		ans, _ := json.Marshal("Here you go:\n" + `{"cause":"new_client_usage","action":"blacklist","reason":"try stripping"}`)
		w.Write([]byte(`{"choices":[{"message":{"content":` + string(ans) + `}}]}`))
	}))
	defer chat.Close()

	s, _ := store.Open(filepath.Join(t.TempDir(), "t.db"))
	defer s.Close()
	s.CreateConnection("typesafe", "jev", "k")
	s.CreateConnection("groq", "g", "k")
	a, h := newServer(s, map[string]string{"typesafe": jev.URL, "groq": chat.URL}, nil)

	post := func(body string) *httptest.ResponseRecorder {
		rec := httptest.NewRecorder()
		h.ServeHTTP(rec, loopbackRequest("POST", "/drift/review", strings.NewReader(body)))
		return rec
	}
	if rec := post(`{"enabled":true,"decisionModel":"typesafe/jev-latest","resolverModel":"groq/llama-3.3-70b"}`); rec.Code != 200 {
		t.Fatalf("config: %s", rec.Body.String())
	}

	k, err := s.CreateAPIKey("dashboard-key", nil)
	if err != nil {
		t.Fatalf("create key: %v", err)
	}

	s.AddShapeChange(store.ShapeChange{
		Direction:   "request",
		Provider:    "groq",
		Endpoint:    "chat/completions",
		Path:        "injected_field",
		Kind:        "added",
		Client:      "dashboard-key",
		ClientKeyID: k.ID,
	})
	s.AddUpstreamError(store.UpstreamError{
		Provider:  "groq",
		Status:    400,
		Class:     ClassRejected,
		QuotaLeft: -1,
		At:        time.Now().Add(10 * time.Second).UTC().Format(time.RFC3339),
	})

	n, err := a.reviewPending(context.Background())
	if err != nil || n != 1 {
		t.Fatalf("judged %d, %v", n, err)
	}

	filters, _ := s.ListFilters()
	var got []string
	for _, f := range filters {
		if strings.HasPrefix(f.Note, "drift review") {
			got = append(got, f.Provider+":"+f.Pattern)
		}
	}
	if len(got) != 0 {
		t.Fatalf("filters = %v, want none: key-caused change must not auto-blacklist", got)
	}

	list, _ := s.ListShapeChanges(store.ShapeChangeFilter{})
	if len(list) != 1 {
		t.Fatalf("expected 1 shape change, got %d", len(list))
	}
	if !strings.Contains(list[0].VerdictNote, "owner must approve") {
		t.Errorf("verdict note = %q, want it to say owner must approve", list[0].VerdictNote)
	}
}

func TestDriftReviewWithoutResolverKeepsTheUnsure(t *testing.T) {
	jev, _ := fakeJev(map[string][2]any{"x": {CauseNewClient, 0.3}})
	defer jev.Close()
	s, _ := store.Open(filepath.Join(t.TempDir(), "t.db"))
	defer s.Close()
	s.CreateConnection("typesafe", "jev", "k")
	a, _ := newServer(s, map[string]string{"typesafe": jev.URL}, nil)
	s.AddShapeChange(store.ShapeChange{Direction: "request", Provider: "codex", Endpoint: "e", Path: "x", Kind: "added"})
	a.reviewPending(context.Background())
	list, _ := s.ListShapeChanges(store.ShapeChangeFilter{})
	if list[0].Acked || !strings.Contains(list[0].VerdictNote, "no resolver is set") {
		t.Errorf("change = %+v", list[0])
	}
}

// Most request drift sits under messages, tools, input or contents, so the
// blacklist works on the whole path. What the request needs stays.
func TestAutoBlacklistTakesNestedFieldsAndRefusesEssentialOnes(t *testing.T) {
	s, _ := store.Open(filepath.Join(t.TempDir(), "t.db"))
	defer s.Close()
	a, _ := newServer(s, nil, nil)
	facts := map[string]any{"failed_answers_since": 1}
	s.AddUpstreamError(store.UpstreamError{Provider: "codex", Status: 400, Class: ClassRejected,
		Message: "messages.1.content.0.cache_control: Extra inputs are not permitted; tools.0.input_schema.properties.q.encrypted: unknown keyword"})
	run := func(path string) string {
		return a.autoBlacklist(store.ShapeChange{Direction: "request", Kind: "added", Provider: "codex",
			Endpoint: "chat/completions", Path: path}, facts)
	}
	for path, want := range map[string]string{
		"messages[].content[].cache_control":            "messages.*.content.*.cache_control",
		"tools[].input_schema.properties.{*}.encrypted": "tools.*.input_schema.properties.*.encrypted",
	} {
		if note := run(path); !strings.Contains(note, "blacklisted "+want) {
			t.Errorf("%s: note = %q, want the filter %s", path, note, want)
		}
		if got := reviewFilters(t, s); !contains(got, "codex:field:"+want) {
			t.Errorf("%s: filters = %v, want %s", path, got, want)
		}
	}
	before := len(reviewFilters(t, s))
	for _, path := range []string{"messages", "tools", "messages[]", "messages[].content", "messages[].role",
		"input[].content", "contents[].parts", "tools[].name", "tools[].function"} {
		if note := run(path); !strings.Contains(note, "not blacklisted: the request needs") {
			t.Errorf("%s: note = %q, want it refused", path, note)
		}
		if got := reviewFilters(t, s); len(got) != before {
			t.Errorf("%s: filters = %v, want none added", path, got)
		}
	}
	// The same change judged twice must not file the rule twice.
	run("messages[].content[].cache_control")
	n := 0
	for _, f := range reviewFilters(t, s) {
		if f == "codex:field:messages.*.content.*.cache_control" {
			n++
		}
	}
	if n != 1 {
		t.Errorf("the same rule is stored %d times, want 1", n)
	}
}

// Two passes over the same changes would pay every model call twice.
func TestDriftReviewRunsOneAtATime(t *testing.T) {
	release := make(chan struct{})
	var mu sync.Mutex
	calls := 0
	jev := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		mu.Lock()
		calls++
		first := calls == 1
		mu.Unlock()
		if first {
			<-release
		}
		json.NewEncoder(w).Encode(map[string]any{"answers": map[string]any{
			"cause": map[string]any{"type": "choice", "choice": CauseDataNoise, "confidence": 0.9, "probabilities": map[string]float64{}}}})
	}))
	defer jev.Close()
	alerts := alertsServer(t)
	s, _ := store.Open(filepath.Join(t.TempDir(), "t.db"))
	defer s.Close()
	s.CreateConnection("typesafe", "jev", "k")
	a, h := newServer(s, map[string]string{"typesafe": jev.URL}, nil)
	for _, p := range []string{"a_new", "b_new", "c_new"} {
		s.AddShapeChange(store.ShapeChange{Direction: "request", Provider: "codex", Endpoint: "chat/completions", Path: p, Kind: "added"})
	}
	s.SetSetting(reviewConfigKey, `{"enabled":true,"decisionModel":"typesafe/jev-latest","ackConfidence":0.6}`)
	done := make(chan error, 1)
	go func() { _, err := a.reviewPending(context.Background()); done <- err }()
	waitUntil(t, "the first decision call", func() bool { mu.Lock(); defer mu.Unlock(); return calls == 1 })
	if _, err := a.reviewPending(context.Background()); !errors.Is(err, errReviewRunning) {
		t.Errorf("second pass err = %v, want %v", err, errReviewRunning)
	}
	rec := httptest.NewRecorder()
	h.ServeHTTP(rec, loopbackRequest("POST", "/drift/review", strings.NewReader(`{"run":true}`)))
	if rec.Code != http.StatusConflict {
		t.Errorf("POST run while running = %d %s, want 409", rec.Code, rec.Body.String())
	}
	// The loop must not read a busy pass as a model failure.
	a.reviewOnce()
	a.review.mu.Lock()
	paused, lastErr := a.review.pauseTill, a.review.lastError
	a.review.mu.Unlock()
	close(release)
	if err := <-done; err != nil {
		t.Fatalf("first pass: %v", err)
	}
	if !paused.IsZero() || lastErr != "" {
		t.Errorf("pauseTill = %v lastError = %q, want the busy pass ignored", paused, lastErr)
	}
	for _, m := range alerts() {
		if strings.Contains(m, "paused") {
			t.Errorf("a busy pass alerted: %q", m)
		}
	}
	mu.Lock()
	got := calls
	mu.Unlock()
	if got != 3 {
		t.Errorf("decision calls = %d, want one per pending change (3)", got)
	}
}

// A field is blacklisted only on a refusal that names it: 429s and refusals
// about other things say nothing against a new field.
func TestAutoBlacklistNeedsARefusalNamingTheField(t *testing.T) {
	s, _ := store.Open(filepath.Join(t.TempDir(), "t.db"))
	defer s.Close()
	a, _ := newServer(s, nil, nil)
	s.AddUpstreamError(store.UpstreamError{Provider: "claude", Status: 429, Class: ClassFake429, Message: "Rate limited"})
	s.AddUpstreamError(store.UpstreamError{Provider: "claude", Status: 400, Class: ClassRejected,
		Message: "messages.2: user messages must have non-empty content"})
	s.AddUpstreamError(store.UpstreamError{Provider: "claude", Status: 400, Class: ClassRejected,
		Message: "max_uses_extra: Extra inputs are not permitted"})
	facts := map[string]any{"failed_answers_since": 3}
	run := func(path string) string {
		return a.autoBlacklist(store.ShapeChange{Direction: "request", Kind: "added", Provider: "claude",
			Endpoint: "messages", Path: path}, facts)
	}
	for _, path := range []string{"output_config", "tools[].max_uses", "messages[].content[].cache_control"} {
		if note := run(path); !strings.Contains(note, "not blacklisted: no refusal names") {
			t.Errorf("%s: note = %q, want it refused for lack of a naming refusal", path, note)
		}
	}
	if got := reviewFilters(t, s); len(got) != 0 {
		t.Errorf("filters = %v, want none", got)
	}
	s.AddUpstreamError(store.UpstreamError{Provider: "claude", Status: 400, Class: ClassRejected,
		Message: "output_config: Extra inputs are not permitted"})
	if note := run("output_config"); !strings.Contains(note, "blacklisted output_config") {
		t.Errorf("output_config named by a refusal: note = %q", note)
	}
}

// The tool does what POST /drift/review does: a run that worked ends the pause
// an earlier failure set, a run that failed does not.
func TestMCPDriftReviewThatWorksEndsThePause(t *testing.T) {
	s, _ := store.Open(filepath.Join(t.TempDir(), "t.db"))
	defer s.Close()
	a, h := newServer(s, nil, nil)
	a.review.pauseTill, a.review.lastError = time.Now().Add(time.Hour), "no credit"
	for _, failed := range []bool{true, false} {
		s.SetSetting(reviewConfigKey, fmt.Sprintf(`{"enabled":%v,"decisionModel":"typesafe/jev-latest","ackConfidence":0.6}`, failed))
		text, isErr := toolText(t, rpc(t, h, "", `{"id":1,"method":"tools/call","params":{"name":"drift_review","arguments":{"run":true}}}`))
		if paused := !a.review.pauseTill.IsZero(); isErr != failed || paused != failed {
			t.Errorf("failed = %v: error = %v, paused = %v (%s)", failed, isErr, paused, text)
		}
		if !failed && !(strings.Contains(text, `"judged": 0`) && strings.Contains(text, `"lastError": ""`)) {
			t.Errorf("answer = %s", text)
		}
	}
}
