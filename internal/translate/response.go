package translate

import (
	"bufio"
	"crypto/rand"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"io"
	"regexp"
	"strconv"
	"strings"
	"time"
)

func newID(prefix string) string {
	b := make([]byte, 12)
	rand.Read(b)
	return prefix + hex.EncodeToString(b)
}

func num(v any) int64 {
	switch n := v.(type) {
	case json.Number:
		i, _ := n.Int64()
		return i
	case float64:
		return int64(n)
	}
	return 0
}

// ---- errors

// anthropicErrorTypes are the error types the Messages API defines.
var anthropicErrorTypes = map[string]bool{
	"invalid_request_error": true, "authentication_error": true, "permission_error": true,
	"not_found_error": true, "request_too_large": true, "rate_limit_error": true, "api_error": true,
	"timeout_error": true, "overloaded_error": true, "billing_error": true,
}

// openaiErrorTypes maps the types OpenAI-shaped upstreams write to Anthropic's.
var openaiErrorTypes = map[string]string{
	"rate_limit_exceeded": "rate_limit_error", "requests": "rate_limit_error", "tokens": "rate_limit_error",
	"server_error": "api_error", "insufficient_quota": "billing_error", "invalid_api_key": "authentication_error",
}

// AnthropicErrorType names the Messages error type for an upstream type and an
// HTTP status; the status decides when the type is not one Anthropic knows.
func AnthropicErrorType(status int, typ string) string {
	if anthropicErrorTypes[typ] {
		return typ
	}
	if t := openaiErrorTypes[typ]; t != "" {
		return t
	}
	switch {
	case status == 401:
		return "authentication_error"
	case status == 402:
		return "billing_error"
	case status == 403:
		return "permission_error"
	case status == 404:
		return "not_found_error"
	case status == 413:
		return "request_too_large"
	case status == 429:
		return "rate_limit_error"
	case status == 504:
		return "timeout_error"
	case status == 529 || status == 503:
		return "overloaded_error"
	case status >= 400 && status < 500:
		return "invalid_request_error"
	}
	return "api_error"
}

// Error converts an upstream error body to the caller's shape. A body that is
// not a recognised error is wrapped as the message.
func Error(status int, body []byte, to string) []byte {
	msg, typ, code := string(body), "", any(nil)
	if m, err := decode(body); err == nil {
		switch e := m["error"].(type) {
		case obj:
			if s := str(e["message"]); s != "" {
				msg = s
			}
			typ = str(e["type"])
			if s := str(e["code"]); s != "" {
				code = s
			}
		case string:
			msg = e
		case nil:
			// vLLM and Mistral put the message at the top level.
			if s := str(m["message"]); s != "" {
				msg = s
			}
		}
	}
	overflow := isContextOverflow(status, msg+" "+str(code))
	if to == Anthropic {
		if overflow {
			b, _ := json.Marshal(obj{"type": "error", "error": obj{"type": "invalid_request_error", "message": promptTooLong(msg)}})
			return b
		}
		b, _ := json.Marshal(obj{"type": "error", "error": obj{"type": AnthropicErrorType(status, typ), "message": msg}})
		return b
	}
	// A code that only repeats the type (DeepSeek) names nothing; an upstream's own code is kept.
	if c := str(code); overflow && to == Responses && (c == "" || c == typ) {
		code = "context_length_exceeded"
	}
	if typ == "" {
		typ = "invalid_request_error"
		if status >= 500 {
			typ = "server_error"
		}
	}
	b, _ := json.Marshal(obj{"error": obj{"message": msg, "type": typ, "param": nil, "code": code}})
	return b
}

// contextOverflowRE is the set of overflow wordings TestContextOverflowErrorPerClient covers; a 429
// about tokens per minute is a rate limit and never reaches it.
var contextOverflowRE = regexp.MustCompile(`(?i)maximum context length|context[_ ]length[_ ]exceeded|prompt is too long|exceeds? the (?:model'?s? )?context window|exceeded model token limit|exceeds the maximum number of tokens allowed`)

// quotedRE is a quoted span that opens after a separator, where an upstream echoes the caller's own
// words; the apostrophe in "model's" opens none.
var quotedRE = regexp.MustCompile(`(?:^|[\s:=(\[{,])(?:'[^']*'|"[^"]*")`)

// nestedErrorRE is an upstream error a proxy (LiteLLM) serialized inside its own message; its message, at
// any key position in that error object, is the upstream's wording, read again without its quoted spans.
var nestedErrorRE = regexp.MustCompile(`['"]error['"]\s*:\s*\{[^{}]*?['"]message['"]\s*:\s*(?:"((?:[^"\\]|\\.)*)"|'((?:[^'\\]|\\.)*)')`)

func isContextOverflow(status int, text string) bool {
	if status != 400 {
		return false
	}
	scan := quotedRE.ReplaceAllString(text, " ")
	for _, m := range nestedErrorRE.FindAllStringSubmatch(text, -1) {
		scan += " " + quotedRE.ReplaceAllString(m[1]+m[2], " ")
	}
	return contextOverflowRE.MatchString(scan)
}

var (
	overflowMaxRE   = regexp.MustCompile(`(?i)(?:maximum context length|context window|token limit|maximum number of tokens allowed)\D{0,20}?(\d[\d,]*)`)
	overflowAskedRE = regexp.MustCompile(`(?i)(?:requested|resulted in|input token count|prompt (?:is|has|contains)|input (?:is|has))\D{0,12}?(\d[\d,]*)`)
	// overflowPromptRE is the prompt's own size where "requested" also counts the completion budget.
	overflowPromptRE = regexp.MustCompile(`(?i)messages resulted in\D{0,12}?(\d[\d,]*)|(\d[\d,]*) (?:tokens )?in (?:the|your) (?:messages|prompt)`)
)

// promptTooLong words an overflow as Anthropic does; Claude Code compacts on "prompt is too long: N
// tokens > M maximum", so the numbers lead when the upstream names them.
func promptTooLong(msg string) string {
	if strings.HasPrefix(strings.ToLower(msg), "prompt is too long") {
		return msg
	}
	max, asked := overflowMaxRE.FindStringSubmatch(msg), overflowAskedRE.FindStringSubmatch(msg)
	// The prompt size replaces the total only when it alone is over the maximum.
	if p := overflowPromptRE.FindStringSubmatch(msg); p != nil && max != nil && tokenCount(p[1]+p[2]) > tokenCount(max[1]) {
		asked = []string{p[0], p[1] + p[2]}
	}
	if max != nil && asked != nil {
		return "prompt is too long: " + strings.ReplaceAll(asked[1], ",", "") + " tokens > " + strings.ReplaceAll(max[1], ",", "") + " maximum (" + msg + ")"
	}
	return "prompt is too long: " + msg
}

// tokenCount reads a number as the overflow wordings write it, with thousands separators; -1 when it is
// not a number.
func tokenCount(s string) int {
	n, err := strconv.Atoi(strings.ReplaceAll(s, ",", ""))
	if err != nil {
		return -1
	}
	return n
}

// ---- whole responses

var anthropicStop = map[string]string{
	"end_turn": "stop", "stop_sequence": "stop", "max_tokens": "length",
	"tool_use": "tool_calls", "pause_turn": "stop", "refusal": "content_filter",
}

var openaiStop = map[string]string{
	"stop": "end_turn", "length": "max_tokens", "tool_calls": "tool_use",
	"function_call": "tool_use", "content_filter": "refusal",
}

// AnthropicResponseToOpenAI converts a Messages response to a Chat Completion.
func AnthropicResponseToOpenAI(body []byte) ([]byte, error) {
	in, err := decode(body)
	if err != nil {
		return nil, err
	}
	var text, thinking strings.Builder
	var calls []any
	for _, b := range list(in["content"]) {
		blk := asObj(b)
		switch str(blk["type"]) {
		case "text":
			text.WriteString(str(blk["text"]))
		case "thinking":
			thinking.WriteString(str(blk["thinking"]))
		case "tool_use":
			args, _ := json.Marshal(blk["input"])
			calls = append(calls, obj{"id": blk["id"], "type": "function",
				"function": obj{"name": blk["name"], "arguments": string(args)}})
		}
	}
	msg := obj{"role": "assistant", "content": text.String()}
	if thinking.Len() > 0 {
		msg["reasoning_content"] = thinking.String()
	}
	if len(calls) > 0 {
		msg["tool_calls"] = calls
	}
	finish := anthropicStop[str(in["stop_reason"])]
	if finish == "" {
		finish = "stop"
	}
	out := obj{
		"id": "chatcmpl-" + strings.TrimPrefix(str(in["id"]), "msg_"), "object": "chat.completion",
		"created": time.Now().Unix(), "model": in["model"],
		"choices": []any{obj{"index": 0, "message": msg, "finish_reason": finish}},
	}
	if u := asObj(in["usage"]); u != nil {
		out["usage"] = openaiUsage(u)
	}
	return json.Marshal(out)
}

// openaiUsage folds Anthropic's cache counters into the prompt total, which is
// how OpenAI reports them, and keeps the cached part as a detail.
func openaiUsage(u obj) obj {
	cached := num(u["cache_read_input_tokens"])
	in := num(u["input_tokens"]) + cached + num(u["cache_creation_input_tokens"])
	outTok := num(u["output_tokens"])
	o := obj{"prompt_tokens": in, "completion_tokens": outTok, "total_tokens": in + outTok}
	if cached > 0 {
		o["prompt_tokens_details"] = obj{"cached_tokens": cached}
	}
	return o
}

// Reply is what the caller's request says about the Messages answer it expects.
type Reply struct {
	// Model is the id the caller sent. Empty keeps the upstream's.
	Model string
	// InputTokens goes into message_start: an OpenAI stream reports usage
	// only at its end, and clients size their context from message_start.
	InputTokens int64
	// Thinking is set when the caller enabled thinking. Only then does the
	// upstream's reasoning leave as thinking blocks, as the Messages API does.
	Thinking bool
	// Tools is the name translation built when the request went out. A tool call comes back under the
	// name the provider knows, and the caller only runs the names it declared.
	Tools *ToolNames
	// Search is the web search intact ran because the caller declared Anthropic's
	// hosted search tool and the provider has none. The answer carries what
	// Anthropic's servers would have put in it, so the client reads the sources
	// from where it expects them.
	Search *WebSearch
}

// callerName is the tool name the caller declared, for a call the model made.
func (r Reply) callerName(name string) string {
	if r.Tools == nil {
		return name
	}
	return r.Tools.ToClient(name)
}

// ReplyFor reads a Messages request for what its answer must carry. model is
// the id the caller sent, before intact removed its provider prefix.
func ReplyFor(body []byte, model string) Reply {
	r := Reply{Model: model, InputTokens: EstimateTokens(body)}
	if in, err := decode(body); err == nil {
		switch str(asObj(in["thinking"])["type"]) {
		case "enabled", "adaptive":
			r.Thinking = true
		}
	}
	return r
}

// EstimateTokens counts a request at four bytes per token, the estimate
// count_tokens answers with for a provider that cannot count.
func EstimateTokens(body []byte) int64 { return int64(len(body)/4 + 1) }

func (r Reply) model(upstream any) any {
	if r.Model != "" {
		return r.Model
	}
	return upstream
}

// messageID keeps the upstream id under Anthropic's prefix, and mints one when
// the upstream sent none.
func messageID(id string) string {
	if id = strings.TrimPrefix(id, "chatcmpl-"); id == "" {
		return newID("msg_")
	}
	return "msg_" + id
}

// toolID is a tool id Anthropic accepts ([a-zA-Z0-9_-]). A rewritten id keeps a hash of the
// original, so two ids that differ only in a bad character stay two, and every turn maps alike.
func toolID(id string) string {
	if id == "" {
		return newID("toolu_")
	}
	clean := badToolChar.ReplaceAllString(id, "_")
	if clean == id {
		return id
	}
	h := sha256.Sum256([]byte(id))
	return clean + "_" + hex.EncodeToString(h[:4])
}

// reasoningOf reads the thinking of a delta or message under any of the names
// OpenAI-shaped upstreams use.
func reasoningOf(m obj) string {
	if s := str(m["reasoning_content"]); s != "" {
		return s
	}
	if s := str(m["reasoning"]); s != "" {
		return s
	}
	var b strings.Builder
	for _, d := range list(m["reasoning_details"]) {
		b.WriteString(str(asObj(d)["text"]))
	}
	return b.String()
}

// textOf reads message content given as a string or as text parts.
func textOf(v any) string {
	if s, ok := v.(string); ok {
		return s
	}
	var b strings.Builder
	for _, p := range list(v) {
		b.WriteString(str(asObj(p)["text"]))
	}
	return b.String()
}

// OpenAIResponseToAnthropic converts a Chat Completion to a Messages response.
func OpenAIResponseToAnthropic(body []byte, r Reply) ([]byte, error) {
	in, err := decode(body)
	if err != nil {
		return nil, err
	}
	// An error payload is not a message with no content: convert it to an
	// Anthropic error so the caller sees the failure, not an empty success.
	if e := asObj(in["error"]); e != nil {
		return json.Marshal(obj{"type": "error", "error": obj{"type": AnthropicErrorType(0, str(e["type"])), "message": str(e["message"])}})
	}
	content := []any{}
	if r.Search != nil {
		call, result := r.Search.blocks()
		content = append(content, call, result)
	}
	stop := "end_turn"
	if ch := asObj(firstOf(in["choices"])); ch != nil {
		msg := asObj(ch["message"])
		if t := reasoningOf(msg); t != "" && r.Thinking {
			content = append(content, obj{"type": "thinking", "thinking": t, "signature": ""})
		}
		if t := textOf(msg["content"]) + str(msg["refusal"]); t != "" {
			content = append(content, obj{"type": "text", "text": t})
		}
		calls := list(msg["tool_calls"])
		if fc := asObj(msg["function_call"]); fc != nil {
			calls = append(calls, obj{"function": fc})
		}
		for _, tc := range calls {
			t := asObj(tc)
			fn := asObj(t["function"])
			content = append(content, obj{"type": "tool_use", "id": toolID(str(t["id"])), "name": r.callerName(str(fn["name"])),
				"input": parseArgs(str(fn["arguments"]))})
		}
		if s := openaiStop[str(ch["finish_reason"])]; s != "" {
			stop = s
		}
		if stop == "tool_use" && len(calls) == 0 {
			stop = "end_turn"
		}
		// Some chat upstreams close a tool call turn with "stop"; end_turn would leave the calls unrun.
		if stop == "end_turn" && len(calls) > 0 {
			stop = "tool_use"
		}
	}
	out := obj{
		"id": messageID(str(in["id"])), "type": "message", "role": "assistant",
		"model": r.model(in["model"]), "content": content, "stop_reason": stop, "stop_sequence": nil,
		"usage": withSearchUsage(anthropicUsage(asObj(in["usage"])), r.Search),
	}
	return json.Marshal(out)
}

// anthropicUsage splits OpenAI's prompt total into Anthropic's three input
// counters, which do not overlap.
func anthropicUsage(u obj) obj {
	details := asObj(u["prompt_tokens_details"])
	cached, written := num(details["cached_tokens"]), num(details["cache_write_tokens"])
	o := obj{"input_tokens": max(num(u["prompt_tokens"])-cached-written, 0), "output_tokens": num(u["completion_tokens"])}
	if cached > 0 {
		o["cache_read_input_tokens"] = cached
	}
	if written > 0 {
		o["cache_creation_input_tokens"] = written
	}
	return o
}

func firstOf(v any) any {
	if l := list(v); len(l) > 0 {
		return l[0]
	}
	return nil
}

// ---- streams

// Flusher is the part of an http.ResponseWriter a stream converter needs.
type Flusher interface {
	io.Writer
	Flush() error
}

// sseReader yields the data payloads of a Server-Sent-Events stream, with the
// event name when the stream sets one.
// sseEvents returns nil when the stream ended cleanly (EOF, or the callback
// signalled a stop by returning false) and the scanner's error when the stream
// was cut short (io.ErrUnexpectedEOF, a read timeout, or a line past the
// buffer). A caller must not synthesize a clean finish on a non-nil error: a
// truncated stream is not a completed one.
func sseEvents(r io.Reader, each func(event, data string) bool) error {
	sc := bufio.NewScanner(r)
	sc.Split(splitSSELine)
	sc.Buffer(make([]byte, 64<<10), 16<<20)
	var event string
	var data []string
	for sc.Scan() {
		line := sc.Text()
		switch {
		case line == "":
			if len(data) > 0 && !each(event, strings.Join(data, "\n")) {
				return nil
			}
			event, data = "", nil
		case strings.HasPrefix(line, "event:"):
			event = strings.TrimSpace(line[len("event:"):])
		case strings.HasPrefix(line, "data:"):
			data = append(data, strings.TrimPrefix(line[len("data:"):], " "))
		}
	}
	if len(data) > 0 {
		each(event, strings.Join(data, "\n"))
	}
	return sc.Err()
}

// splitSSELine is a bufio.SplitFunc for SSE lines. CR, LF and CRLF are all
// line breaks, and a CRLF is one break, never two. A trailing lone CR waits
// for the next byte so a CRLF split across reads is not read as a blank line.
func splitSSELine(data []byte, atEOF bool) (advance int, token []byte, err error) {
	for i := 0; i < len(data); i++ {
		switch data[i] {
		case '\r':
			if i+1 == len(data) && !atEOF {
				return 0, nil, nil
			}
			if i+1 < len(data) && data[i+1] == '\n' {
				return i + 2, data[:i], nil
			}
			return i + 1, data[:i], nil
		case '\n':
			return i + 1, data[:i], nil
		}
	}
	if atEOF && len(data) > 0 {
		return len(data), data, nil
	}
	return 0, nil, nil
}

// AnthropicStreamToOpenAI reads a Messages event stream and writes the
// equivalent Chat Completions chunks.
func AnthropicStreamToOpenAI(dst Flusher, src io.Reader) {
	id, model := newID("chatcmpl-"), ""
	created := time.Now().Unix()
	toolIndex := map[int64]int{} // content block index -> tool call index
	var usage obj
	finish := ""
	stopped := false
	emit := func(delta obj, fin any, extra obj) {
		ch := obj{"index": 0, "delta": delta, "finish_reason": fin}
		c := obj{"id": id, "object": "chat.completion.chunk", "created": created, "model": model, "choices": []any{ch}}
		for k, v := range extra {
			c[k] = v
		}
		b, _ := json.Marshal(c)
		io.WriteString(dst, "data: "+string(b)+"\n\n")
		dst.Flush()
	}
	err := sseEvents(src, func(_, data string) bool {
		ev, err := decode([]byte(data))
		if err != nil {
			return true
		}
		switch str(ev["type"]) {
		case "message_start":
			m := asObj(ev["message"])
			model = str(m["model"])
			usage = asObj(m["usage"])
			emit(obj{"role": "assistant", "content": ""}, nil, nil)
		case "content_block_start":
			blk := asObj(ev["content_block"])
			if str(blk["type"]) == "tool_use" {
				i := len(toolIndex)
				toolIndex[num(ev["index"])] = i
				emit(obj{"tool_calls": []any{obj{"index": i, "id": blk["id"], "type": "function",
					"function": obj{"name": blk["name"], "arguments": ""}}}}, nil, nil)
			}
		case "content_block_delta":
			d := asObj(ev["delta"])
			switch str(d["type"]) {
			case "text_delta":
				emit(obj{"content": d["text"]}, nil, nil)
			case "thinking_delta":
				emit(obj{"reasoning_content": d["thinking"]}, nil, nil)
			case "input_json_delta":
				emit(obj{"tool_calls": []any{obj{"index": toolIndex[num(ev["index"])],
					"function": obj{"arguments": d["partial_json"]}}}}, nil, nil)
			}
		case "message_delta":
			if s := anthropicStop[str(asObj(ev["delta"])["stop_reason"])]; s != "" {
				finish = s
			}
			if u := asObj(ev["usage"]); u != nil {
				if usage == nil {
					usage = obj{}
				}
				for k, v := range u {
					usage[k] = v
				}
			}
		case "message_stop":
			stopped = true
			if finish == "" {
				finish = "stop"
			}
			var extra obj
			if usage != nil {
				extra = obj{"usage": openaiUsage(usage)}
			}
			emit(obj{}, finish, extra)
			io.WriteString(dst, "data: [DONE]\n\n")
			dst.Flush()
			return false
		case "error":
			stopped = true
			b, _ := json.Marshal(obj{"error": asObj(ev["error"])})
			io.WriteString(dst, "data: "+string(b)+"\n\n")
			dst.Flush()
			return false
		}
		return true
	})
	if err == nil && !stopped {
		err = errors.New("no message_stop")
	}
	if err != nil {
		b, _ := json.Marshal(obj{"error": obj{"type": "api_error", "message": "upstream stream ended early: " + err.Error()}})
		io.WriteString(dst, "data: "+string(b)+"\n\n")
		dst.Flush()
	}
}

// OpenAIStreamToAnthropic reads Chat Completions chunks and writes the
// equivalent Messages event stream.
func OpenAIStreamToAnthropic(dst Flusher, src io.Reader, r Reply) {
	send := func(event string, v obj) {
		b, _ := json.Marshal(v)
		io.WriteString(dst, "event: "+event+"\ndata: "+string(b)+"\n\n")
		dst.Flush()
	}
	fail := func(typ, msg string) {
		send("error", obj{"type": "error", "error": obj{"type": typ, "message": msg}})
	}
	started := false
	block := -1     // index of the open content block, -1 when none
	blockKind := "" // "thinking" or "text"
	// Tool calls are buffered by their OpenAI index and emitted as whole blocks
	// at the end. Anthropic allows only one open content block at a time, so
	// streaming a second tool call would close the first and drop the argument
	// deltas that still arrive for it.
	type toolAcc struct{ id, name, args string }
	tools := map[int64]*toolAcc{}
	var toolOrder []int64
	var lastTool int64 = -1
	stop := ""
	var usage obj
	start := func(id, model string) {
		if started {
			return
		}
		started = true
		send("message_start", obj{"type": "message_start", "message": obj{
			"id": messageID(id), "type": "message", "role": "assistant",
			"model": r.model(model), "content": []any{}, "stop_reason": nil, "stop_sequence": nil,
			"usage": obj{"input_tokens": r.InputTokens, "output_tokens": 0}}})
		send("ping", obj{"type": "ping"})
	}
	closeBlock := func() {
		if block < 0 {
			return
		}
		if blockKind == "thinking" {
			send("content_block_delta", obj{"type": "content_block_delta", "index": block,
				"delta": obj{"type": "signature_delta", "signature": ""}})
		}
		send("content_block_stop", obj{"type": "content_block_stop", "index": block})
		block, blockKind = -1, ""
	}
	next := 0
	open := func(kind string, cb obj) {
		closeBlock()
		block, blockKind = next, kind
		next++
		send("content_block_start", obj{"type": "content_block_start", "index": block, "content_block": cb})
	}
	// searchBlocks writes the search intact ran as the first blocks of the
	// answer, in the order Anthropic's servers would have sent them.
	searchBlocks := func() {
		if r.Search == nil {
			return
		}
		call, result := r.Search.blocks()
		// The hosted tool's call streams its input like any tool use; its
		// result arrives whole.
		input, _ := json.Marshal(asObj(call["input"]))
		call["input"] = obj{}
		open("search", call)
		send("content_block_delta", obj{"type": "content_block_delta", "index": block,
			"delta": obj{"type": "input_json_delta", "partial_json": string(input)}})
		closeBlock()
		open("search_result", result)
		closeBlock()
	}
	delta := func(kind string, cb, d obj) {
		if blockKind != kind {
			open(kind, cb)
		}
		send("content_block_delta", obj{"type": "content_block_delta", "index": block, "delta": d})
	}
	// tool finds the accumulator for one tool call fragment. A fragment with
	// no index belongs to the call before it, unless it names a new id.
	tool := func(tc obj) *toolAcc {
		ti := num(tc["index"])
		if tc["index"] == nil {
			ti = max(lastTool, 0)
			if id := str(tc["id"]); id != "" && tools[ti] != nil && tools[ti].id != "" && tools[ti].id != id {
				ti = int64(len(toolOrder))
			}
		}
		lastTool = ti
		ta := tools[ti]
		if ta == nil {
			ta = &toolAcc{}
			tools[ti] = ta
			toolOrder = append(toolOrder, ti)
		}
		return ta
	}
	finish := func() {
		start("", "")
		closeBlock()
		searchBlocks()
		for _, ti := range toolOrder {
			ta := tools[ti]
			open("tool", obj{"type": "tool_use", "id": toolID(ta.id), "name": r.callerName(ta.name), "input": obj{}})
			// The whole-body path reads arguments with parseArgs; a stream that
			// sent broken JSON gets the same object, not a parse error later.
			args, _ := json.Marshal(parseArgs(ta.args))
			send("content_block_delta", obj{"type": "content_block_delta", "index": block,
				"delta": obj{"type": "input_json_delta", "partial_json": string(args)}})
		}
		closeBlock()
		if stop == "" {
			stop = "end_turn"
		}
		if stop == "tool_use" && len(toolOrder) == 0 {
			stop = "end_turn"
		}
		// Some chat upstreams close a tool call turn with "stop"; end_turn would leave the calls unrun.
		if stop == "end_turn" && len(toolOrder) > 0 {
			stop = "tool_use"
		}
		u := obj{"output_tokens": 0}
		if usage != nil {
			u = anthropicUsage(usage)
		}
		send("message_delta", obj{"type": "message_delta", "delta": obj{"stop_reason": stop, "stop_sequence": nil}, "usage": withSearchUsage(u, r.Search)})
		send("message_stop", obj{"type": "message_stop"})
	}
	done := false
	err := sseEvents(src, func(_, data string) bool {
		if strings.TrimSpace(data) == "[DONE]" {
			finish()
			done = true
			return false
		}
		ch, err := decode([]byte(data))
		if err != nil {
			return true
		}
		if e := asObj(ch["error"]); e != nil {
			start("", "")
			fail(AnthropicErrorType(0, str(e["type"])), str(e["message"]))
			done = true
			return false
		}
		start(str(ch["id"]), str(ch["model"]))
		if u := asObj(ch["usage"]); u != nil {
			usage = u
		}
		c := asObj(firstOf(ch["choices"]))
		if c == nil {
			return true
		}
		d := asObj(c["delta"])
		if t := reasoningOf(d); t != "" && r.Thinking {
			delta("thinking", obj{"type": "thinking", "thinking": "", "signature": ""},
				obj{"type": "thinking_delta", "thinking": t})
		}
		if t := str(d["content"]) + str(d["refusal"]); t != "" {
			delta("text", obj{"type": "text", "text": ""}, obj{"type": "text_delta", "text": t})
		}
		calls := list(d["tool_calls"])
		if fc := asObj(d["function_call"]); fc != nil {
			calls = append(calls, obj{"index": json.Number("0"), "function": fc})
		}
		for _, raw := range calls {
			tc := asObj(raw)
			ta := tool(tc)
			fn := asObj(tc["function"])
			if id := str(tc["id"]); id != "" {
				ta.id = id
			}
			if n := str(fn["name"]); n != "" {
				ta.name = n
			}
			ta.args += str(fn["arguments"])
		}
		if s := openaiStop[str(c["finish_reason"])]; s != "" {
			stop = s
		}
		return true
	})
	if done {
		return
	}
	// A stream that ended without [DONE] and without a finish reason was cut:
	// signal the error instead of a clean stop, so the caller does not treat
	// truncated text or a half-streamed tool call as a finished answer.
	if err != nil || stop == "" {
		msg := "upstream stream ended early"
		if err != nil {
			msg += ": " + err.Error()
		}
		start("", "")
		fail("api_error", msg)
		return
	}
	finish()
}
