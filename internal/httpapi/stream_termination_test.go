package httpapi

import (
	"io"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
)

// cutAfterReader yields the whole payload once, then the given error.
type cutAfterReader struct {
	payload string
	err     error
	done    bool
}

func (r *cutAfterReader) Read(p []byte) (int, error) {
	if r.done {
		return 0, r.err
	}
	r.done = true
	return copy(p, r.payload), nil
}

func terminationResponse(body io.Reader) *http.Response {
	return &http.Response{
		StatusCode: http.StatusOK,
		Header:     http.Header{"Content-Type": []string{"text/event-stream"}},
		Body:       io.NopCloser(body),
	}
}

// Bifrost's original case: a Responses stream that ends at a clean EOF
// without response.completed must not look complete to the caller.
func TestStreamBodyPlainEOFWithoutTerminalReportsCut(t *testing.T) {
	const src = "event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_1\",\"model\":\"m\"}}\n\n"
	rec := httptest.NewRecorder()
	body, clientErr, upstreamErr := streamBody(rec, terminationResponse(strings.NewReader(src)), nil)
	t.Logf("plain EOF: body=%q clientErr=%v upstreamErr=%v", body, clientErr, upstreamErr)
	if !strings.Contains(rec.Body.String(), "event: error") {
		t.Errorf("RED: clean EOF without a terminal event was silent")
	}
}

// A cut in the middle of a line leaves a partial frame in the reply editor.
// The injected error must start at its own delimiter boundary.
func TestStreamBodyMidlineCutKeepsErrorAtFrameBoundary(t *testing.T) {
	const partial = "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"partial\"},\"model\":\"orig\""
	rec := httptest.NewRecorder()
	e, done := newReplyEditor(rec, "wanted", "orig", false, nil)
	e.Header().Set("Content-Type", "text/event-stream")
	e.WriteHeader(http.StatusOK)
	body, clientErr, upstreamErr := streamBody(e, terminationResponse(&cutAfterReader{payload: partial, err: io.ErrUnexpectedEOF}), nil)
	done()
	out := rec.Body.String()
	t.Logf("midline cut: body=%q clientErr=%v upstreamErr=%v", body, clientErr, upstreamErr)
	if !strings.Contains(out, `"model":"wanted"`) {
		t.Errorf("RED: partial frame was not rewritten: %q", out)
	}
	if !strings.Contains(out, "\n\nevent: error\n") {
		t.Errorf("RED: injected error merged into a malformed frame: %q", out)
	}
}

// Once a protocol terminal has been observed, a later read error is just a
// closed connection, not an incomplete answer.
func TestStreamBodyTerminalBeforeReadErrorDoesNotInjectError(t *testing.T) {
	cases := map[string]string{
		"anthropic message_stop": "event: message_start\ndata: {\"type\":\"message_start\"}\n\n" +
			"event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
		"chat DONE": "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n" +
			"data: [DONE]\n\n",
		"responses completed": "event: response.created\ndata: {\"type\":\"response.created\"}\n\n" +
			"event: response.completed\ndata: {\"type\":\"response.completed\"}\n\n",
		"responses failed":     "event: response.failed\ndata: {\"type\":\"response.failed\",\"response\":{\"status\":\"failed\"}}\n\n",
		"responses incomplete": "event: response.incomplete\ndata: {\"type\":\"response.incomplete\",\"response\":{\"status\":\"incomplete\"}}\n\n",
	}
	for name, src := range cases {
		t.Run(name, func(t *testing.T) {
			rec := httptest.NewRecorder()
			_, _, upstreamErr := streamBody(rec, terminationResponse(&cutAfterReader{payload: src, err: io.ErrUnexpectedEOF}), nil)
			if upstreamErr == nil {
				t.Fatalf("cut was not reported upstream")
			}
			if strings.Contains(rec.Body.String(), "event: error") {
				t.Errorf("RED: spurious error after a terminal marker: %q", rec.Body.String())
			}
		})
	}
}

// Arbitrary SSE is not one of the recognized protocols: a clean EOF there is
// left exactly as the provider sent it.
func TestStreamBodyPlainEOFArbitrarySSEUntouched(t *testing.T) {
	const src = "data: {\"n\":1}\n\n"
	rec := httptest.NewRecorder()
	streamBody(rec, terminationResponse(strings.NewReader(src)), nil)
	if got := rec.Body.String(); got != src {
		t.Errorf("arbitrary SSE changed: %q, want %q", got, src)
	}
}

// Bifrost's central case with a clean EOF: an Anthropic stream cut mid-line
// must still report the cut, even through a bare writer with no editor
// pending to close the partial frame.
func TestStreamBodyAnthropicCleanEOFMidlineRawWriter(t *testing.T) {
	const partial = "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"partial\"}"
	rec := httptest.NewRecorder()
	body, clientErr, upstreamErr := streamBody(rec, terminationResponse(strings.NewReader(partial)), nil)
	out := rec.Body.String()
	t.Logf("raw clean-EOF cut: body=%q clientErr=%v upstreamErr=%v", body, clientErr, upstreamErr)
	if !strings.Contains(out, "\n\nevent: error\n") {
		t.Errorf("RED: bare writer cut was not closed before the error: %q", out)
	}
	if upstreamErr != io.ErrUnexpectedEOF {
		t.Errorf("RED: clean cut reported as %v, want io.ErrUnexpectedEOF", upstreamErr)
	}
}

// The same clean-EOF cut through a rewriting editor: the partial frame keeps
// its rewrite and the injected error starts at its own delimiter.
func TestStreamBodyAnthropicCleanEOFMidlineWithEditor(t *testing.T) {
	const partial = "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"partial\"},\"model\":\"orig\""
	rec := httptest.NewRecorder()
	e, done := newReplyEditor(rec, "wanted", "orig", false, nil)
	e.Header().Set("Content-Type", "text/event-stream")
	e.WriteHeader(http.StatusOK)
	streamBody(e, terminationResponse(strings.NewReader(partial)), nil)
	done()
	out := rec.Body.String()
	t.Logf("editor clean-EOF cut: body=%q", out)
	if !strings.Contains(out, `"model":"wanted"`) || !strings.Contains(out, "\n\nevent: error\n") {
		t.Errorf("RED: editor cut boundary or rewrite wrong: %q", out)
	}
}

// A bare event: line with no data line is not a finished SSE event.
func TestStreamBodyTerminalHeaderWithoutDataDoesNotSuppressError(t *testing.T) {
	const src = "event: message_start\ndata: {\"type\":\"message_start\"}\n\nevent: message_stop\n\n"
	rec := httptest.NewRecorder()
	streamBody(rec, terminationResponse(strings.NewReader(src)), nil)
	if !strings.Contains(rec.Body.String(), "event: error") {
		t.Errorf("RED: lone event header treated as a terminal: %q", rec.Body.String())
	}
}

func TestStreamBodyUnclosedDONEIsNotTerminal(t *testing.T) {
	const src = "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\ndata: [DONE]\n"
	rec := httptest.NewRecorder()
	streamBody(rec, terminationResponse(strings.NewReader(src)), nil)
	if !strings.Contains(rec.Body.String(), "event: error") {
		t.Fatal("unclosed DONE frame suppressed truncation error")
	}
}

// A nested tool argument carrying a terminal-looking type is not a terminal.
func TestStreamBodyNestedToolJSONDoesNotCountAsTerminal(t *testing.T) {
	const src = "event: message_start\ndata: {\"type\":\"message_start\"}\n\n" +
		"event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"delta\":{\"tool_use\":{\"type\":\"message_stop\"}}}\n\n"
	rec := httptest.NewRecorder()
	streamBody(rec, terminationResponse(strings.NewReader(src)), nil)
	if !strings.Contains(rec.Body.String(), "event: error") {
		t.Errorf("RED: nested tool JSON spoofed a terminal: %q", rec.Body.String())
	}
}

// A complete stream whose last frame ends with a CR-only delimiter must not be
// mistaken for a cut. watch holds a trailing lone CR until more bytes arrive;
// at EOF that delimiter has to be resolved before the tail is inspected.
func TestStreamBodyFinalDelimiterAtEOFIsNotACut(t *testing.T) {
	cases := map[string]string{
		"anthropic CRLF terminal": "event: message_start\r\ndata: {\"type\":\"message_start\"}\r\n\r\n" +
			"event: message_stop\r\ndata: {\"type\":\"message_stop\"}\r\n\r\n",
		"anthropic CR-only terminal": "event: message_start\rdata: {\"type\":\"message_start\"}\r\r" +
			"event: content_block_delta\rdata: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}\r\r" +
			"event: message_stop\rdata: {\"type\":\"message_stop\"}\r\r",
		"responses CR-only terminal": "event: response.created\rdata: {\"type\":\"response.created\"}\r\r" +
			"event: response.completed\rdata: {\"type\":\"response.completed\"}\r\r",
		"chat CR-only DONE": "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\r\r" +
			"data: [DONE]\r\r",
	}
	for name, src := range cases {
		t.Run(name, func(t *testing.T) {
			rec := httptest.NewRecorder()
			_, _, upstreamErr := streamBody(rec, terminationResponse(strings.NewReader(src)), nil)
			if upstreamErr != nil {
				t.Errorf("complete stream reported as a cut: %v", upstreamErr)
			}
			if got := rec.Body.String(); got != src {
				t.Errorf("complete stream changed: %q, want %q", got, src)
			}
		})
	}
}
