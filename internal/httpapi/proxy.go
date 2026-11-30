package httpapi

import (
	"bytes"
	"compress/gzip"
	"crypto/rand"
	"crypto/sha256"
	"encoding/base64"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"log"
	"net/http"
	"strings"
	"time"

	"github.com/louisphamdev/intact/internal/contract"
	"github.com/louisphamdev/intact/internal/drift"
	"github.com/louisphamdev/intact/internal/filter"
	"github.com/louisphamdev/intact/internal/provider"
	"github.com/louisphamdev/intact/internal/store"
	"github.com/louisphamdev/intact/internal/usage"
)

// The tap keeps a bounded copy of one response to read the token counts. A
// stream carries its usage at the tail (OpenAI's final chunk, Anthropic's
// message_delta) while Anthropic's input count sits near the head, so the tap
// keeps both ends and drops the middle. This bounds memory on a large stream.
var (
	usageTapHeadLimit = 1 << 20
	usageTapTailLimit = 256 << 10
)

// hopByHop headers belong to a single transport hop and must not be forwarded.
var hopByHop = map[string]bool{
	"Connection":          true,
	"Keep-Alive":          true,
	"Proxy-Authenticate":  true,
	"Proxy-Authorization": true,
	"Te":                  true,
	"Trailer":             true,
	"Transfer-Encoding":   true,
	"Upgrade":             true,
}

// proxyAdded reports a header that a proxy in front of intact adds (cloudflared,
// a load balancer) or a browser carries: it names the person behind the
// request, so it never reaches a provider.
func proxyAdded(k string) bool {
	switch k {
	case "Cdn-Loop", "Forwarded", "X-Real-Ip", "True-Client-Ip", "Cookie":
		return true
	}
	return strings.HasPrefix(k, "Cf-") || strings.HasPrefix(k, "X-Forwarded-")
}

// newOutbound builds the upstream request for one connection: the target URL,
// the caller's headers minus this hop's, the provider identity and defaults, and
// the stored credential. Accept-Encoding is forced to identity so the usage tap
// always reads plain bytes.
func (a *api) newOutbound(r *http.Request, p provider.Provider, providerID, path, secret string, body io.Reader) (*http.Request, error) {
	base := p.BaseURL
	if over, ok := a.baseOverride[provider.Base(providerID)]; ok {
		base = over
	}
	target := base + "/" + path
	if r.URL.RawQuery != "" {
		target += "?" + r.URL.RawQuery
	}
	out, err := http.NewRequestWithContext(r.Context(), r.Method, target, body)
	if err != nil {
		return nil, err
	}
	for k, vs := range r.Header {
		// Authorization and X-Api-Key carry intact's own token, which must never
		// reach a provider; the account's credential replaces them below.
		if hopByHop[k] || proxyAdded(k) || k == "Authorization" || k == "X-Api-Key" || k == "Host" || k == "Accept-Encoding" || strings.EqualFold(k, "X-Intact-Trace") {
			continue
		}
		for _, v := range vs {
			out.Header.Add(k, v)
		}
	}
	out.Header.Set("Accept-Encoding", "identity")
	if p.Bifrost(r.Header.Get("User-Agent")) {
		// Bifrost: the provider's own client keeps its headers; only the credential changes.
		// An empty list is no header at all, or the request carries a header its client never sends.
		if beta := withBetas(strings.Join(out.Header.Values("Anthropic-Beta"), ","), p.CredentialBeta); beta != "" {
			out.Header.Set("Anthropic-Beta", beta)
		}
		if p.AuthHeader != "" {
			out.Header.Set(p.AuthHeader, p.AuthPrefix+secret)
		}
		return out, nil
	}
	for k, v := range p.Defaults {
		if out.Header.Get(k) == "" {
			out.Header.Set(k, v)
		}
	}
	// A caller's own beta list keeps the default out, but not what the credential needs.
	if len(p.CredentialBeta) > 0 {
		out.Header.Set("Anthropic-Beta", withBetas(strings.Join(out.Header.Values("Anthropic-Beta"), ","), p.CredentialBeta))
	}
	if p.RequestIDHeader != "" {
		out.Header.Set(p.RequestIDHeader, newRequestID())
	}
	if p.AccountHeader != "" {
		if id := chatgptAccountID(secret); id != "" {
			out.Header.Set(p.AccountHeader, id)
		}
	}
	if p.SessionHeader != "" && out.Header.Get(p.SessionHeader) == "" {
		out.Header.Set(p.SessionHeader, sessionFor(providerID, secret))
	}
	// Header filters run after the defaults, so they can drop them; the credential
	// itself is never dropped.
	for _, h := range filter.Headers(a.rulesFor(providerID)) {
		if h != http.CanonicalHeaderKey(p.AuthHeader) {
			out.Header.Del(h)
		}
	}
	// Provider identity is pinned: it wins over caller headers and header filters.
	// Re-apply it last, immediately before the request is sent.
	for k, v := range p.Identity {
		out.Header.Set(k, v)
	}
	if p.AuthHeader != "" {
		out.Header.Set(p.AuthHeader, p.AuthPrefix+secret)
	}
	return out, nil
}

// fitLongContextBeta drops the 1M-context beta for a model whose window, from
// the provider's model list, is smaller: Anthropic refuses the whole request
// for it. An unknown window keeps the flag.
func (a *api) fitLongContextBeta(out *http.Request, providerID string, body []byte) {
	beta := out.Header.Get("Anthropic-Beta")
	if !strings.Contains(beta, "context-1m-") {
		return
	}
	model, _ := bodyModel(body)
	a.cat.mu.Lock()
	input := a.cat.m[providerID].info[model].Input
	a.cat.mu.Unlock()
	if input == 0 || input >= 1_000_000 {
		return
	}
	var keep []string
	for _, b := range strings.Split(beta, ",") {
		if !strings.HasPrefix(strings.TrimSpace(b), "context-1m-") {
			keep = append(keep, b)
		}
	}
	out.Header.Set("Anthropic-Beta", strings.Join(keep, ","))
}

// withBetas adds the values a list lacks, keeping the caller's order and dropping empty entries.
func withBetas(list string, need []string) string {
	have := map[string]bool{}
	var out []string
	for _, b := range strings.Split(list, ",") {
		if b = strings.TrimSpace(b); b != "" {
			have[b] = true
			out = append(out, b)
		}
	}
	for _, b := range need {
		if !have[b] {
			have[b] = true
			out = append(out, b)
		}
	}
	return strings.Join(out, ",")
}

// relayObserved relays a passthrough answer and shows it to the drift observer.
func (a *api) relayObserved(w http.ResponseWriter, resp *http.Response, connID, provider, path, served string, cap *contract.Capture) {
	a.rate.capture(connID, resp.Header)
	for k, vs := range resp.Header {
		if hopByHop[k] {
			continue
		}
		copyHeader(w.Header(), k, vs)
	}
	w.WriteHeader(resp.StatusCode)
	tapped, clientErr, upstreamErr := streamBody(w, resp, cap)
	if cap != nil {
		close(cap.ProducerDone)
		isSSE := isEventStream(resp, tapped)
		_ = cap.Seal(isSSE, clientErr, upstreamErr)
	}
	a.recordUsage(connID, keyIDOf(resp), served, tapped, resp.Header.Get("Content-Encoding"))
	a.traceCache(resp, connID, served, tapped, resp.Header.Get("Content-Encoding"))
	if resp.StatusCode < 300 && resp.Header.Get("Content-Encoding") == "" && watched(provider) {
		a.drift.Observe(drift.Response, provider, path, tapped, isEventStream(resp, tapped))
	}
}

// isEventStream tells a stream from a whole body, by header or by content
// (Codex labels its stream application/json).
func isEventStream(resp *http.Response, body []byte) bool {
	if strings.Contains(resp.Header.Get("Content-Type"), "event-stream") {
		return true
	}
	return bytes.HasPrefix(body, []byte("event:")) || bytes.HasPrefix(body, []byte("data:"))
}

// recordUsage reads the token counts out of a response the proxy already sent
// and folds them into the daily counter. It never changes what the caller
// received, and a body with no usage adds no row. The row carries served, the
// model intact routed, because a provider may answer under a variant name.
//
// A client that sends Accept-Encoding: gzip gets a gzip body that Go does not
// auto-decompress, so the tap holds compressed bytes. The counter decompresses
// its own copy; the caller still gets the original bytes untouched.
func (a *api) recordUsage(connID, keyID, served string, body []byte, contentEncoding string) {
	if contentEncoding == "gzip" {
		if plain, err := gunzip(body); err == nil {
			body = plain
		} else {
			return
		}
	}
	c := usage.Parse(body)
	if !c.Found {
		return
	}
	if served != "" {
		c.Model = served
	}
	day := usageDay(time.Now())
	// A failure must not affect the request the caller already has; the counter
	// is a convenience, not part of the proxy contract. Log it so a store fault
	// (a lock, a full disk) is visible instead of losing counts in silence.
	if err := a.store.AddUsage(day, connID, c.Model, c.InputTokens, c.OutputTokens, c.CachedTokens); err != nil {
		log.Printf("record usage for connection %s: %v", connID, err)
	}
	if keyID != "" {
		if err := a.store.AddKeyUsage(day, keyID, c.Model, c.InputTokens, c.OutputTokens, c.CachedTokens); err != nil {
			log.Printf("record usage for api key %s: %v", keyID, err)
		}
	}
}

// gunzip decompresses a gzip body, bounded so a hostile stream cannot exhaust
// memory through the tap.
func gunzip(b []byte) ([]byte, error) {
	zr, err := gzip.NewReader(bytes.NewReader(b))
	if err != nil {
		return nil, err
	}
	defer zr.Close()
	return io.ReadAll(io.LimitReader(zr, int64(usageTapHeadLimit+usageTapTailLimit)))
}

// streamBody copies the upstream body to the caller and flushes each chunk as it
// arrives. A plain io.Copy would let the server buffer, which holds a streamed
// response until the upstream finishes and breaks every SSE client.
//
// It returns a bounded copy of the body so the usage counter can be read without
// a second upstream call. The tap only reads; the caller's bytes are written
// first and are never altered by it.
func streamBody(w http.ResponseWriter, resp *http.Response, cap *contract.Capture) ([]byte, error, error) {
	rc := http.NewResponseController(w)
	tap := &respTap{headLimit: usageTapHeadLimit, tailLimit: usageTapTailLimit}
	buf := make([]byte, 32*1024)
	var clientErr, upstreamErr error
	for {
		n, readErr := resp.Body.Read(buf)
		if n > 0 {
			if cap != nil {
				cap.WriteResp(buf[:n])
			}
			if _, writeErr := w.Write(buf[:n]); writeErr != nil {
				clientErr = writeErr
				return tap.bytes(), clientErr, upstreamErr
			}
			tap.write(buf[:n])
			// A flush failure only means this writer cannot flush; keep copying.
			_ = rc.Flush()
		}
		if readErr != nil {
			clean := errors.Is(readErr, io.EOF)
			if !clean {
				upstreamErr = readErr
				log.Printf("upstream stream ended early: %v", readErr)
			}
			// Even a partial frame left at EOF can name the protocol, so the
			// tail is inspected before deciding. A terminal is only taken
			// from a frame closed by a delimiter.
			tap.notePartial()
			if isEventStream(resp, tap.bytes()) && tap.protocol && !tap.terminal {
				if clean {
					upstreamErr = io.ErrUnexpectedEOF
				}
				msg := "upstream stream ended early: " + upstreamErr.Error()
				if clean {
					msg = "upstream stream ended without a terminal event"
				}
				b, _ := json.Marshal(map[string]any{
					"type":  "error",
					"error": map[string]string{"type": "api_error", "message": msg},
				})
				frame := append([]byte("event: error\ndata: "), b...)
				frame = append(frame, '\n', '\n')
				// A bare writer has no buffered frame to close; start the
				// error at a delimiter anyway so it is not glued to the tail.
				if !flushPending(w) {
					frame = append([]byte("\n\n"), frame...)
				}
				if _, writeErr := w.Write(frame); writeErr != nil {
					clientErr = writeErr
				} else {
					_ = rc.Flush()
					tap.inject(frame)
				}
			}
			return tap.bytes(), clientErr, upstreamErr
		}
	}
}

// flushPending closes a half frame held by a reply editor so a frame written
// after it starts at its own SSE delimiter instead of being merged into the
// malformed tail. Other wrappers are transparent.
func flushPending(w http.ResponseWriter) bool {
	for cw := w; cw != nil; {
		if f, ok := cw.(interface{ endPending() }); ok {
			f.endPending()
			return true
		}
		u, ok := cw.(interface{ Unwrap() http.ResponseWriter })
		if !ok {
			return false
		}
		cw = u.Unwrap()
	}
	return false
}

// respTap keeps the head and the tail of a response and drops the middle. Usage
// lives at one end or the other, so both ends together carry it while memory
// stays bounded to headLimit + tailLimit.
type respTap struct {
	head      bytes.Buffer
	tail      []byte
	headLimit int
	tailLimit int
	total     int
	// watchLine holds the bytes since the last frame boundary. protocol is
	// set for frames intact recognizes; terminal only for a frame closed by
	// a delimiter, so a bare "event:" line cannot fake completion.
	watchLine []byte
	protocol  bool
	terminal  bool
}

const sseWatchLimit = 16 << 10

func (t *respTap) write(p []byte) { t.record(p, true) }

// inject records bytes the proxy added itself; they are not upstream events
// and must not change what the watcher believes about the stream.
func (t *respTap) inject(p []byte) { t.record(p, false) }

func (t *respTap) record(p []byte, watch bool) {
	t.total += len(p)
	if room := t.headLimit - t.head.Len(); room > 0 {
		if room >= len(p) {
			t.head.Write(p)
		} else {
			t.head.Write(p[:room])
		}
	}
	t.tail = append(t.tail, p...)
	if len(t.tail) > t.tailLimit {
		t.tail = t.tail[len(t.tail)-t.tailLimit:]
	}
	if watch {
		t.watch(p)
	}
}

// watch scans complete SSE frames as they arrive. It keeps only the unclosed
// tail and reuses its buffer, so long streams cost no per-frame allocations.
func (t *respTap) watch(p []byte) {
	t.watchLine = append(t.watchLine, p...)
	consumed := 0
	for {
		start, end, ok := frameEndAt(t.watchLine[consumed:], false)
		if !ok {
			break
		}
		t.noteFrame(t.watchLine[consumed:consumed+start], true)
		consumed += end
	}
	if consumed > 0 {
		n := copy(t.watchLine, t.watchLine[consumed:])
		t.watchLine = t.watchLine[:n]
	}
	if len(t.watchLine) > sseWatchLimit {
		n := copy(t.watchLine, t.watchLine[len(t.watchLine)-sseWatchLimit:])
		t.watchLine = t.watchLine[:n]
	}
}

// notePartial recognizes a protocol in the tail left at EOF. A trailing lone CR
// is held back while bytes are still arriving, so at EOF the delimiters it may
// have completed are resolved first: a frame closed by one is a finished event
// and may carry a terminal. Only what remains unclosed is a partial frame.
func (t *respTap) notePartial() {
	for len(t.watchLine) > 0 {
		start, end, ok := frameEndAt(t.watchLine, true)
		if !ok {
			break
		}
		t.noteFrame(t.watchLine[:start], true)
		n := copy(t.watchLine, t.watchLine[end:])
		t.watchLine = t.watchLine[:n]
	}
	if len(t.watchLine) > 0 {
		t.noteFrame(t.watchLine, false)
	}
}

// noteFrame reads one SSE frame. Only top-level JSON fields are examined, so
// a tool argument containing {"type":"message_stop"} cannot fake completion.
func (t *respTap) noteFrame(frame []byte, closed bool) {
	var event string
	var data [][]byte
	for _, line := range sseLines(frame) {
		line = bytes.TrimSpace(line)
		switch {
		case bytes.HasPrefix(line, []byte("event:")):
			event = string(bytes.TrimSpace(line[len("event:"):]))
		case bytes.HasPrefix(line, []byte("data:")):
			data = append(data, bytes.TrimSpace(line[len("data:"):]))
		}
	}
	if len(data) == 0 {
		return // a lone event: header is not a finished event
	}
	for _, d := range data {
		if bytes.Equal(d, []byte("[DONE]")) {
			t.protocol = true
			if closed {
				t.terminal = true
			}
			return
		}
	}
	var top map[string]json.RawMessage
	if json.Unmarshal(bytes.Join(data, []byte("\n")), &top) == nil {
		if _, ok := top["choices"]; ok {
			t.protocol = true
		}
		if raw, ok := top["type"]; ok {
			var typ string
			if json.Unmarshal(raw, &typ) == nil {
				t.noteType(typ, closed)
			}
		}
	}
	t.noteType(event, closed)
}

func (t *respTap) noteType(name string, closed bool) {
	switch name {
	case "message_start", "message_delta", "content_block_start", "content_block_delta", "message_stop",
		"response.created", "response.in_progress", "response.output_item.added", "response.output_item.done",
		"response.completed", "response.failed", "response.incomplete", "error":
		t.protocol = true
	}
	if closed {
		switch name {
		case "message_stop", "response.completed", "response.failed", "response.incomplete", "error":
			t.terminal = true
		}
	}
}

// bytes returns the captured body. When the response fit inside the head, that
// is the whole body. Otherwise it joins head and tail with a newline; a line
// split across the gap fails to parse and is skipped, which is harmless because
// usage is a whole line at one end.
func (t *respTap) bytes() []byte {
	if t.total <= t.headLimit {
		return t.head.Bytes()
	}
	out := make([]byte, 0, t.head.Len()+1+len(t.tail))
	out = append(out, t.head.Bytes()...)
	out = append(out, '\n')
	out = append(out, t.tail...)
	return out
}

// writeError replies with a JSON body that never names a credential; on /v1
// in the caller's API envelope.
func writeError(w http.ResponseWriter, status int, msg string) {
	writeAPIError(w, status, "", "", msg)
}

func writeLegacyError(w http.ResponseWriter, status int, msg string) {
	w.Header().Set("Content-Type", "application/json")
	w.WriteHeader(status)
	b, _ := json.Marshal(map[string]string{"error": msg})
	w.Write(b)
}

func (a *api) connection(id string) (store.Connection, error) {
	list, err := a.store.ListConnections()
	if err != nil {
		return store.Connection{}, err
	}
	for _, c := range list {
		if c.ID == id {
			return c, nil
		}
	}
	return store.Connection{}, errors.New("not found")
}

// newRequestID returns a random UUIDv4 for a per-request id header.
func newRequestID() string {
	b := make([]byte, 16)
	rand.Read(b)
	b[6] = b[6]&0x0f | 0x40
	b[8] = b[8]&0x3f | 0x80
	return fmt.Sprintf("%x-%x-%x-%x-%x", b[0:4], b[4:6], b[6:8], b[8:10], b[10:])
}

// chatgptAccountID reads the ChatGPT account id from an OpenAI access token,
// a JWT whose "https://api.openai.com/auth" claim carries it.
func chatgptAccountID(token string) string {
	parts := strings.Split(token, ".")
	if len(parts) != 3 {
		return ""
	}
	raw, err := base64.RawURLEncoding.DecodeString(parts[1])
	if err != nil {
		return ""
	}
	var claims struct {
		Auth struct {
			AccountID string `json:"chatgpt_account_id"`
		} `json:"https://api.openai.com/auth"`
	}
	if json.Unmarshal(raw, &claims) != nil {
		return ""
	}
	return claims.Auth.AccountID
}

// sessionFor is a stable session id per provider and credential, so the
// upstream can keep its prompt cache across a conversation's calls.
func sessionFor(providerID, secret string) string {
	h := sha256.Sum256([]byte(providerID + "\x00" + secret))
	b := h[:16]
	b[6] = b[6]&0x0f | 0x40
	b[8] = b[8]&0x3f | 0x80
	return fmt.Sprintf("%x-%x-%x-%x-%x", b[0:4], b[4:6], b[6:8], b[8:10], b[10:])
}

// keyIDOf names the API key behind a response: the outbound request carries
// the caller's context, and with it the caller.
func keyIDOf(resp *http.Response) string {
	if resp == nil || resp.Request == nil {
		return ""
	}
	return principalOf(resp.Request).keyID
}

// copyHeader relays one upstream header. A request id replaces intact's own
// instead of adding a second value.
func copyHeader(h http.Header, k string, vs []string) {
	for _, id := range requestIDHeaders {
		if k == id {
			h[k] = append([]string(nil), vs...)
			return
		}
	}
	for _, v := range vs {
		h.Add(k, v)
	}
}
