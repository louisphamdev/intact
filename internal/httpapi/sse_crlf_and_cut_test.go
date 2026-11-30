package httpapi

import (
	"io"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"testing/iotest"

	"github.com/louisphamdev/intact/internal/translate"
)

// Probe for headroom#4980: CR-only frames in the first-event reader and in the
// reply editor (which rewrites model/usage in passthrough SSE frames).
func TestProbe4980CROnlyFramesAtHTTPLayer(t *testing.T) {
	frames := ": ping\r\rdata: {\"type\":\"response.failed\",\"model\":\"orig\"}\r\rdata: {\"n\":2,\"model\":\"orig\"}\r\r"
	head := firstSSEEvent(iotest.OneByteReader(strings.NewReader(frames)), 64<<10)
	t.Logf("firstSSEEvent CR-only read %d/%d bytes: %q", len(head), len(frames), head)
	if string(head) == frames || !strings.Contains(string(head), "response.failed") || strings.Contains(string(head), `"n":2`) {
		t.Errorf("RED: firstSSEEvent consumed the whole CR-only stream instead of stopping at the first real event")
	}

	rec := httptest.NewRecorder()
	e, done := newReplyEditor(rec, "wanted", "orig", false, nil)
	e.Header().Set("Content-Type", "text/event-stream")
	e.WriteHeader(http.StatusOK)
	for i := 0; i < len(frames); i++ {
		if _, err := e.Write([]byte{frames[i]}); err != nil {
			t.Fatalf("write: %v", err)
		}
	}
	done()
	out := rec.Body.String()
	t.Logf("reply editor CR-only output: %q", out)
	if n := strings.Count(out, `"model":"wanted"`); n != 2 {
		t.Errorf("RED: reply editor rewrote %d/2 model fields in CR-only frames", n)
	}
}

type probeCutBody struct{ done bool }

func (r *probeCutBody) Read(p []byte) (int, error) {
	if r.done {
		return 0, io.ErrUnexpectedEOF
	}
	r.done = true
	return copy(p, "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\"}}\n\n"+
		"event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"partial\"}}\n\n"), nil
}

// Probe for bifrost#10617: passthrough relay with an upstream cut before
// message_stop must not look like a completed stream to the caller.
func TestProbe10617PassthroughCutLooksComplete(t *testing.T) {
	rec := httptest.NewRecorder()
	resp := &http.Response{StatusCode: http.StatusOK, Header: http.Header{"Content-Type": []string{"text/event-stream"}}, Body: io.NopCloser(&probeCutBody{})}
	body, clientErr, upstreamErr := streamBody(rec, resp, nil)
	t.Logf("streamBody: status=%d body=%q clientErr=%v upstreamErr=%v", rec.Code, body, clientErr, upstreamErr)
	if upstreamErr == nil {
		t.Fatalf("probe setup failed: cut was not reported upstream")
	}
	if rec.Code != http.StatusOK {
		t.Fatalf("status changed after headers: %d", rec.Code)
	}
	if strings.Contains(rec.Body.String(), "message_stop") || strings.Contains(rec.Body.String(), "error") {
		t.Logf("a terminal marker was present; no defect reproduced")
		return
	}
	t.Errorf("RED: truncated passthrough returned 200 with no terminal error event: %q", rec.Body.String())
}

// Control: the chat upstream cut path is expected to surface the read error.
func TestProbe10617ChatRelayCarriesCutError(t *testing.T) {
	a := &api{}
	if err := a.toChatChunks(&bufFlusher{}, &cutReader{}, "", translate.Reply{}); err == nil {
		t.Errorf("chat relay cut reported clean end")
	}
}
