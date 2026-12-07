package httpapi

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"io"
	"log"
	"net/http"
	"slices"
	"sort"
	"strconv"
	"strings"
	"sync"
	"time"

	"github.com/louisphamdev/intact/internal/contract"
	"github.com/louisphamdev/intact/internal/drift"
	"github.com/louisphamdev/intact/internal/filter"
	"github.com/louisphamdev/intact/internal/provider"
	"github.com/louisphamdev/intact/internal/servertools"
	"github.com/louisphamdev/intact/internal/store"
	"github.com/louisphamdev/intact/internal/translate"
	"github.com/louisphamdev/intact/internal/upstream"
	"github.com/louisphamdev/intact/internal/websearch"
)

// intact has one base URL, /v1. The caller names a model and intact finds the
// accounts that serve it:
//
//   - "groq/llama-3.3-70b-versatile" names the provider. intact strips the
//     prefix from the body's model and uses that provider's active accounts.
//   - "groq-lite/llama-3.3-70b-versatile" names the provider's profile "lite",
//     a named group of its accounts: only the profile's members serve it.
//   - "llama-3.3-70b-versatile" names only the model. intact looks it up in the
//     model list of every provider and pools the accounts of all that list it.
//
// The pool is rotated per model so load spreads, and a busy account fails over
// to the next one. The rest of the path goes to the provider as sent, so
// /v1/chat/completions reaches <base>/chat/completions and /v1/messages reaches
// Anthropic's /messages.

// Model lists are cached so resolving a bare model does not cost an upstream
// call per request. A failed fetch is retried sooner than a good one expires.
const (
	catalogTTL     = 10 * time.Minute
	catalogFailTTL = time.Minute
)

// catalogFetchTimeout bounds one list fetch. The fetch outlives the caller that
// started it, so it carries its own bound.
var catalogFetchTimeout = upstream.NewLimit(2 * time.Minute)

// maxV1Body caps a /v1 request body, which is read whole before it is routed.
const maxV1Body = 64 << 20

// sseCommentWait bounds how long firstSSEEvent holds comment frames back from the caller while it
// waits for the first event.
var sseCommentWait = upstream.NewLimit(10 * time.Second)

type catalogEntry struct {
	ids []string
	ok  bool
	at  time.Time
	// groups holds the models folded from level variants (Antigravity).
	groups map[string]variantSet
	// raw is the provider's last list answer, as it came.
	raw []byte
	// info is what that answer says of each model's thinking.
	info map[string]ModelInfo
}

type catalog struct {
	mu sync.Mutex
	m  map[string]catalogEntry
	// inflight holds the fetch running for a provider, so concurrent misses
	// share one upstream list call.
	inflight map[string]*catalogFetch
}

// catalogFetch is one running list fetch. A waiter reads ids after done closes.
type catalogFetch struct {
	done chan struct{}
	ids  []string
}

// callerModelKey carries the model id the caller sent, before the provider
// prefix is removed, so a translated answer can name it back.
type callerModelKey struct{}

// v1 forwards a request to the accounts that serve the model named in its body.
func (a *api) v1(w http.ResponseWriter, r *http.Request) {
	body, err := io.ReadAll(http.MaxBytesReader(w, r.Body, maxV1Body))
	r.Body.Close()
	if tooBig := (*http.MaxBytesError)(nil); errors.As(err, &tooBig) {
		writeError(w, http.StatusRequestEntityTooLarge, "request body is over the "+strconv.Itoa(maxV1Body>>20)+" MiB limit")
		return
	}
	if err != nil {
		writeError(w, http.StatusBadRequest, "cannot read body")
		return
	}
	// Only the first "model" is read here, while the provider may read the
	// last one, so the id intact checks would not be the id that runs.
	if topLevelCount(body, "model") > 1 {
		writeError(w, http.StatusBadRequest, "the request names \"model\" more than once")
		return
	}
	original := body
	if cp := r.PathValue("path"); cp == "chat/completions" || cp == "v1/chat/completions" {
		// Keep the dedupe rule (reasoning dropped when reasoning_content is
		// present) and additionally strip reasoning_content itself: strict serde
		// upstreams (Mistral) 422 the whole request when an assistant message
		// carries it.
		body = translate.WithoutDuplicateReasoning(body)
		body = translate.WithoutReasoningContent(body)
	}
	if clientShape(r.PathValue("path")) == translate.Responses {
		body, err = translate.ExpandGatewayCompactions(body, true)
		if err != nil {
			writeError(w, http.StatusBadRequest, err.Error())
			return
		}
		// A call with no output is refused upstream and the refusal wedges the thread.
		if healed, ok := translate.HealResponsesCallOutputs(body); ok {
			log.Printf("responses: a call had no output; a stand-in was added")
			body = healed
		}
	}
	model, ok := bodyModel(body)
	if !ok || model == "" {
		switch {
		case clientShape(r.PathValue("path")) != "" && r.Method != http.MethodPost:
			w.Header().Set("Allow", http.MethodPost)
			writeError(w, http.StatusMethodNotAllowed, "Method "+r.Method+" is not allowed on "+r.URL.Path+"; use POST")
		case len(bytes.TrimSpace(body)) == 0 && r.Method != http.MethodPost:
			writeError(w, http.StatusNotFound, "Unknown request URL: "+r.Method+" "+r.URL.Path)
		default:
			writeAPIError(w, http.StatusBadRequest, "", "model", "the request names no model; send \"model\": \"<provider>/<model>\" or a model id")
		}
		return
	}
	if r.PathValue("path") == "messages" {
		if msg := checkMaxTokens(body); msg != "" {
			writeAPIError(w, http.StatusBadRequest, "", "max_tokens", msg)
			return
		}
	}
	prov, upstreamModel := a.splitModel(model)
	// A profile prefix ("<provider>-<profile>/<model>") is what splitModel
	// leaves: the prefix is not a provider, but a profile of one is.
	var prof *store.Profile
	if prov == "" {
		if p, ok := a.routeProfile(model); ok {
			prov = p.Provider
			upstreamModel = model[strings.IndexByte(model, '/')+1:]
			prof = &p
		}
	}
	// A profile with a model list of its own serves only that list: the call
	// names a model the group does not have, so no account of it is tried.
	if prof != nil && !profileServes(*prof, upstreamModel) {
		writeAPIError(w, http.StatusNotFound, "model_not_found", "model",
			"profile "+prov+"-"+prof.Name+" does not serve "+upstreamModel)
		return
	}
	caller := principalOf(r)
	if !caller.allowsModel(prov, upstreamModel, model) {
		writeError(w, http.StatusForbidden, "model is not permitted for this api key")
		return
	}

	traceHeader := r.Header.Get("X-Intact-Trace")
	r.Header.Del("X-Intact-Trace")

	p := principalOf(r)
	var cap *contract.Capture
	if p.name != "intact-review" && a.contractMgr != nil && (p.admin || p.keyID != "") {
		isTrusted := a.isCallerTrusted(p)
		if traceHeader != "" {
			if contract.IsValidTraceID(traceHeader) && contract.IsValidModelID(model) {
				if c, ok := a.contractMgr.ClaimTraced(traceHeader, p.keyID, isTrusted, model, prov, r.PathValue("path")); ok {
					cap = c
					cap.WriteReq(original)
				}
			}
		} else if isTrusted {
			userAgent := r.Header.Get("User-Agent")
			if c, ok := a.contractMgr.ClaimGolden(p.keyID, isTrusted, prov, userAgent, r.PathValue("path")); ok {
				cap = c
				cap.WriteReq(original)
			}
		}
	}
	if cap != nil {
		defer func() {
			if rec := recover(); rec != nil {
				cap.ReleaseOnPanic()
				panic(rec)
			}
		}()
	}

	var targets []store.Connection
	if prov != "" {
		// Check the off switch against the model and its variant base. Using
		// splitVariant (not the catalog) means a variant of a switched-off base
		// is still refused on a cold cache, with no model-list fetch per request.
		off := a.store.InactiveModels(prov)
		vbase, _ := splitVariant(upstreamModel)
		if (off[upstreamModel] || off[vbase]) && r.Context().Value(modelTestKey{}) == nil {
			if cap != nil {
				cap.ReleaseOnAbort()
			}
			writeError(w, http.StatusForbidden, "this model is switched off in intact")
			return
		}
		if prof != nil {
			targets = a.profileMembers(*prof)
		} else {
			targets = a.activeConnections(prov)
		}
		if upstreamModel != model {
			if body, ok = setModel(body, upstreamModel); !ok {
				if cap != nil {
					cap.ReleaseOnAbort()
				}
				writeError(w, http.StatusBadRequest, "cannot rewrite the model")
				return
			}
		}
	} else {
		for _, p := range a.providersServing(r.Context(), model) {
			if caller.allowsProviderModel(p, model) {
				targets = append(targets, a.activeConnections(p)...)
			}
		}
	}
	// A test pinned to one account reaches that account alone, switched on or not.
	if run, _ := r.Context().Value(modelTestKey{}).(*testRun); run != nil && run.pin != "" {
		targets = nil
		if list, err := a.store.ListConnections(); err == nil {
			for _, c := range list {
				if c.ID == run.pin && (prov == "" || c.Provider == prov) {
					targets = []store.Connection{c}
				}
			}
		}
	}
	if len(targets) == 0 {
		if cap != nil {
			cap.ReleaseOnAbort()
		}
		writeAPIError(w, http.StatusNotFound, "model_not_found", "model", "no active account serves this model")
		return
	}
	// The client's own request, before intact changes anything, is what shows
	// a tool adding or dropping a field.
	if watched(targets[0].Provider) {
		a.drift.ObserveFrom(drift.Request, targets[0].Provider, clientOf(r), r.PathValue("path"), original, false)
	}
	if r.PathValue("path") == "messages/count_tokens" && !a.anyAnthropic(targets) {
		if cap != nil {
			cap.ReleaseOnAbort()
		}
		countTokensEstimate(w, body)
		return
	}
	// A known session goes back to its account; a new one takes the rotation.
	key := sessionKey(r, original)
	var start int
	if ordered, ok := a.sessionOrder(key, targets); ok {
		targets = ordered
	} else {
		// A profile's accounts take their own turns, apart from the provider's
		// other callers, so the lite pool does not spend the main pool's turn.
		scope := ""
		if prof != nil {
			scope = "@" + prof.Name
		}
		targets, start = a.startFor(model, targets, scope)
	}
	ctx := context.WithValue(r.Context(), callerModelKey{}, model)
	if key != "" {
		ctx = context.WithValue(ctx, sessionKeyCtx{}, key)
	}
	// Codex asks for compaction with a compaction_trigger item and accepts nothing but a single
	// compaction output item back. Answered as an ordinary turn it refuses the thread outright,
	// with no way out, so the trigger is served here: the provider is asked for the summary as an
	// ordinary completion, and the answer is put in the shape Codex demands.
	if client := clientShape(r.PathValue("path")); client == translate.Responses && compactionTrigger(body) {
		a.compaction(w, r, body, targets, start, model, streamRequested(body), cap)
		return
	}
	a.failover(w, r.WithContext(ctx), body, targets, start, cap)
}

// streamRequested reports whether the caller asked for a streamed answer.
func streamRequested(body []byte) bool {
	var req struct {
		Stream bool `json:"stream"`
	}
	json.Unmarshal(body, &req)
	return req.Stream
}

// splitModel reads a "<provider>/<model>" prefix. It reports the provider only
// when the prefix is a registered provider, because model ids carry slashes of
// their own (meta-llama/llama-3.3-70b-instruct at openrouter).
func (a *api) splitModel(model string) (prov, rest string) {
	i := strings.IndexByte(model, '/')
	if i <= 0 {
		return "", model
	}
	if !a.knownProvider(model[:i]) {
		return "", model
	}
	return model[:i], model[i+1:]
}

// knownProvider reports whether id is a registered provider or the id of a
// custom provider that a stored connection defines.
func (a *api) knownProvider(id string) bool {
	if _, ok := provider.Lookup(id); ok {
		return true
	}
	list, _ := a.store.ListConnections()
	for _, c := range list {
		if c.Provider == id && c.BaseURL != "" {
			return true
		}
	}
	return false
}

// providerFor returns how to reach one connection: its registered provider,
// with the connection's base URL when it sets one, or a generic
// OpenAI-compatible upstream for a custom provider. It reports false when the
// connection cannot be reached (unknown provider, or a URL still missing its
// account id).
func (a *api) providerFor(c store.Connection) (provider.Provider, bool) {
	p, ok := provider.Lookup(c.Provider)
	switch {
	case ok && c.BaseURL != "":
		p.BaseURL = c.BaseURL
	case !ok && c.BaseURL != "":
		p, ok = provider.GenericAPI(c.Provider, c.BaseURL, c.Meta["api"]), true
	}
	if !ok || p.BaseURL == "" || strings.Contains(p.BaseURL, "{accountId}") {
		return provider.Provider{}, false
	}
	return p, true
}

// providersServing returns, in id order, the providers with an active account
// whose model list contains model. Lists are fetched in parallel when stale.
func (a *api) providersServing(ctx context.Context, model string) []string {
	provs := a.activeProviders()
	lists := make([][]string, len(provs))
	var wg sync.WaitGroup
	for i, p := range provs {
		wg.Add(1)
		go func(i int, p string) {
			defer wg.Done()
			lists[i] = a.providerModels(ctx, p)
		}(i, p)
	}
	wg.Wait()
	out := []string{}
	for i, p := range provs {
		want := a.variantBase(p, model)
		for _, id := range lists[i] {
			if id == want {
				out = append(out, p)
				break
			}
		}
	}
	return out
}

// models answers GET /v1/models with every provider's models, each named
// "<provider>/<model>" so the id a client picks routes back to one provider.
func (a *api) models(w http.ResponseWriter, r *http.Request) {
	data := a.modelEntries(r.Context())
	first, last := "", ""
	if len(data) > 0 {
		first, last = data[0].ID, data[len(data)-1].ID
	}
	writeJSON(w, map[string]any{"object": "list", "data": data, "has_more": false, "first_id": first, "last_id": last})
}

// model serves one entry of the list, by "<provider>/<model>" or by a bare id
// that only one provider lists.
func (a *api) model(w http.ResponseWriter, r *http.Request) {
	want := r.PathValue("model")
	// A prefixed id needs one provider's list; waiting on every provider's
	// refresh made llm-switcher's 3 s Bifrost lookup time out.
	entries := []modelEntry(nil)
	if p, ok := a.routeProfile(want); ok {
		// A profile-prefixed id serves the provider's entries under the
		// profile's own prefix, so a caller can discover what its profile
		// can call.
		entries = a.profileEntries(r.Context(), p)
	} else if prov, _ := a.splitModel(want); prov != "" && slices.Contains(a.activeProviders(), prov) {
		entries = a.entriesOf(prov, a.providerModels(r.Context(), prov))
	} else {
		entries = a.modelEntries(r.Context())
	}
	var bare []modelEntry
	for _, e := range entries {
		if e.ID == want {
			writeJSON(w, e)
			return
		}
		if strings.HasSuffix(e.ID, "/"+want) {
			bare = append(bare, e)
		}
	}
	if len(bare) == 1 {
		writeJSON(w, bare[0])
		return
	}
	// A client that picks the level itself (the Antigravity CLI sends
	// gemini-3.8-flash-high) names a variant of a folded base.
	if prov, rest := a.splitModel(want); prov != "" {
		if base := a.variantBase(prov, rest); base != rest {
			for _, e := range entries {
				if e.ID == prov+"/"+base {
					e.ID = want
					writeJSON(w, e)
					return
				}
			}
		}
	}
	writeAPIError(w, http.StatusNotFound, "model_not_found", "model", "model "+strconv.Quote(want)+" is not served")
}

// modelEntry serves both vocabularies: OpenAI reads object, created and
// owned_by, Anthropic reads type, display_name and created_at.
type modelEntry struct {
	ID          string `json:"id"`
	Object      string `json:"object"`
	Created     int64  `json:"created"`
	OwnedBy     string `json:"owned_by"`
	Type        string `json:"type"`
	DisplayName string `json:"display_name"`
	CreatedAt   string `json:"created_at"`
	// Token limits, when the provider's list gives them.
	ContextLength   int64 `json:"context_length,omitempty"`
	MaxInputTokens  int64 `json:"max_input_tokens,omitempty"`
	MaxOutputTokens int64 `json:"max_output_tokens,omitempty"`
	// CompactWindow: the point the client is advised to compress at, below
	// context_length for a Codex model (272K against 872K).
	CompactWindow int64 `json:"compact_window,omitempty"`
	// BifrostUA: a caller whose User-Agent starts with it is this provider's
	// own client, and reaches it with only the credential changed (Bifrost).
	BifrostUA string `json:"bifrost_ua,omitempty"`
}

// modelEntries lists every model an active account serves. A provider list
// gives no creation date, so created is when intact read the list. Each
// profile's models are listed under the profile's own prefix as well, so a
// client can discover what a profile serves.
func (a *api) modelEntries(ctx context.Context) []modelEntry {
	provs := a.activeProviders()
	lists := make([][]string, len(provs))
	var wg sync.WaitGroup
	for i, p := range provs {
		wg.Add(1)
		go func(i int, p string) {
			defer wg.Done()
			lists[i] = a.providerModels(ctx, p)
		}(i, p)
	}
	wg.Wait()
	data := []modelEntry{}
	for i, p := range provs {
		data = append(data, a.entriesOf(p, lists[i])...)
	}
	profiles, _ := a.store.ListProfiles()
	for _, pr := range profiles {
		if _, ok := a.providerFor(store.Connection{Provider: pr.Provider}); ok {
			data = append(data, a.profileEntries(ctx, pr)...)
		}
	}
	return data
}

// entriesOf builds one provider's entries from its model ids.
func (a *api) entriesOf(p string, ids []string) []modelEntry {
	a.cat.mu.Lock()
	infos, at := a.cat.m[p].info, a.cat.m[p].at
	a.cat.mu.Unlock()
	if at.IsZero() {
		at = time.Now()
	}
	def, _ := provider.Lookup(p)
	out := make([]modelEntry, 0, len(ids))
	for _, id := range ids {
		in := infos[id]
		out = append(out, modelEntry{ID: p + "/" + id, Object: "model", Created: at.Unix(), OwnedBy: p,
			Type: "model", DisplayName: p + "/" + id, CreatedAt: at.UTC().Format(time.RFC3339),
			ContextLength: in.Context, MaxInputTokens: in.Input, MaxOutputTokens: in.Output,
			CompactWindow: in.Compact, BifrostUA: def.BifrostUA})
	}
	return out
}

// activeProviders returns the registered providers that have an active account.
func (a *api) activeProviders() []string {
	list, err := a.store.ListConnections()
	if err != nil {
		return nil
	}
	seen := map[string]bool{}
	for _, c := range list {
		if _, ok := a.providerFor(c); ok && c.IsActive {
			seen[c.Provider] = true
		}
	}
	out := make([]string, 0, len(seen))
	for p := range seen {
		out = append(out, p)
	}
	sort.Strings(out)
	return out
}

// providerModels returns the models a provider serves: what it lists, from
// the cache when fresh, minus the ones the operator switched off.
func (a *api) providerModels(ctx context.Context, prov string) []string {
	ids := a.catalogIDs(ctx, prov)
	off := a.store.InactiveModels(prov)
	if len(off) == 0 {
		return ids
	}
	out := make([]string, 0, len(ids))
	for _, id := range ids {
		if !off[id] {
			out = append(out, id)
		}
	}
	return out
}

// catalogIDs returns everything a provider lists, from the cache while it is
// fresh and from one shared fetch when it is not.
func (a *api) catalogIDs(ctx context.Context, prov string) []string {
	a.cat.mu.Lock()
	e, hit := a.cat.m[prov]
	a.cat.mu.Unlock()
	ttl := catalogTTL
	if !e.ok {
		ttl = catalogFailTTL
	}
	if hit && time.Since(e.at) < ttl {
		return e.ids
	}
	return a.fetchCatalog(ctx, prov, e.ids)
}

// fetchCatalog runs one list fetch per provider: a caller that arrives while a
// fetch runs waits for that one instead of starting a second. The fetch is
// detached from the caller, so it still fills the cache when the caller goes
// away, and a caller that gives up gets the list it already had.
func (a *api) fetchCatalog(ctx context.Context, prov string, stale []string) []string {
	a.cat.mu.Lock()
	f, running := a.cat.inflight[prov]
	if !running {
		f = &catalogFetch{done: make(chan struct{})}
		a.cat.inflight[prov] = f
		go a.runCatalogFetch(ctx, prov, f)
	}
	a.cat.mu.Unlock()
	select {
	case <-f.done:
		return f.ids
	case <-ctx.Done():
		return stale
	}
}

// runCatalogFetch fills one entry and wakes its waiters. A fetch that brings
// nothing keeps the ids already cached: an empty list would drop every model of
// a provider that is briefly unreachable.
func (a *api) runCatalogFetch(ctx context.Context, prov string, f *catalogFetch) {
	ctx, cancel := context.WithTimeout(context.WithoutCancel(ctx), catalogFetchTimeout.Get())
	defer cancel()
	e := a.fetchCatalogEntry(ctx, prov)
	a.cat.mu.Lock()
	defer a.cat.mu.Unlock()
	if prev, had := a.cat.m[prov]; had && len(e.ids) == 0 && len(prev.ids) > 0 {
		prev.ok, prev.at = false, time.Now()
		e = prev
	}
	a.cat.m[prov] = e
	delete(a.cat.inflight, prov)
	f.ids = e.ids
	close(f.done)
}

// fetchCatalogEntry reads a provider's list and records it in the database: a
// live list drops the models that are gone, a fallback list does not. New
// models start by the provider's policy; under AutoTest they are tested in the
// background.
func (a *api) fetchCatalogEntry(ctx context.Context, prov string) catalogEntry {
	ids, ok := []string(nil), false
	var groups map[string]variantSet
	var raw []byte
	if conns := a.activeConnections(prov); len(conns) > 0 {
		if p, _ := a.providerFor(conns[0]); p.API == translate.Antigravity {
			if ids, raw, ok = a.antigravityModels(ctx, conns[0]); ok {
				ids, groups = groupVariants(ids)
			}
		} else if p.NoModelList {
			// Declared without a list: the declared models are the list.
			ids, ok = append([]string(nil), p.Models...), true
		} else {
			ids, raw, ok = a.fetchModelIDs(ctx, conns[0])
		}
	}
	live := ok && len(ids) > 0
	if p, known := provider.Lookup(prov); known && len(p.Models) > 0 && len(ids) == 0 {
		ids, ok = p.Models, true
	}
	if len(ids) > 0 {
		pol := a.modelPolicy(prov)
		added, err := a.store.SyncModels(prov, ids, live, pol.startsOn)
		if err != nil {
			log.Printf("models %s: %v", prov, err)
		} else if pol.AutoTest && len(added) > 0 && a.auto.start(prov) {
			go a.autoTestHeld(prov, added, false)
		}
	}
	return catalogEntry{ids: ids, ok: ok, at: time.Now(), groups: groups, raw: raw,
		info: foldInfos(modelInfos(raw), groups)}
}

// refreshCatalog fetches a provider's list again, however fresh the cache is.
// The cached entry stays until a new one replaces it, so a failed refresh still
// serves the list that works.
func (a *api) refreshCatalog(ctx context.Context, prov string) []string {
	a.cat.mu.Lock()
	ids := a.cat.m[prov].ids
	a.cat.mu.Unlock()
	return a.fetchCatalog(ctx, prov, ids)
}

// fetchModelIDs reads one account's model list and returns its ids.
func (a *api) fetchModelIDs(ctx context.Context, conn store.Connection) ([]string, []byte, bool) {
	resp, err := a.getModels(ctx, conn)
	if err != nil {
		return nil, nil, false
	}
	defer resp.Body.Close()
	if resp.StatusCode != http.StatusOK {
		return nil, nil, false
	}
	raw, err := io.ReadAll(io.LimitReader(resp.Body, 8<<20))
	if err != nil {
		return nil, nil, false
	}
	var d struct {
		Data []struct {
			ID, Name     string
			Capabilities struct {
				Type string `json:"type"`
			} `json:"capabilities"`
			Policy *struct {
				State string `json:"state"`
			} `json:"policy"`
		} `json:"data"`
		Models []json.RawMessage `json:"models"`
		// Cloudflare's model search.
		Result []struct {
			Name string `json:"name"`
		} `json:"result"`
	}
	// Some lists are a bare array of models (Together).
	if t := bytes.TrimSpace(raw); len(t) > 0 && t[0] == '[' {
		var arr []json.RawMessage
		if json.Unmarshal(t, &arr) != nil {
			return nil, nil, false
		}
		d.Models = arr
	} else if err := json.Unmarshal(raw, &d); err != nil {
		return nil, nil, false
	}
	ids := []string{}
	for _, m := range d.Data {
		// Copilot lists embedding models and models the plan has not enabled.
		if (m.Capabilities.Type != "" && m.Capabilities.Type != "chat") || (m.Policy != nil && m.Policy.State != "enabled") {
			continue
		}
		if m.ID != "" {
			ids = append(ids, m.ID)
		} else if m.Name != "" {
			ids = append(ids, m.Name)
		}
	}
	for _, m := range d.Result {
		if m.Name != "" {
			ids = append(ids, m.Name)
		}
	}
	for _, raw := range d.Models {
		var s string
		var o struct{ ID, Slug, Name string }
		if json.Unmarshal(raw, &s) == nil && s != "" {
			ids = append(ids, s)
		} else if json.Unmarshal(raw, &o) == nil && (o.ID != "" || o.Slug != "" || o.Name != "") {
			ids = append(ids, firstNonEmpty(o.Slug, o.ID, o.Name))
		}
	}
	// Google's OpenAI-shaped list names models "models/<id>"; calls take <id>.
	for i, id := range ids {
		ids[i] = strings.TrimPrefix(id, "models/")
	}
	sort.Strings(ids)
	return ids, raw, true
}

// getModels sends GET <base>/models for one account.
func (a *api) getModels(ctx context.Context, conn store.Connection) (*http.Response, error) {
	p, ok := a.providerFor(conn)
	if !ok {
		return nil, errors.New("provider not reachable")
	}
	secret, err := a.secretFor(ctx, conn.ID)
	if err != nil {
		return nil, err
	}
	if secret, err = a.exchanged(ctx, p, conn.ID, secret); err != nil {
		return nil, err
	}
	base := p.BaseURL
	if over, ok := a.baseOverride[provider.Base(conn.Provider)]; ok {
		base = over
	}
	url := base + "/models"
	if p.ModelsPath != "" {
		url = strings.TrimSuffix(base, "/v1") + p.ModelsPath
	}
	if p.ModelsURL != "" {
		url = strings.ReplaceAll(p.ModelsURL, "{accountId}", conn.Meta["accountId"])
	}
	if p.ModelsQuery != "" {
		url += "?" + p.ModelsQuery
	}
	req, err := http.NewRequestWithContext(ctx, http.MethodGet, url, nil)
	if err != nil {
		return nil, err
	}
	for k, v := range p.Defaults {
		req.Header.Set(k, v)
	}
	for k, v := range p.Identity {
		req.Header.Set(k, v)
	}
	if p.AuthHeader != "" {
		req.Header.Set(p.AuthHeader, p.AuthPrefix+secret)
	}
	req.Header.Set("Accept-Encoding", "identity")
	return upstream.Do(ctx, req, 2)
}

// bodyModel returns the top-level "model" string of a JSON body.
func bodyModel(body []byte) (string, bool) {
	start, end, err := topLevelValue(body, "model")
	if err != nil {
		return "", false
	}
	var s string
	if json.Unmarshal(body[start:end], &s) != nil {
		return "", false
	}
	return s, true
}

// failover tries the accounts in order from start, wrapping around, and relays
// the first answer that is not a busy status. The last account's answer is
// relayed whatever it is, so the caller sees the real upstream error. An OAuth
// account that answers 401 is refreshed and retried once, which recovers a token
// the provider revoked before its recorded expiry.
func (a *api) failover(w http.ResponseWriter, r *http.Request, body []byte, targets []store.Connection, start int, cap *contract.Capture) {
	client := clientShape(r.PathValue("path"))
	stream := translate.Stream(body)
	// The Responses client keeps a map from the name the provider answers to the tool the caller
	// declared, so its call comes back in its own shape. It is keyed with the same translation the
	// request goes out with, which is set once an account is chosen.
	var tools map[string]translate.ToolMeta
	var reply translate.Reply
	if client == translate.Anthropic {
		callerModel, _ := r.Context().Value(callerModelKey{}).(string)
		reply = translate.ReplyFor(body, callerModel)
	}
	// A caller that declares Anthropic's hosted search or server tools gets
	// them run here: the provider behind the chosen account has neither. The
	// search runs once, before any account is tried, and its results go into
	// the request that goes out.
	if client == translate.Anthropic {
		if websearch.Hosted(body) {
			body, reply.Search = a.hostedSearch(r.Context(), body)
		}
		if servertools.Wants(body) {
			a.serverTools(w, r, body, targets, start, reply.Search, cap)
			return
		}
	}
	translated := map[string][]byte{}
	tried := 0
	// Set once the history has been shortened for a 429, so a second rate limit in the
	// same request retries with the shortened body and never compacts again.
	shortened := false
	var lastWireLen int
	var pendingCompactStat *compactStat
	var pendingCompactConnID string
	attempts := a.attemptsFor(r.Context(), targets, start, body)
	if m, _ := bodyModel(body); m != "" {
		attempts = a.skipSpent(attempts, m)
	}
	for i, at := range attempts {
		conn := at.conn
		p, ok := a.providerFor(conn)
		if !ok {
			continue
		}
		secret, err := a.secretFor(r.Context(), conn.ID)
		if err != nil {
			continue
		}
		if run, _ := r.Context().Value(modelTestKey{}).(*testRun); run != nil {
			run.used = conn.ID
		}
		if secret, err = a.exchanged(r.Context(), p, conn.ID, secret); err != nil {
			log.Printf("connection %s: %v", conn.ID, err)
			continue
		}
		// A caller of one shape reaching a provider of the other gets its
		// request translated, and the answer translated back. A caller that
		// already speaks the provider's shape is passed through untouched.
		model, _ := bodyModel(body)
		if at.model != "" {
			model = at.model
		}
		path, send, to, via := r.PathValue("path"), body, "", ""
		// collect: the caller asked for one body from a provider that only streams.
		collect := false
		prepare := func() error {
			want, wantPath := shapeFor(p, model)
			path, send, to, via = r.PathValue("path"), body, "", ""
			collect = false
			if client == "" || !translatable(want) {
				return nil
			}
			if want == client && want == translate.Antigravity {
				// The CLI's envelope keeps its own path and bytes; only the
				// project is the account's.
				project, err := a.antigravityProject(r.Context(), conn, secret)
				if err != nil {
					return errSkipAccount{err}
				}
				withProject, set := setTopLevelString(body, "project", project)
				if !set {
					return errors.New("the Code Assist request names no project")
				}
				send = withProject
				// Code Assist knows only the level variants: a folded base such as
				// gemini-3.8-flash answers 404, so the variant intact picked goes out.
				if at.model != "" {
					if withModel, ok := setTopLevelString(send, "model", at.model); ok {
						send = withModel
					}
				}
				return nil
			}
			if want == client {
				// Same shape: bytes pass through, at the provider's own path.
				if wantPath != "" {
					path = wantPath
				}
				// Codex answers only as a stream (9router#4733): ask for one, fold it for the caller.
				if (p.StreamOnly || client == translate.Responses && alwaysStreams(want)) && !stream {
					if streamed := withStream(send, true); streamed != nil {
						send, collect = streamed, true
					}
				}
				return nil
			}
			if client == translate.Antigravity {
				return errors.New("a Code Assist request reaches only an Antigravity account")
			}
			if want == translate.Antigravity {
				// The envelope names the account's project, so it is built
				// per account from the chat form of the request.
				hub, geminiNames, err := toProvider(body, client, translate.OpenAI, p.ID, translate.AnthropicOptions{})
				if err != nil {
					return err
				}
				inner, err := translate.OpenAIToGemini(hub, &a.sigs, geminiNames)
				if err != nil {
					return err
				}
				env, err := a.antigravityEnvelope(r.Context(), conn, secret, model, inner)
				if err != nil {
					return errSkipAccount{err}
				}
				if client == translate.Anthropic {
					reply.Tools = geminiNames
				}
				if client == translate.OpenAI {
					reply.Tools = translate.GeminiCutNames(body)
				}
				if client == translate.Responses {
					tools = translate.ResponsesTools(body, geminiNames)
				}
				path, send, to, via = wantPath, env, client, want
				return nil
			}
			// The translation depends on which account takes the request, so it is memoized with the
			// provider as well as the shape: two accounts of one request speak different vocabularies.
			key := want + "|" + p.ID
			tb, ok := translated[key]
			if !ok {
				var err error
				var names *translate.ToolNames
				var anth translate.AnthropicOptions
				if want == translate.Anthropic {
					anth = a.anthropicOptions(r.Context(), conn.Provider, model)
				}
				if tb, names, err = toProvider(body, client, want, p.ID, anth); err != nil {
					return err
				}
				translated[key] = tb
				reply.Tools = names
				if client == translate.Responses {
					tools = translate.ResponsesTools(body, names)
				}
			} else {
				// A memoized body was built for this same provider, so the maps are rebuilt rather than
				// left from an account that lost the request.
				switch client {
				case translate.Anthropic:
					reply.Tools = translate.NewToolNames(translate.AnthropicToolNames(body), p.ID)
				case translate.Responses:
					names := translate.NewToolNames(translate.ResponsesToolNames(body), p.ID)
					reply.Tools = names
					tools = translate.ResponsesTools(body, names)
				}
			}
			path, send, to, via = wantPath, tb, client, want
			// relayVia folds the stream for a caller that asked for one body.
			if p.StreamOnly && !stream {
				if streamed := withStream(tb, true); streamed != nil {
					send = streamed
				}
			}
			return nil
		}
		if err := prepare(); err != nil {
			var skip errSkipAccount
			if errors.As(err, &skip) {
				log.Printf("connection %s: %v", conn.ID, skip.err)
				continue
			}
			if cap != nil {
				cap.ReleaseOnAbort()
			}
			writeError(w, http.StatusBadRequest, "cannot translate the request: "+err.Error())
			return
		}
		// A same-shape Chat Completions stream is asked for its usage so intact
		// can count it; the editor below takes it out again for the caller.
		injected := false
		var shortNames map[string]string
		if to == "" && client == translate.OpenAI {
			if want, _ := shapeFor(p, model); want == translate.OpenAI {
				send, injected = withUsage(send)
				send, shortNames = translate.ShortenChatToolNames(send)
				send = translate.WithoutDuplicateReasoning(send)
			}
		}
		send = filterFor(a, r, p, conn.Provider, path, send)
		if pendingCompactStat != nil {
			log.Printf("connection %s: 429, retrying %d bytes shorter (%d -> %d, %d messages cut, %d tools cut)",
				pendingCompactConnID, lastWireLen-len(send), lastWireLen, len(send),
				pendingCompactStat.droppedMiddle, pendingCompactStat.droppedToolOnly)
			pendingCompactStat = nil
		}
		lastWireLen = len(send)
		tried++
		resp, err := a.sendLogged(forShape(r, to), p, conn, path, secret, send, model)
		if err != nil {
			log.Printf("connection %s: %v", conn.ID, err)
			continue
		}
		// Copilot answers some models only on /responses and says so with a
		// 400; remember the model and send it there.
		if p.Exchange == "copilot" && resp.StatusCode == http.StatusBadRequest && client != "" && path != "responses" {
			if b, _ := io.ReadAll(io.LimitReader(resp.Body, 64<<10)); isResponsesOnly(b) {
				resp.Body.Close()
				copilotResponsesModels.Store(model, true)
				if err := prepare(); err == nil {
					send = filterFor(a, r, p, conn.Provider, path, send)
					if resp, err = a.sendLogged(forShape(r, to), p, conn, path, secret, send, model); err != nil {
						continue
					}
				} else {
					log.Printf("connection %s: responses retry: %v", conn.ID, err)
					resp.Body = io.NopCloser(bytes.NewReader(b))
				}
			} else {
				resp.Body = io.NopCloser(bytes.NewReader(b))
			}
		}
		// Reasoning another ChatGPT account encrypted (the thread moved account) is refused on every
		// turn, so the turn goes again to this account without it, once.
		if client == translate.Responses && to == "" && resp.StatusCode == http.StatusBadRequest {
			b, _ := io.ReadAll(io.LimitReader(resp.Body, 64<<10))
			resp.Body.Close()
			resp.Body = io.NopCloser(bytes.NewReader(b))
			if stripped, ok := withoutEncryptedReasoning(send); ok && bytes.Contains(b, []byte("invalid_encrypted_content")) {
				if retry, err := a.sendLogged(forShape(r, to), p, conn, path, secret, stripped, model); err == nil {
					resp, send = retry, stripped
				} else {
					log.Printf("connection %s: retry without encrypted reasoning: %v", conn.ID, err)
				}
			}
		}
		// The same refusal can come as the first event of a 200 stream. That event is read before the
		// caller gets a header; unless it earns the retry, every byte read is relayed as it came.
		if client == translate.Responses && to == "" && stream && resp.StatusCode < 300 {
			if stripped, ok := withoutEncryptedReasoning(send); ok {
				head := firstSSEEvent(resp.Body, 64<<10)
				retried := false
				if isEncryptedContentRefusal(head) {
					if retry, err := a.sendLogged(forShape(r, to), p, conn, path, secret, stripped, model); err == nil {
						resp.Body.Close()
						resp, send, retried = retry, stripped, true
					} else {
						log.Printf("connection %s: retry without encrypted reasoning: %v", conn.ID, err)
					}
				}
				if !retried {
					resp.Body = struct {
						io.Reader
						io.Closer
					}{io.MultiReader(bytes.NewReader(head), resp.Body), resp.Body}
				}
			}
		}
		if resp.StatusCode == http.StatusUnauthorized && p.Exchange != "" {
			a.dropExchanged(conn.ID)
			if fresh, err := a.exchanged(r.Context(), p, conn.ID, secret0(a, r, conn.ID)); err == nil {
				resp.Body.Close()
				if resp, err = a.sendLogged(forShape(r, to), p, conn, path, fresh, send, model); err != nil {
					continue
				}
			}
		}
		if resp.StatusCode == http.StatusUnauthorized && a.isOAuth(conn.ID) {
			if fresh, ok := a.forceRefresh(r.Context(), conn.ID); ok {
				// For a provider that exchanges its token (Copilot), the upstream
				// wants the exchanged bearer, not the renewed OAuth token; send the
				// raw one and it answers 401 again.
				if p.Exchange != "" {
					a.dropExchanged(conn.ID)
					if ex, eerr := a.exchanged(r.Context(), p, conn.ID, fresh); eerr == nil {
						fresh = ex
					}
				}
				resp.Body.Close()
				if resp, err = a.sendLogged(forShape(r, to), p, conn, path, fresh, send, model); err != nil {
					continue
				}
			}
		}
		// A 401 that survived the refresh, a 402 or a 403 is this account's own refusal (revoked, out
		// of credit, under verification): the next account may be healthy. The last account's answer
		// is still relayed.
		if accountRefusal(resp.StatusCode) && i < len(attempts)-1 {
			log.Printf("connection %s: %s answered %d%s", conn.ID, conn.Provider, resp.StatusCode, modelNote(at.model))
			resp.Body.Close()
			continue
		}
		// Fail over on a busy status only while another account remains.
		if retryableStatus(resp.StatusCode) {
			log.Printf("connection %s: %s answered %d%s", conn.ID, conn.Provider, resp.StatusCode, modelNote(at.model))
		}
		if retryableStatus(resp.StatusCode) && i < len(attempts)-1 {
			// A 429 is counted in tokens per minute, and the account that answers next
			// holds no cache for this prefix: it never saw the first answer. So the retry
			// carries the history shortened, which is the one change that makes it both
			// cheaper and likelier to be taken. Once per request: a second 429 means the
			// limit is the account's, not the conversation's length.
			if resp.StatusCode == http.StatusTooManyRequests && !shortened {
				next := attempts[i+1]
				if next.conn.ID != conn.ID && !next.conn.Standby {
					var rest []store.Connection
					for _, nextAt := range attempts[i+1:] {
						rest = append(rest, nextAt.conn)
					}
					if shorter, st, ok := a.compactForRateLimit(conn.Provider, rest, body); ok {
						body, shortened = shorter, true
						clear(translated)
						pendingCompactStat = &st
						pendingCompactConnID = conn.ID
					}
				}
			}
			resp.Body.Close()
			continue
		}
		// A stream that closes before its first byte served nothing, so the account is committed to only
		// once it sends one. The read is bounded by the upstream idle limit.
		if resp.StatusCode < 300 && (stream || alwaysStreams(via)) && i < len(attempts)-1 {
			first := make([]byte, 1)
			if n, _ := io.ReadAtLeast(resp.Body, first, 1); n == 0 {
				log.Printf("connection %s: %s answered %d with no body%s", conn.ID, conn.Provider, resp.StatusCode, modelNote(at.model))
				resp.Body.Close()
				continue
			}
			resp.Body = struct {
				io.Reader
				io.Closer
			}{io.MultiReader(bytes.NewReader(first), resp.Body), resp.Body}
		}
		defer resp.Body.Close()
		if key, _ := r.Context().Value(sessionKeyCtx{}).(string); key != "" && resp.StatusCode < 400 {
			a.sessions.set(key, conn.ID)
		}
		if at.model != "" {
			// The model that answered, when intact chose it (a level variant).
			w.Header().Set("X-Intact-Model", at.model)
		}
		// The answer names the model the caller asked for, prefix included.
		callerModel, _ := r.Context().Value(callerModelKey{}).(string)
		out, finish := w, func() {}
		switch {
		case to == "" && client != "":
			out, finish = newReplyEditor(w, callerModel, model, injected, shortNames)
		case to == translate.OpenAI:
			out, finish = newReplyEditor(w, callerModel, model, false, nil)
		}
		// Usage counts the model the operator turned on, not the level variant
		// intact sent nor the name the provider answered under.
		served, _ := bodyModel(body)
		switch {
		case to != "":
			a.relayVia(out, resp, conn.ID, to, via, stream, tools, reply, conn.Provider, path, served, cap)
		case collect && resp.StatusCode < 400:
			rec := &recorder{header: http.Header{}}
			a.relayObserved(rec, resp, conn.ID, conn.Provider, path, served, cap)
			var b []byte
			var reason string
			if client == translate.Responses {
				b, reason = translate.CollectResponsesStream(&rec.body)
			} else if b = translate.CollectOpenAIStream(&rec.body); isErrorBody(b) {
				reason = "the provider streamed an error: " + firstLine(string(b))
			}
			if reason != "" {
				writeError(out, http.StatusBadGateway, reason)
			} else {
				out.Header().Set("Content-Type", "application/json")
				out.WriteHeader(http.StatusOK)
				out.Write(b)
			}
		default:
			a.relayObserved(out, resp, conn.ID, conn.Provider, path, served, cap)
		}
		finish()
		return
	}
	if cap != nil {
		cap.ReleaseOnAbort()
	}
	if tried == 0 {
		writeError(w, http.StatusInternalServerError, "no usable account")
		return
	}
	writeError(w, http.StatusBadGateway, "all accounts failed")
}

// filterFor applies a provider's own request rules, then the blacklist, which
// runs last on the exact bytes the provider will receive. A Bifrost caller (the
// provider's own client) skips both: the blacklist exists for the others.
func filterFor(a *api, r *http.Request, p provider.Provider, prov, path string, body []byte) []byte {
	if !p.Bifrost(r.Header.Get("User-Agent")) {
		body = adjustForProvider(p, body)
		body, _ = filter.Apply(body, a.rulesFor(prov))
	}
	// Last, so a block the filter cut to nothing goes too. Bifrost included: a
	// blank block costs that request a 400 anyway, and a clean body keeps its bytes.
	if path == "messages" || path == "v1/messages" {
		body = translate.WithoutBlankText(body)
		body = translate.WithoutUnsignedThinking(body)
		body = translate.WithoutNamelessToolUse(body)
	}
	if path == "chat/completions" || path == "v1/chat/completions" {
		// Strict serde upstreams (Mistral) 422 the whole request when an
		// assistant message carries reasoning_content; strip it for everyone.
		body = translate.WithoutReasoningContent(body)
	}
	return body
}

// forShape keeps the caller's query only when the request goes out in the
// caller's own shape. A translated request (to != "") reaches an API of another
// shape, where that query means nothing or breaks the path's own (?alt=sse).
func forShape(r *http.Request, to string) *http.Request {
	if to == "" || r.URL.RawQuery == "" {
		return r
	}
	out := r.Clone(r.Context())
	out.URL.RawQuery = ""
	return out
}

// withoutEncryptedReasoning drops from a Responses input the reasoning items that carry
// encrypted_content; only the input array is rewritten. The whole item goes, not the field: under
// store:false a reasoning item without its content is looked up by id, and that lookup fails.
func withoutEncryptedReasoning(body []byte) ([]byte, bool) {
	start, end, err := topLevelValue(body, "input")
	if err != nil {
		return body, false
	}
	var items []json.RawMessage
	if json.Unmarshal(body[start:end], &items) != nil {
		return body, false
	}
	kept := make([]json.RawMessage, 0, len(items))
	for _, it := range items {
		var head struct {
			Type      string          `json:"type"`
			Encrypted json.RawMessage `json:"encrypted_content"`
		}
		if json.Unmarshal(it, &head) == nil && head.Type == "reasoning" && len(head.Encrypted) > 0 && string(head.Encrypted) != "null" {
			continue
		}
		kept = append(kept, it)
	}
	// An empty input is another turn, not this one without the foreign reasoning.
	if len(kept) == len(items) || len(kept) == 0 {
		return body, false
	}
	val, err := json.Marshal(kept)
	if err != nil {
		return body, false
	}
	out := append([]byte{}, body[:start]...)
	out = append(out, val...)
	return append(out, body[end:]...), true
}

// firstSSEEvent reads up to the end of a stream's first event, max bytes at most, past comment frames
// (": ping"); past sseCommentWait, checked between reads, it stops skipping them but finishes a frame
// it has begun. What it returns is every byte read, which may run past that event, for the caller.
func firstSSEEvent(r io.Reader, max int) []byte {
	head := make([]byte, 0, 4096)
	buf := make([]byte, 4096)
	from, scan := 0, 0 // start of the frame looked at; bytes before scan hold no delimiter
	deadline := time.Now().Add(sseCommentWait.Get())
	for len(head) < max {
		if loc := findFrameEnd(head[scan:], false); loc != nil {
			start, end := scan+loc[0], scan+loc[1]
			if !isCommentFrame(head[from:start]) {
				break
			}
			from, scan = end, end
			continue
		}
		// A delimiter split across reads starts at most its own length before the end.
		if scan = len(head) - len("\r\n\r\n"); scan < from {
			scan = from
		}
		// Past the bound it stops only between frames: a frame is a comment only once its blank line is
		// read, so one begun is read to its end and an event behind a comment line is still seen.
		if from > 0 && from == len(head) && time.Now().After(deadline) {
			break
		}
		n, err := r.Read(buf[:min(len(buf), max-len(head))])
		head = append(head, buf[:n]...)
		if err != nil {
			break
		}
	}
	return head
}

// firstEventFrame returns the first frame of head that is not a comment frame, without its delimiter.
func firstEventFrame(head []byte) []byte {
	for {
		loc := findFrameEnd(head, true)
		if loc == nil {
			return head
		}
		if !isCommentFrame(head[:loc[0]]) {
			return head[:loc[0]]
		}
		head = head[loc[1]:]
	}
}

// isCommentFrame reports whether every line of an SSE frame is a comment.
func isCommentFrame(frame []byte) bool {
	for _, line := range sseLines(frame) {
		if len(line) > 0 && line[0] != ':' {
			return false
		}
	}
	return true
}

// isEncryptedContentRefusal reports whether the first event of a Responses stream is an error, or a
// failed response, for invalid_encrypted_content.
func isEncryptedContentRefusal(head []byte) bool {
	head = firstEventFrame(head)
	if !bytes.Contains(head, []byte("invalid_encrypted_content")) {
		return false
	}
	for _, line := range sseLines(head) {
		data, ok := bytes.CutPrefix(line, []byte("data:"))
		if !ok {
			continue
		}
		var ev struct {
			Type string `json:"type"`
		}
		if json.Unmarshal(bytes.TrimSpace(data), &ev) == nil && (ev.Type == "error" || ev.Type == "response.failed") {
			return true
		}
	}
	return false
}

// isResponsesOnly reports Copilot's refusal of a model on /chat/completions.
func isResponsesOnly(b []byte) bool {
	s := string(b)
	return strings.Contains(s, "not accessible via the /chat/completions endpoint") ||
		strings.Contains(s, "The requested model is not supported")
}

// send builds and sends one upstream request for a connection.
func (a *api) send(r *http.Request, p provider.Provider, providerID, path, secret string, body []byte) (*http.Response, error) {
	out, err := a.newOutbound(r, p, providerID, path, secret, bytes.NewReader(body))
	if err != nil {
		return nil, err
	}
	if !p.Bifrost(r.Header.Get("User-Agent")) {
		a.fitLongContextBeta(out, providerID, body)
	}
	// The answer is relayed to the caller, so the wait for the headers and the
	// gap between two reads are bounded, never the whole call: a stream that
	// keeps sending must reach the caller whole.
	return upstream.DoStream(r.Context(), out, 1)
}

// activeConnections returns the active connections of one provider.
func (a *api) activeConnections(prov string) []store.Connection {
	list, err := a.store.ListConnections()
	if err != nil {
		return nil
	}
	out := []store.Connection{}
	for _, c := range list {
		if c.Provider == prov && c.IsActive {
			out = append(out, c)
		}
	}
	return out
}

// retryableStatus reports a status that means "this account is busy, try another".
// 404 is one too: model access differs per account (a Claude account answers
// "model: claude-sonnet-5-5" not found while another serves it).
func retryableStatus(code int) bool {
	return code == http.StatusTooManyRequests ||
		code == http.StatusNotFound ||
		code == http.StatusRequestTimeout ||
		code == http.StatusInternalServerError ||
		code == http.StatusBadGateway ||
		code == http.StatusServiceUnavailable ||
		code == http.StatusGatewayTimeout ||
		code == 529 || // Anthropic: overloaded
		code == http.StatusConflict
}

// accountRefusal is a status that refuses this account, not the request: the
// credential (401), the account's standing (403) or its balance (402).
func accountRefusal(code int) bool {
	return code == http.StatusUnauthorized || code == http.StatusPaymentRequired || code == http.StatusForbidden
}

func firstNonEmpty(ss ...string) string {
	for _, s := range ss {
		if s != "" {
			return s
		}
	}
	return ""
}

// errSkipAccount is a failure of one account (not of the request), after
// which the next account is tried.
type errSkipAccount struct{ err error }

func (e errSkipAccount) Error() string { return e.err.Error() }

func modelNote(m string) string {
	if m == "" {
		return ""
	}
	return " on " + m
}

// checkMaxTokens refuses a Messages request whose max_tokens is missing or not
// a positive integer, as the Messages API does; it returns the reason. A body
// that is not JSON is left to the translation, which names that fault.
func checkMaxTokens(body []byte) string {
	var in map[string]json.RawMessage
	if json.Unmarshal(body, &in) != nil {
		return ""
	}
	raw, ok := in["max_tokens"]
	if !ok {
		return "max_tokens: Field required"
	}
	if n, err := strconv.ParseInt(string(raw), 10, 64); err != nil || n < 1 {
		return "max_tokens: Input should be a positive integer"
	}
	return ""
}
