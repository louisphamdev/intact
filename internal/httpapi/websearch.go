package httpapi

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"net/http"
	"strings"
	"sync"

	"github.com/louisphamdev/intact/internal/contract"
	"github.com/louisphamdev/intact/internal/servertools"
	"github.com/louisphamdev/intact/internal/store"
	"github.com/louisphamdev/intact/internal/translate"
	"github.com/louisphamdev/intact/internal/websearch"
)

// webState holds the search service intact calls for a client that asks its model
// to search. It is built from the environment on first use, so an intact with no
// search configured costs nothing.
type webState struct {
	once sync.Once
	s    websearch.Searcher
	// unavailable is why there is no searcher.
	unavailable string
}

// searcher returns the search service set in the environment, or why there is
// none. Only a search service with its own key is used: intact does not search
// through a provider account.
func (a *api) searcher() (websearch.Searcher, string) {
	a.web.once.Do(func() {
		if a.web.s != nil { // set by a test
			return
		}
		cfg := websearch.FromEnv()
		if cfg == nil {
			a.web.unavailable = "web search is not set up on this intact: set INTACT_SEARCH_PROVIDER (one of " + strings.Join(websearch.Providers, ", ") + ") and INTACT_SEARCH_KEY"
			return
		}
		s, err := websearch.New(*cfg)
		if err != nil {
			a.web.unavailable = err.Error()
			return
		}
		a.web.s = s
	})
	return a.web.s, a.web.unavailable
}

// lazySearch is the search service handed to another face of intact (the Dia
// bridge). It asks searcher on every search instead of once at startup: an
// search set up after intact started is never missed, and this intact with no
// search configured reads nothing up front.
type lazySearch struct{ a *api }

func (s lazySearch) Search(ctx context.Context, query string, count int) ([]websearch.Result, error) {
	svc, why := s.a.searcher()
	if svc == nil {
		return nil, errors.New(why)
	}
	return svc.Search(ctx, query, count)
}

// hostedSearch answers a request that declares Anthropic's hosted web search
// tool, for a provider that has none: it runs the search, and returns the request
// rewritten for the model with the results in it, and the search for the answer to
// carry. A request it cannot rewrite is returned as it came, with no search.
func (a *api) hostedSearch(ctx context.Context, body []byte) ([]byte, *translate.WebSearch) {
	query := websearch.Query(body)
	var results []websearch.Result
	failure := ""
	switch s, why := a.searcher(); {
	case query == "":
		failure = "the request names nothing to search for"
	case s == nil:
		failure = why
	default:
		var err error
		if results, err = s.Search(ctx, query, 0); err != nil {
			failure = err.Error()
		}
	}
	rewritten, err := websearch.Rewrite(body, query, results, failure)
	if err != nil {
		return body, nil
	}
	found := make([]translate.WebResult, len(results))
	for i, r := range results {
		found[i] = translate.WebResult{Title: r.Title, URL: r.URL, Snippet: r.Snippet, Age: r.Age}
	}
	return rewritten, &translate.WebSearch{Query: query, Results: found, Failure: failure}
}

// droppedTools remembers which tools intact has said it drops, so the client
// is told each once and not on every request. There is no log to name them in:
// intact answers over HTTP and keeps no structured log of its own.
var droppedTools sync.Map

// serverTools answers a Messages request that declares tools Anthropic runs on
// its own servers (the MCP connector, tool search, web fetch), for a provider
// that is not Anthropic. intact runs them: it calls the model without a stream,
// runs the calls the model makes to those tools, and calls the model again with
// the results, until the model answers or asks the client for one of its own
// tools. The client gets the blocks Anthropic's API would have sent.
func (a *api) serverTools(w http.ResponseWriter, r *http.Request, body []byte, targets []store.Connection, start int, search *translate.WebSearch, cap *contract.Capture) {
	plan, err := servertools.Prepare(r.Context(), body)
	if err != nil {
		var re *servertools.RequestError
		if errors.As(err, &re) {
			writeError(w, http.StatusBadRequest, re.Message)
			return
		}
		writeError(w, http.StatusInternalServerError, err.Error())
		return
	}
	if search != nil {
		// A web search that ran before the first call: its blocks open the
		// answer, and the results stay in the request the model is sent.
		call, result := search.Blocks()
		plan.Preface(call, result, search.Requests())
	}
	req, err := plan.Request()
	if err != nil {
		writeError(w, http.StatusInternalServerError, err.Error())
		return
	}
	for {
		rec := &recorder{header: http.Header{}, code: http.StatusOK}
		a.failover(rec, r, req, targets, start, cap)
		if rec.code != http.StatusOK {
			rec.copyTo(w)
			return
		}
		next, final, err := plan.Advance(r.Context(), rec.body.Bytes())
		if err != nil {
			writeError(w, http.StatusBadGateway, err.Error())
			return
		}
		if next == nil {
			if m := rec.header.Get("X-Intact-Model"); m != "" {
				w.Header().Set("X-Intact-Model", m)
			}
			writeFinal(w, final, plan.Stream)
			return
		}
		req = next
	}
}

func writeFinal(w http.ResponseWriter, msg map[string]any, stream bool) {
	if stream {
		w.Header().Set("Content-Type", "text/event-stream")
		w.Header().Set("Cache-Control", "no-cache")
		w.WriteHeader(http.StatusOK)
		w.Write(servertools.MessageSSE(msg))
		return
	}
	b, _ := json.Marshal(msg)
	w.Header().Set("Content-Type", "application/json")
	w.WriteHeader(http.StatusOK)
	w.Write(b)
}

// recorder is a ResponseWriter that keeps the answer, for the calls intact makes
// to a model on its own account.
type recorder struct {
	header http.Header
	code   int
	body   bytes.Buffer
	wrote  bool
}

func (r *recorder) Header() http.Header { return r.header }
func (r *recorder) Flush()              {}
func (r *recorder) WriteHeader(code int) {
	if !r.wrote {
		r.code, r.wrote = code, true
	}
}
func (r *recorder) Write(p []byte) (int, error) {
	r.wrote = true
	return r.body.Write(p)
}

// copyTo sends a recorded answer on as it came.
func (r *recorder) copyTo(w http.ResponseWriter) {
	for k, v := range r.header {
		w.Header()[k] = v
	}
	w.Header().Del("Content-Length")
	w.WriteHeader(r.code)
	w.Write(r.body.Bytes())
}
