// Package translate converts between the two request shapes intact serves at
// /v1: OpenAI Chat Completions and Anthropic Messages. It is used only when the
// caller's shape differs from the provider's; a request that already matches is
// forwarded untouched.
//
// Numbers are decoded as json.Number and schemas are carried as they are, so a
// value that does not need converting keeps its exact text.
package translate

import (
	"bytes"
	"encoding/json"
	"errors"
	"fmt"
	"strings"
)

// Shapes of a request or response.
const (
	OpenAI    = "openai"
	Anthropic = "anthropic"
)

// DefaultMaxTokens fills Anthropic's required max_tokens when an OpenAI caller
// sends none.
const DefaultMaxTokens = 8192

type obj = map[string]any

func decode(b []byte) (obj, error) {
	d := json.NewDecoder(bytes.NewReader(b))
	d.UseNumber()
	var m obj
	if err := d.Decode(&m); err != nil {
		return nil, err
	}
	if m == nil {
		return nil, errors.New("body is not a JSON object")
	}
	return m, nil
}

func str(v any) string { s, _ := v.(string); return s }

func list(v any) []any { l, _ := v.([]any); return l }

func asObj(v any) obj { m, _ := v.(obj); return m }

// Stream reports whether a request asks for a streamed answer.
func Stream(body []byte) bool {
	m, err := decode(body)
	if err != nil {
		return false
	}
	b, _ := m["stream"].(bool)
	return b
}

// ---- OpenAI Chat Completions -> Anthropic Messages

// OpenAIToAnthropic converts a Chat Completions request to a Messages request.
func OpenAIToAnthropic(body []byte) ([]byte, error) {
	return OpenAIToAnthropicFor(body, AnthropicOptions{})
}

// AnthropicOptions is what the target model's list entry says about its thinking.
type AnthropicOptions struct {
	// Adaptive: the model takes thinking only as {type: adaptive} with an effort
	// level, and refuses budget_tokens and sampling values (Opus 4.7 and later).
	Adaptive bool
}

// OpenAIToAnthropicFor is OpenAIToAnthropic for a model with its own options.
func OpenAIToAnthropicFor(body []byte, opt AnthropicOptions) ([]byte, error) {
	in, err := decode(body)
	if err != nil {
		return nil, err
	}
	out := obj{"model": in["model"]}

	var system []any
	msgs := []obj{} // a request of system messages only must not send null
	for _, raw := range list(in["messages"]) {
		m := asObj(raw)
		switch role := str(m["role"]); role {
		case "system", "developer":
			for _, b := range oaContentToBlocks(m["content"]) {
				if asObj(b)["type"] == "text" {
					system = append(system, b)
				}
			}
		case "user":
			msgs = appendMsg(msgs, "user", oaContentToBlocks(m["content"]))
		case "assistant":
			blocks := oaContentToBlocks(m["content"])
			for _, tc := range list(m["tool_calls"]) {
				t := asObj(tc)
				fn := asObj(t["function"])
				blocks = append(blocks, obj{"type": "tool_use", "id": toolID(str(t["id"])), "name": fn["name"],
					"input": parseArgs(str(fn["arguments"]))})
			}
			msgs = appendMsg(msgs, "assistant", blocks)
		case "tool":
			res := obj{"type": "tool_result", "tool_use_id": toolID(str(m["tool_call_id"]))}
			if c := oaContentToBlocks(m["content"]); len(c) > 0 {
				res["content"] = c
			}
			msgs = appendMsg(msgs, "user", []any{res})
		default:
			return nil, fmt.Errorf("unsupported message role %q", role)
		}
	}
	if len(system) > 0 {
		out["system"] = system
	}
	out["messages"] = msgs

	var maxTok int64 = DefaultMaxTokens
	switch {
	case in["max_tokens"] != nil:
		out["max_tokens"] = in["max_tokens"]
		maxTok = num(in["max_tokens"])
	case in["max_completion_tokens"] != nil:
		out["max_tokens"] = in["max_completion_tokens"]
		maxTok = num(in["max_completion_tokens"])
	default:
		out["max_tokens"] = DefaultMaxTokens
	}
	tc := oaToolChoice(in["tool_choice"])
	forcedTool := tc != nil && (tc["type"] == "any" || tc["type"] == "tool")

	keep := []string{"temperature", "top_p", "stream"}
	effort := ""
	if opt.Adaptive {
		keep = []string{"stream"}
		effort = anthropicEffort(str(in["reasoning_effort"]))
		// The unsigned tool-loop rule is budget thinking's only: adaptive on such a history answered
		// 200 (live 2026-10-13, opus-5-5 msg_011CfyoJTKCaV8x6FU3RCU79, sonnet-5-5 msg_011CfyoJWJnXNFd9Btj47Q6n).
		if effort != "" && !forcedTool {
			out["thinking"] = obj{"type": "adaptive"}
		}
	} else if !forcedTool && !endsInToolResult(msgs) {
		// The translated history carries no signed thinking block, and Anthropic refuses
		// budget thinking on a turn that continues a tool loop without one.
		if b := thinkingBudget(str(in["reasoning_effort"]), maxTok); b > 0 {
			out["thinking"] = obj{"type": "enabled", "budget_tokens": b}
			// Anthropic refuses temperature and top_p while thinking is enabled.
			keep = []string{"stream"}
		}
	}
	for _, k := range keep {
		if v, ok := in[k]; ok {
			out[k] = v
		}
	}
	switch s := in["stop"].(type) {
	case string:
		out["stop_sequences"] = []any{s}
	case []any:
		out["stop_sequences"] = s
	}
	if u := str(in["user"]); u != "" {
		out["metadata"] = obj{"user_id": u}
	}
	// Anthropic has no JSON mode without a schema.
	if s := asObj(asObj(asObj(in["response_format"])["json_schema"])["schema"]); s != nil {
		out["output_config"] = obj{"format": obj{"type": "json_schema", "schema": s}}
	}
	if effort != "" {
		oc := asObj(out["output_config"])
		if oc == nil {
			oc = obj{}
		}
		oc["effort"] = effort
		out["output_config"] = oc
	}
	if tools := list(in["tools"]); len(tools) > 0 {
		var ts []any
		for _, t := range tools {
			fn := asObj(asObj(t)["function"])
			if fn == nil {
				continue
			}
			schema := fn["parameters"]
			if schema == nil {
				schema = obj{"type": "object", "properties": obj{}}
			}
			td := obj{"name": fn["name"], "input_schema": schema}
			if d := str(fn["description"]); d != "" {
				td["description"] = d
			}
			ts = append(ts, td)
		}
		out["tools"] = ts
	}
	if tc != nil {
		if p, ok := in["parallel_tool_calls"].(bool); ok && !p {
			tc["disable_parallel_tool_use"] = true
		}
		out["tool_choice"] = tc
	}
	return json.Marshal(out)
}

// appendMsg adds content under role, merging into the previous message when it
// has the same role: Anthropic expects user and assistant to alternate, and an
// OpenAI conversation puts each tool result in a message of its own.
func appendMsg(msgs []obj, role string, blocks []any) []obj {
	if len(blocks) == 0 {
		return msgs
	}
	if n := len(msgs); n > 0 && msgs[n-1]["role"] == role {
		msgs[n-1]["content"] = append(msgs[n-1]["content"].([]any), blocks...)
		return msgs
	}
	return append(msgs, obj{"role": role, "content": blocks})
}

// oaContentToBlocks turns OpenAI message content (a string or a list of parts)
// into Anthropic content blocks.
func oaContentToBlocks(c any) []any {
	switch v := c.(type) {
	case string:
		if v == "" {
			return nil
		}
		return []any{obj{"type": "text", "text": v}}
	case []any:
		var out []any
		for _, p := range v {
			part := asObj(p)
			switch str(part["type"]) {
			case "text", "input_text":
				if t := str(part["text"]); t != "" {
					out = append(out, obj{"type": "text", "text": t})
				}
			case "image_url":
				u := str(asObj(part["image_url"])["url"])
				if u == "" {
					u = str(part["image_url"])
				}
				if img := imageBlock(u); img != nil {
					out = append(out, img)
				}
			}
		}
		return out
	}
	return nil
}

// imageBlock converts an image URL, either a data: URL or a web URL.
func imageBlock(u string) obj {
	if rest, ok := strings.CutPrefix(u, "data:"); ok {
		meta, data, found := strings.Cut(rest, ",")
		media, isB64 := strings.CutSuffix(meta, ";base64")
		if !found || !isB64 {
			return nil
		}
		return obj{"type": "image", "source": obj{"type": "base64", "media_type": media, "data": data}}
	}
	if u == "" {
		return nil
	}
	return obj{"type": "image", "source": obj{"type": "url", "url": u}}
}

// parseArgs reads a tool call's arguments. Anthropic wants an object; an empty
// or broken string becomes an empty object rather than failing the request.
func parseArgs(s string) any {
	if strings.TrimSpace(s) == "" {
		return obj{}
	}
	d := json.NewDecoder(strings.NewReader(s))
	d.UseNumber()
	var v any
	if d.Decode(&v) != nil {
		return obj{}
	}
	if _, ok := v.(obj); !ok {
		return obj{}
	}
	return v
}

// argsText writes a tool input as call arguments, which a provider reads as an object: JSON text
// that holds an object is used as it is, not encoded a second time, and no input is "{}".
func argsText(v any) string {
	switch x := v.(type) {
	case nil:
		return "{}"
	case string:
		var o obj
		if json.Unmarshal([]byte(x), &o) == nil && o != nil {
			return x
		}
	}
	b, _ := json.Marshal(v)
	return string(b)
}

// Thinking budget thresholds of docs/routing.md, and Anthropic's smallest
// accepted budget. Both translators use them, so a request that crosses from
// one shape to the other and back keeps its reasoning level.
const (
	lowBudget         = 1500
	mediumBudget      = 6000
	minThinkingBudget = 1024
)

// anthropicEffort is the Anthropic output_config.effort level for a chat
// reasoning_effort; "" asks for nothing.
func anthropicEffort(effort string) string {
	effort = strings.ToLower(effort)
	switch effort {
	case "", "none":
		return ""
	case "minimal", "low":
		return "low"
	case "high", "xhigh", "max":
		return effort
	}
	return "medium"
}

// endsInToolResult reports that the last Anthropic turn answers tool calls.
func endsInToolResult(msgs []obj) bool {
	if len(msgs) == 0 {
		return false
	}
	for _, b := range list(msgs[len(msgs)-1]["content"]) {
		if str(asObj(b)["type"]) == "tool_result" {
			return true
		}
	}
	return false
}

// thinkingBudget turns an OpenAI reasoning_effort into an Anthropic thinking
// budget. It returns 0 when the caller asked for no reasoning, or when
// max_tokens is too small to hold a budget and still leave room for an answer.
func thinkingBudget(effort string, maxTokens int64) int64 {
	var share float64
	var ceiling int64
	switch effort {
	case "", "none":
		return 0
	case "minimal", "low":
		share, ceiling = 0.2, lowBudget
	case "high", "xhigh", "max":
		share = 0.8
	default:
		share, ceiling = 0.5, mediumBudget
	}
	b := int64(share * float64(maxTokens))
	if ceiling > 0 && b > ceiling {
		b = ceiling
	}
	if b < minThinkingBudget {
		b = minThinkingBudget
	}
	if b >= maxTokens {
		return 0
	}
	return b
}

// effortForBudget is the other direction: an Anthropic thinking budget becomes
// the nearest OpenAI reasoning_effort.
func effortForBudget(budget int64) string {
	switch {
	case budget <= lowBudget:
		return "low"
	case budget <= mediumBudget:
		return "medium"
	}
	return "high"
}

// adaptiveEffort maps Anthropic's output_config.effort, which adaptive
// thinking reads, to reasoning_effort. OpenAI's scale ends at high.
func adaptiveEffort(effort string) string {
	switch effort {
	case "low", "medium":
		return effort
	}
	return "high"
}

func oaToolChoice(v any) obj {
	switch c := v.(type) {
	case string:
		switch c {
		case "auto":
			return obj{"type": "auto"}
		case "none":
			return obj{"type": "none"}
		case "required":
			return obj{"type": "any"}
		}
	case obj:
		if name := str(asObj(c["function"])["name"]); name != "" {
			return obj{"type": "tool", "name": name}
		}
	}
	return nil
}

// ---- Anthropic Messages -> OpenAI Chat Completions

// AnthropicToOpenAI converts a Messages request to a Chat Completions request.
// AnthropicToOpenAI converts a Messages request to the OpenAI Chat shape. names translates the tool
// names to the vocabulary the provider is going to read, and is nil for a request whose provider takes
// the names the caller sent.
// AnthropicToolNames reads the tools a Messages request declares, skipping the ones no provider runs
// as a function tool: a server tool carries a dated type and no input_schema, so it is not one of the
// caller's own tools and never a rename target.
func AnthropicToolNames(body []byte) []string {
	in, err := decode(body)
	if err != nil {
		return nil
	}
	var out []string
	for _, raw := range append(list(in["tools"]), inlineToolDefs(in)...) {
		t := asObj(raw)
		if t["input_schema"] == nil || str(t["name"]) == "" {
			continue
		}
		out = append(out, str(t["name"]))
	}
	return out
}

// HubOptions tunes the Chat Completions request built for one provider.
type HubOptions struct {
	// ReplayReasoning sends the caller's thinking back as reasoning_content on an assistant turn
	// with tool calls. A thinking-mode chat model (DeepSeek, Kimi) refuses the next tool step
	// without it, and a strict OpenAI server can refuse the field, so a provider opts in.
	ReplayReasoning bool
}

func AnthropicToOpenAI(body []byte, names *ToolNames) ([]byte, error) {
	return AnthropicToOpenAIFor(body, names, HubOptions{})
}

// AnthropicToOpenAIFor is AnthropicToOpenAI for a provider with its own options.
func AnthropicToOpenAIFor(body []byte, names *ToolNames, opt HubOptions) ([]byte, error) {
	in, err := decode(body)
	if err != nil {
		return nil, err
	}
	if names == nil {
		names = &ToolNames{}
	}
	out := obj{"model": in["model"]}
	msgs := []any{}

	switch s := in["system"].(type) {
	case string:
		if s != "" {
			msgs = append(msgs, obj{"role": "system", "content": s})
		}
	case []any:
		if t := joinText(s); t != "" {
			msgs = append(msgs, obj{"role": "system", "content": t})
		}
	}
	for _, raw := range list(in["messages"]) {
		m := asObj(raw)
		role := str(m["role"])
		blocks, isList := m["content"].([]any)
		if !isList {
			msgs = append(msgs, obj{"role": role, "content": str(m["content"])})
			continue
		}
		var parts []any
		var calls []any
		var thinking strings.Builder
		for _, b := range blocks {
			blk := asObj(b)
			switch str(blk["type"]) {
			case "thinking":
				if t := str(blk["thinking"]); strings.TrimSpace(t) != "" {
					if thinking.Len() > 0 {
						thinking.WriteString("\n\n")
					}
					thinking.WriteString(t)
				}
			case "text":
				parts = append(parts, obj{"type": "text", "text": blk["text"]})
			case "image":
				u := imageURL(asObj(blk["source"]))
				if u == "" {
					return nil, fmt.Errorf("an image source of type %q is not supported by this provider", str(asObj(blk["source"])["type"]))
				}
				parts = append(parts, obj{"type": "image_url", "image_url": obj{"url": u}})
			case "document":
				return nil, errors.New("document blocks are not supported by this provider")
			case "tool_addition":
				// carried in tools[] by inlineToolDefs
			case "tool_use":
				calls = append(calls, obj{"id": blk["id"], "type": "function",
					"function": obj{"name": names.ToProvider(str(blk["name"])), "arguments": argsText(blk["input"])}})
			case "tool_result":
				// A tool result is its own message in OpenAI, and it must follow
				// the assistant turn that called the tool, before any user text.
				content := blk["content"]
				var images []any
				if l, ok := content.([]any); ok {
					content = joinText(l)
					for _, p := range l {
						if pb := asObj(p); str(pb["type"]) == "image" {
							if u := imageURL(asObj(pb["source"])); u != "" {
								images = append(images, obj{"type": "image_url", "image_url": obj{"url": u}})
							}
						}
					}
				}
				if e, _ := blk["is_error"].(bool); e {
					content = "Error: " + str(content)
				}
				msgs = append(msgs, obj{"role": "tool", "tool_call_id": blk["tool_use_id"], "content": str(content)})
				// A tool message carries text only, so its images follow it as
				// a user turn instead of being lost.
				if len(images) > 0 {
					msgs = append(msgs, obj{"role": "user", "content": images})
				}
			}
		}
		if role == "assistant" {
			msg := obj{"role": "assistant", "content": joinParts(parts)}
			if len(calls) > 0 {
				msg["tool_calls"] = calls
				if opt.ReplayReasoning && thinking.Len() > 0 {
					msg["reasoning_content"] = thinking.String()
				}
			}
			if msg["content"] != nil || len(calls) > 0 {
				msgs = append(msgs, msg)
			}
			continue
		}
		if len(parts) > 0 {
			msgs = append(msgs, obj{"role": role, "content": simplifyParts(parts)})
		}
	}
	out["messages"] = msgs

	for _, k := range []string{"max_tokens", "temperature", "top_p"} {
		if v, ok := in[k]; ok {
			out[k] = v
		}
	}
	switch th := asObj(in["thinking"]); str(th["type"]) {
	case "enabled":
		out["reasoning_effort"] = effortForBudget(num(th["budget_tokens"]))
	case "adaptive":
		out["reasoning_effort"] = adaptiveEffort(str(asObj(in["output_config"])["effort"]))
	}
	if s, ok := in["stream"].(bool); ok {
		out["stream"] = s
		if s {
			// The usage of a stream arrives only when asked for.
			out["stream_options"] = obj{"include_usage": true}
		}
	}
	if ss := list(in["stop_sequences"]); len(ss) > 0 {
		out["stop"] = ss
	}
	if u := str(asObj(in["metadata"])["user_id"]); u != "" {
		out["user"] = u
	}
	f := asObj(asObj(in["output_config"])["format"])
	if f == nil {
		f = asObj(in["output_format"]) // the field output_config.format replaced
	}
	if str(f["type"]) == "json_schema" && asObj(f["schema"]) != nil {
		out["response_format"] = obj{"type": "json_schema", "json_schema": obj{"name": "response", "schema": f["schema"]}}
	}
	if tools := append(list(in["tools"]), inlineToolDefs(in)...); len(tools) > 0 {
		var ts []any
		seen := map[string]bool{}
		for _, t := range tools {
			td := asObj(t)
			if n := str(td["name"]); n != "" {
				if seen[n] {
					continue
				}
				seen[n] = true
			}
			if td["input_schema"] == nil {
				continue // a server tool (web search, …) has no OpenAI counterpart
			}
			fn := obj{"name": names.ToProvider(str(td["name"])), "parameters": td["input_schema"]}
			if d := str(td["description"]); d != "" {
				fn["description"] = d
			}
			if s, ok := td["strict"].(bool); ok {
				fn["strict"] = s
			}
			ts = append(ts, obj{"type": "function", "function": fn})
		}
		if len(ts) > 0 {
			out["tools"] = ts
		}
	}
	// A tool_choice with no function tool left (only server tools) would be
	// refused upstream, so it goes with them.
	if tc := asObj(in["tool_choice"]); tc != nil && out["tools"] != nil {
		switch str(tc["type"]) {
		case "auto":
			out["tool_choice"] = "auto"
		case "any":
			out["tool_choice"] = "required"
		case "none":
			out["tool_choice"] = "none"
		case "tool":
			out["tool_choice"] = obj{"type": "function", "function": obj{"name": names.ToProvider(str(tc["name"]))}}
		}
		if d, _ := tc["disable_parallel_tool_use"].(bool); d && out["tools"] != nil {
			out["parallel_tool_calls"] = false
		}
	}
	return json.Marshal(out)
}

func imageURL(src obj) string {
	switch str(src["type"]) {
	case "base64":
		return "data:" + str(src["media_type"]) + ";base64," + str(src["data"])
	case "url":
		return str(src["url"])
	}
	return ""
}

// joinText concatenates the text blocks of a list, or returns a plain string.
func joinText(l []any) string {
	var b strings.Builder
	for _, x := range l {
		if s, ok := x.(string); ok {
			b.WriteString(s)
			continue
		}
		if blk := asObj(x); str(blk["type"]) == "text" {
			if b.Len() > 0 {
				b.WriteString("\n")
			}
			b.WriteString(str(blk["text"]))
		}
	}
	return b.String()
}

// joinParts returns an assistant's text, or nil when it has none.
func joinParts(parts []any) any {
	if len(parts) == 0 {
		return nil
	}
	return joinText(parts)
}

// simplifyParts sends text-only content as a plain string, which every
// OpenAI-compatible server accepts; content with an image stays a list.
func simplifyParts(parts []any) any {
	for _, p := range parts {
		if str(asObj(p)["type"]) != "text" {
			return parts
		}
	}
	return joinText(parts)
}

// inlineToolDefs lists the tools Claude Code's inline-tools beta declares inside the messages (and a
// system array) as `tool_addition` blocks. Only Anthropic's own Messages API reads those blocks; a
// converted route has to carry them as ordinary tools or the model never sees them. A
// `tool_reference` names a tool already declared, so it adds nothing.
func inlineToolDefs(in obj) []any {
	var out []any
	scan := func(content any) {
		for _, b := range list(content) {
			blk := asObj(b)
			if str(blk["type"]) != "tool_addition" {
				continue
			}
			tool := asObj(blk["tool"])
			if str(tool["type"]) != "tool_definition" {
				continue
			}
			if def := asObj(tool["definition"]); def != nil {
				out = append(out, def)
			}
		}
	}
	scan(in["system"])
	for _, m := range list(in["messages"]) {
		scan(asObj(m)["content"])
	}
	return out
}
