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

// A streamOnly provider refuses a request without stream:true, so a caller that
// asked for one body gets the stream folded into one body.
func TestStreamOnlyProviderFoldsStreamForWholeCaller(t *testing.T) {
	up := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		b, _ := io.ReadAll(r.Body)
		if !strings.Contains(string(b), `"stream":true`) {
			w.WriteHeader(http.StatusBadRequest)
			w.Write([]byte(`{"error":{"message":"Streaming is required for this endpoint.","code":"streaming_required"}}`))
			return
		}
		w.Header().Set("Content-Type", "text/event-stream")
		w.Write([]byte(`data: {"id":"c","model":"m","choices":[{"index":0,"delta":{"role":"assistant","content":"O"}}]}` + "\n\n" +
			`data: {"id":"c","model":"m","choices":[{"index":0,"delta":{"content":"K"},"finish_reason":"stop"}]}` + "\n\n" +
			"data: [DONE]\n\n"))
	}))
	defer up.Close()

	s, err := store.Open(filepath.Join(t.TempDir(), "t.db"))
	if err != nil {
		t.Fatal(err)
	}
	defer s.Close()
	if err := s.PutProviderDef(provider.Def{ID: "sonly", Kind: provider.KindAPIKey, API: "openai", BaseURL: up.URL, StreamOnly: true}); err != nil {
		t.Fatal(err)
	}
	defer provider.SetDeclared(nil)
	s.CreateConnection("sonly", "a", "k")
	h := New(s, map[string]string{"sonly": up.URL})

	for _, c := range []struct{ path, body, want string }{
		{"/v1/chat/completions", `{"model":"sonly/m","messages":[{"role":"user","content":"hi"}]}`, `"content":"OK"`},
		{"/v1/messages", `{"model":"sonly/m","max_tokens":64,"messages":[{"role":"user","content":"hi"}]}`, `"text":"OK"`},
	} {
		rec := httptest.NewRecorder()
		h.ServeHTTP(rec, loopbackRequest("POST", c.path, strings.NewReader(c.body)))
		if rec.Code != http.StatusOK || !strings.Contains(rec.Body.String(), c.want) {
			t.Errorf("%s: code=%d body=%s, want 200 with %s", c.path, rec.Code, rec.Body.String(), c.want)
		}
	}
}
