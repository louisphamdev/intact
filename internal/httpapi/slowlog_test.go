package httpapi

import (
	"bytes"
	"context"
	"log"
	"net/http"
	"net/http/httptest"
	"os"
	"strings"
	"testing"
)

// A caller that leaves before any header must leave a line: that is the
// Claude Code "No response from the API after 3m" case.
func TestTimeHeadersLogsCallerThatLeftWithoutHeaders(t *testing.T) {
	var buf bytes.Buffer
	log.SetOutput(&buf)
	defer log.SetOutput(os.Stderr)
	ctx, cancel := context.WithCancel(context.Background())
	r := httptest.NewRequest("POST", "/v1/messages", nil).WithContext(ctx)
	h := timeHeaders(func(w http.ResponseWriter, r *http.Request) { cancel(); <-r.Context().Done() })
	h(httptest.NewRecorder(), r)
	if !strings.Contains(buf.String(), "no headers after") || !strings.Contains(buf.String(), "client gone=true") {
		t.Fatalf("no slow line: %q", buf.String())
	}
}

// A fast answer logs nothing.
func TestTimeHeadersQuietOnFastAnswer(t *testing.T) {
	var buf bytes.Buffer
	log.SetOutput(&buf)
	defer log.SetOutput(os.Stderr)
	h := timeHeaders(func(w http.ResponseWriter, r *http.Request) { w.WriteHeader(200) })
	h(httptest.NewRecorder(), httptest.NewRequest("POST", "/v1/messages", nil))
	if buf.Len() != 0 {
		t.Fatalf("unexpected line: %q", buf.String())
	}
}

// intact writes an error after the caller left: still a line.
func TestTimeHeadersLogsCallerThatLeftBeforeLateError(t *testing.T) {
	var buf bytes.Buffer
	log.SetOutput(&buf)
	defer log.SetOutput(os.Stderr)
	ctx, cancel := context.WithCancel(context.Background())
	r := httptest.NewRequest("POST", "/v1/messages", nil).WithContext(ctx)
	h := timeHeaders(func(w http.ResponseWriter, r *http.Request) { cancel(); w.WriteHeader(502) })
	h(httptest.NewRecorder(), r)
	if !strings.Contains(buf.String(), "status=502") || !strings.Contains(buf.String(), "client gone=true") {
		t.Fatalf("no slow line: %q", buf.String())
	}
}
