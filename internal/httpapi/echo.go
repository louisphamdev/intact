package httpapi

import (
	"bytes"
	"encoding/json"
	"net/http"
	"regexp"
	"strings"
)

// replyEditor edits an answer on its way to the caller, and nothing else about
// it. It puts back the model id the caller sent, because intact removed its
// provider prefix on the way in, and it takes out usage that intact asked for
// on the caller's behalf. The usage tap reads the upstream bytes before this
// writer, so the counter still sees everything.
type replyEditor struct {
	http.ResponseWriter
	model     []byte // the caller's model id as a JSON string, nil for no change
	dropUsage bool
	// names maps a tool name intact shortened back to the caller's, as JSON strings.
	names   [][2][]byte
	stream  bool
	off     bool // an encoded body passes through as it came
	pending []byte
}

var (
	modelField = regexp.MustCompile(`"model"\s*:\s*"(?:[^"\\]|\\.)*"`)
	nullUsage  = regexp.MustCompile(`,\s*"usage"\s*:\s*null|"usage"\s*:\s*null\s*,?`)
)

// findFrameEnd returns the bounds of the first blank line of an SSE frame:
// from the first line break of the pair to the end of the second. CR, LF and
// CRLF are line breaks, and a CRLF counts as one. A trailing lone CR is not a
// break until final, so a CRLF split across writes is never read as two.
func findFrameEnd(b []byte, final bool) []int {
	s, e, ok := frameEndAt(b, final)
	if !ok {
		return nil
	}
	return []int{s, e}
}

// frameEndAt is the allocation-free form used by the streaming watcher.
func frameEndAt(b []byte, final bool) (start, end int, ok bool) {
	lineStart, prev := 0, -1
	for i := 0; i < len(b); {
		if b[i] != '\r' && b[i] != '\n' {
			i++
			continue
		}
		at := i
		if b[i] == '\r' {
			if i+1 == len(b) && !final {
				return 0, 0, false
			}
			if i+1 < len(b) && b[i+1] == '\n' {
				i += 2
			} else {
				i++
			}
		} else {
			i++
		}
		if at == lineStart && prev >= 0 {
			return prev, i, true
		}
		prev, lineStart = at, i
	}
	return 0, 0, false
}

// sseLines splits an SSE fragment on CR, LF or CRLF, counting a CRLF once.
func sseLines(b []byte) [][]byte {
	var out [][]byte
	for len(b) > 0 {
		i := bytes.IndexAny(b, "\r\n")
		if i < 0 {
			return append(out, b)
		}
		out = append(out, b[:i])
		sep := b[i]
		b = b[i+1:]
		if sep == '\r' && len(b) > 0 && b[0] == '\n' {
			b = b[1:]
		}
	}
	return out
}

// newReplyEditor returns w itself when there is nothing to edit.
func newReplyEditor(w http.ResponseWriter, callerModel, upstreamModel string, dropUsage bool, names map[string]string) (http.ResponseWriter, func()) {
	e := &replyEditor{ResponseWriter: w, dropUsage: dropUsage}
	if callerModel != "" && callerModel != upstreamModel {
		e.model, _ = json.Marshal(callerModel)
	}
	for short, long := range names {
		from, _ := json.Marshal(short)
		to, _ := json.Marshal(long)
		e.names = append(e.names, [2][]byte{from, to})
	}
	if e.model == nil && !dropUsage && len(e.names) == 0 {
		return w, func() {}
	}
	return e, e.finish
}

func (e *replyEditor) Unwrap() http.ResponseWriter { return e.ResponseWriter }

func (e *replyEditor) WriteHeader(code int) {
	h := e.Header()
	if h.Get("Content-Encoding") != "" {
		e.off = true
	} else {
		e.stream = strings.Contains(h.Get("Content-Type"), "event-stream")
		h.Del("Content-Length")
	}
	e.ResponseWriter.WriteHeader(code)
}

func (e *replyEditor) Write(p []byte) (int, error) {
	if e.off {
		return e.ResponseWriter.Write(p)
	}
	e.pending = append(e.pending, p...)
	if !e.stream {
		return len(p), nil
	}
	for {
		loc := findFrameEnd(e.pending, false)
		if loc == nil {
			return len(p), nil
		}
		frame := e.pending[:loc[1]]
		e.pending = e.pending[loc[1]:]
		if out := e.frame(frame); len(out) > 0 {
			if _, err := e.ResponseWriter.Write(out); err != nil {
				return 0, err
			}
		}
	}
}

// Flush sends whole frames only; a half frame waits for the rest of itself.
func (e *replyEditor) Flush() {
	_ = http.NewResponseController(e.ResponseWriter).Flush()
}

// endPending closes a partial frame held by the editor so a frame written
// after it starts at its own SSE delimiter. The tail is malformed by
// definition; it is rewritten and closed rather than swallowing the next
// frame.
func (e *replyEditor) endPending() {
	if len(e.pending) == 0 {
		return
	}
	out := e.pending
	e.pending = nil
	if e.stream {
		out = e.frame(out)
		if len(out) > 0 {
			out = append(out, '\n', '\n')
		}
	}
	if len(out) > 0 {
		e.ResponseWriter.Write(out)
	}
	e.Flush()
}

func (e *replyEditor) finish() {
	for len(e.pending) > 0 {
		out := e.pending
		e.pending = nil
		if e.stream {
			if loc := findFrameEnd(out, true); loc != nil {
				e.pending = out[loc[1]:]
				out = out[:loc[1]]
			}
			out = e.frame(out)
		} else {
			out = e.setModel(out)
		}
		if len(out) > 0 {
			e.ResponseWriter.Write(out)
		}
	}
	e.Flush()
}

// frame edits one SSE frame; nil drops it.
func (e *replyEditor) frame(f []byte) []byte {
	if e.dropUsage && bytes.Contains(f, []byte(`"usage"`)) {
		if usageOnly(f) {
			return nil
		}
		f = nullUsage.ReplaceAll(f, nil)
	}
	return e.setModel(f)
}

// setModel replaces the first model value, the top-level one in every shape
// intact relays. A "model" inside a string is escaped and never matches.
func (e *replyEditor) setModel(b []byte) []byte {
	for _, n := range e.names {
		b = bytes.ReplaceAll(b, n[0], n[1])
	}
	if e.model == nil {
		return b
	}
	loc := modelField.FindIndex(b)
	if loc == nil {
		return b
	}
	out := make([]byte, 0, len(b)+len(e.model))
	out = append(out, b[:loc[0]]...)
	out = append(out, `"model":`...)
	out = append(out, e.model...)
	return append(out, b[loc[1]:]...)
}

// usageOnly reports the chunk that carries usage and no choice.
func usageOnly(frame []byte) bool {
	for _, line := range sseLines(frame) {
		line = bytes.TrimSpace(line)
		if !bytes.HasPrefix(line, []byte("data:")) {
			continue
		}
		var c struct {
			Choices []json.RawMessage `json:"choices"`
			Usage   json.RawMessage   `json:"usage"`
		}
		if json.Unmarshal(bytes.TrimSpace(line[len("data:"):]), &c) != nil {
			return false
		}
		return len(c.Choices) == 0 && len(c.Usage) > 0 && string(c.Usage) != "null"
	}
	return false
}

// withUsage asks a Chat Completions stream for its usage, so intact can count
// it; it reports whether it changed the body. Only the stream_options value is
// rewritten, every other byte stays as the caller sent it.
func withUsage(body []byte) ([]byte, bool) {
	var in struct {
		Stream        bool `json:"stream"`
		StreamOptions *struct {
			IncludeUsage bool `json:"include_usage"`
		} `json:"stream_options"`
	}
	if json.Unmarshal(body, &in) != nil || !in.Stream {
		return body, false
	}
	if in.StreamOptions != nil && in.StreamOptions.IncludeUsage {
		return body, false
	}
	start, end, err := topLevelValue(body, "stream_options")
	if err != nil {
		i := bytes.IndexByte(body, '{')
		if i < 0 {
			return body, false
		}
		out := append([]byte{}, body[:i+1]...)
		out = append(out, `"stream_options":{"include_usage":true}`...)
		if rest := bytes.TrimSpace(body[i+1:]); len(rest) > 0 && rest[0] != '}' {
			out = append(out, ',')
		}
		return append(out, body[i+1:]...), true
	}
	var opts map[string]json.RawMessage
	if json.Unmarshal(body[start:end], &opts) != nil || opts == nil {
		opts = map[string]json.RawMessage{}
	}
	opts["include_usage"] = json.RawMessage("true")
	val, _ := json.Marshal(opts)
	out := append([]byte{}, body[:start]...)
	out = append(out, val...)
	return append(out, body[end:]...), true
}
