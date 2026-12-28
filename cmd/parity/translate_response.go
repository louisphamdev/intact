//go:build parity || parity_translate

package main

import (
	"encoding/json"
	"math/rand"
	"strings"

	"github.com/louisphamdev/intact/internal/translate"
)

// The answers and the streams of internal/translate, and the requests of a Responses caller and to a Responses upstream.

// resReply is a translate.Reply as an argument.
type resReply struct {
	Model    string               `json:"model"`
	Input    int64                `json:"input"`
	Thinking bool                 `json:"thinking"`
	Names    []string             `json:"names"`
	Provider string               `json:"provider"`
	Search   *translate.WebSearch `json:"search"`
}

func (p resReply) reply() translate.Reply {
	out := translate.Reply{Model: p.Model, InputTokens: p.Input, Thinking: p.Thinking, Search: p.Search}
	if p.Provider != "" {
		out.Tools = translate.NewToolNames(p.Names, p.Provider)
	}
	return out
}

// resNames is the vocabulary of a Responses request, nil without a provider.
func resNames(body []byte, provider string) *translate.ToolNames {
	if provider == "" {
		return nil
	}
	return translate.NewToolNames(translate.ResponsesToolNames(body), provider)
}

func resTools(body, provider string) map[string]translate.ToolMeta {
	return translate.ResponsesTools([]byte(body), resNames([]byte(body), provider))
}

func init() {
	text := func(a []json.RawMessage, i int) string { return arg[string](a[i]) }
	body := func(a []json.RawMessage, i int) []byte { return []byte(arg[string](a[i])) }
	source := func(a []json.RawMessage) *trReader {
		return &trReader{text: text(a, 0), cuts: arg[[]int](a[1]), err: text(a, 2)}
	}
	stream := func(run func(dst translate.Flusher, src *trReader, a []json.RawMessage)) func(a []json.RawMessage) any {
		return func(a []json.RawMessage) any {
			var out trWriter
			run(&out, source(a), a)
			return trFixed(out.String())
		}
	}
	for name, f := range map[string]func(a []json.RawMessage) any{
		"AnthropicErrorType": func(a []json.RawMessage) any { return translate.AnthropicErrorType(arg[int](a[0]), text(a, 1)) },
		"Error":              func(a []json.RawMessage) any { return string(translate.Error(arg[int](a[0]), body(a, 1), text(a, 2))) },
		"AnthropicResponseToOpenAI": func(a []json.RawMessage) any {
			return trResult(translate.AnthropicResponseToOpenAI(body(a, 0)))
		},
		"OpenAIResponseToAnthropic": func(a []json.RawMessage) any {
			return trResult(translate.OpenAIResponseToAnthropic(body(a, 0), arg[resReply](a[1]).reply()))
		},
		"OpenAIResponseToResponses": func(a []json.RawMessage) any {
			return trResult(translate.OpenAIResponseToResponses(body(a, 0), resTools(text(a, 1), text(a, 2))))
		},
		"ReplyFor": func(a []json.RawMessage) any {
			r := translate.ReplyFor(body(a, 0), text(a, 1))
			return []any{r.Model, r.InputTokens, r.Thinking}
		},
		"OpenAIToResponses": func(a []json.RawMessage) any { return trResult(translate.OpenAIToResponses(body(a, 0))) },
		"ResponsesToOpenAI": func(a []json.RawMessage) any {
			opt := translate.HubOptions{ReplayReasoning: arg[bool](a[2])}
			return trResult(translate.ResponsesToOpenAIFor(body(a, 0), resNames(body(a, 0), text(a, 1)), opt))
		},
		"ResponsesTools": func(a []json.RawMessage) any {
			out := map[string]any{}
			for name, meta := range resTools(text(a, 0), text(a, 1)) {
				out[name] = []string{meta.Kind, meta.Name, meta.Namespace}
			}
			return []any{append([]string{}, translate.ResponsesToolNames(body(a, 0))...), out}
		},
		"AnthropicStreamToOpenAI": stream(func(dst translate.Flusher, src *trReader, _ []json.RawMessage) {
			translate.AnthropicStreamToOpenAI(dst, src)
		}),
		"ResponsesStreamToOpenAI": stream(func(dst translate.Flusher, src *trReader, _ []json.RawMessage) {
			translate.ResponsesStreamToOpenAI(dst, src)
		}),
		"OpenAIStreamToAnthropic": stream(func(dst translate.Flusher, src *trReader, a []json.RawMessage) {
			translate.OpenAIStreamToAnthropic(dst, src, arg[resReply](a[3]).reply())
		}),
		"OpenAIStreamToResponses": stream(func(dst translate.Flusher, src *trReader, a []json.RawMessage) {
			translate.OpenAIStreamToResponses(dst, src, resTools(text(a, 3), text(a, 4)))
		}),
		"CollectOpenAIStream": func(a []json.RawMessage) any { return trFixed(string(translate.CollectOpenAIStream(source(a)))) },
		"CollectResponsesStream": func(a []json.RawMessage) any {
			b, reason := translate.CollectResponsesStream(source(a))
			return []string{string(b), reason}
		},
	} {
		functions["translate."+name] = f
	}

	streamed := func(name string, events func(r trRand) string, more ...func(r trRand) any) {
		resAdd("translate."+name, func(r trRand) []any {
			text := events(r)
			args := []any{text, trCuts(r, text), trPick(r, "", "", "", "unexpected EOF", "read tcp: i/o timeout")}
			for _, f := range more {
				args = append(args, f(r))
			}
			return args
		})
	}
	reply := func(r trRand) any { return r.reply() }
	tools := func(r trRand) any {
		if r.chance(0.6) {
			return `{"tools":[{"type":"function","name":"exec_command"},{"type":"custom","name":"apply_patch"},{"type":"custom","name":"f"},{"type":"local_shell"},
				{"type":"namespace","name":"mcp__oracle","tools":[{"type":"function","name":"connect_to_db"},{"type":"custom","name":"x"}]}]}`
		}
		return r.json(map[string]any{"tools": r.responsesTools()})
	}
	provider := func(r trRand) any { return r.provider() }
	resAdd("translate.AnthropicErrorType", func(r trRand) []any { return []any{r.status(), r.errorType()} })
	resAdd("translate.Error", func(r trRand) []any {
		return []any{trPick(r, 400, 400, r.status()), r.body(r.errorBody()), trPick(r, translate.Anthropic, trPick(r, translate.Anthropic, translate.OpenAI, translate.Responses))}
	})
	resAdd("translate.AnthropicResponseToOpenAI", func(r trRand) []any { return []any{r.body(r.anthropicAnswer())} })
	resAdd("translate.OpenAIResponseToAnthropic", func(r trRand) []any { return []any{r.body(r.chatAnswer()), r.reply()} })
	resAdd("translate.OpenAIResponseToResponses", func(r trRand) []any { return []any{r.body(r.chatAnswer()), tools(r), r.provider()} })
	resAdd("translate.ReplyFor", func(r trRand) []any {
		thinking := r.object("type", trPick(r, "enabled", "adaptive", "disabled", ""), "budget_tokens", r.number())
		return []any{r.body(r.object("model", "m", "thinking", r.maybe(0.8, thinking), "messages", []any{r.text()})), trPick(r, "", "zencore/m")}
	})
	resAdd("translate.OpenAIToResponses", func(r trRand) []any { return []any{r.body(r.chatRequest())} })
	resAdd("translate.ResponsesToOpenAI", func(r trRand) []any { return []any{r.body(r.responsesRequest()), r.provider(), r.chance(0.5)} })
	resAdd("translate.ResponsesTools", func(r trRand) []any { return []any{r.body(r.responsesRequest()), r.provider()} })
	streamed("AnthropicStreamToOpenAI", trRand.anthropicStream)
	streamed("ResponsesStreamToOpenAI", trRand.responsesStream)
	streamed("OpenAIStreamToAnthropic", trRand.chatStream, reply)
	streamed("OpenAIStreamToResponses", trRand.chatStream, tools, provider)
	streamed("CollectOpenAIStream", trRand.chatStream)
	streamed("CollectResponsesStream", trRand.responsesStream)
}

func resAdd(name string, args func(r trRand) []any) {
	generators = append(generators, func(r *rand.Rand) (string, []any) { return name, args(trNew(r)) })
}

// ---- parts of answers

func (r trRand) status() int {
	return trPick(r, 0, 200, 400, 400, 400, 400, 401, 402, 403, 404, 413, 418, 422, 429, 499, 500, 502, 503, 504, 529)
}

func (r trRand) errorType() string {
	return trPick(r, "", "invalid_request_error", "authentication_error", "permission_error", "not_found_error", "request_too_large",
		"rate_limit_error", "api_error", "timeout_error", "overloaded_error", "billing_error", "rate_limit_exceeded", "requests", "tokens",
		"server_error", "insufficient_quota", "invalid_api_key", "BadRequestError", "context_length_exceeded")
}

func (r trRand) errorBody() any {
	message := r.errorText()
	if r.chance(0.1) {
		return r.object("object", "error", "message", message, "type", r.errorType(), "code", trPick[any](r, nil, json.Number("400")))
	}
	if r.chance(0.1) {
		return r.object("error", message)
	}
	return r.object("type", r.maybe(0.3, "error"), "error", r.object("message", message, "type", r.maybe(0.8, r.errorType()), "param", nil,
		"code", r.maybe(0.6, trPick[any](r, nil, r.errorType(), "invalid_value", json.Number("400")))))
}

// errorText is a message of an upstream, often one about a prompt that is too long.
func (r trRand) errorText() string {
	if r.chance(0.2) {
		return r.text()
	}
	n := func() string {
		return trPick(r, "8192", "9000", "131072", "131,072", "140,000", "200000", "1", "99999999999999999999", ",", "many", "8,192,")
	}
	part := func() string {
		return trPick(r, "This model's maximum context length is "+n()+" tokens. ", "However, you requested "+n()+" tokens ("+n()+" in the messages, "+
			n()+" in the completion). ", "However, your messages resulted in "+n()+" tokens. ", "Your input exceeds the context window of this model. ",
			"It exceeds the model's context window of "+n()+". ", "Your request exceeded model token limit: "+n()+" (requested: "+n()+") ",
			"The input token count ("+n()+") exceeds the maximum number of tokens allowed ("+n()+"). ", "context_length_exceeded ", "Context Length Exceeded ",
			"prompt is too long: "+n()+" tokens > "+n()+" maximum ", "Prompt is too long ", "The prompt has "+n()+" tokens. ", n()+" tokens in your prompt. ",
			"Input is too large. ", "Rate limit reached: limit "+n()+", requested "+n()+". ", "The context window has\n"+n()+" tokens. ", "\u00a0 no\u2028 ")
	}
	text := part()
	for r.chance(0.5) {
		text += part()
	}
	switch r.Intn(8) {
	case 0:
		return "Invalid value for 'tool_choice': '" + text + "' is not a tool."
	case 1:
		return `Unknown tool "` + text + `" in tool_choice.` + trPick(r, "", part())
	case 2:
		return "litellm.BadRequestError: OpenAIException - {'error': {" + trPick(r, "", "'code': 'x', ") + "'message': \"" + text + "\", 'type': 'x'}}"
	case 3:
		return `AnthropicException - {"type":"error","error" : {"type":"invalid_request_error", "message":"` + text + `"}}` + trPick(r, "", part())
	case 4:
		return "OpenAIException - {'error': {'message': '" + strings.ReplaceAll(text, "'", trPick(r, "", `\'`)) + "'}}"
	}
	return text
}

func (r trRand) reply() any {
	out := resReply{Model: trPick(r, "", "zencore/m"), Input: int64(r.Intn(5000)), Thinking: r.chance(0.7), Names: []string{}, Provider: r.provider()}
	for range r.Intn(5) {
		out.Names = append(out.Names, r.toolName())
	}
	if r.chance(0.25) {
		out.Search = &translate.WebSearch{Query: r.text(), Results: []translate.WebResult{}, Failure: trPick(r, "", "", "no key")}
		for range r.Intn(3) {
			out.Search.Results = append(out.Search.Results, translate.WebResult{Title: r.text(), URL: "https://a.b/?c=1&d", Snippet: r.text(), Age: trPick(r, "", "2 days")})
		}
	}
	return out
}

func (r trRand) provider() string {
	return trPick(r, "", "codex", "antigravity", "anthropic", "zencore")
}

func (r trRand) toolName() string {
	if r.chance(0.4) {
		return trPick(r, "exec_command", "apply_patch", "f", "local_shell", "mcp__oracle__connect_to_db", "mcp__oracle__x")
	}
	return trPick(r, "Read", "Bash", "Grep", "shell", "read_file", "exec_command", "apply_patch", "local_shell", "mcp__oracle__connect_to_db", "", "chữ.tool/x",
		strings.Repeat("long_tool_name_", 5), "f")
}

func (r trRand) toolID() string {
	return trPick(r, "call_1", "call_2", "toolu_01", "functions.get_weather:0", "functions.get_weather|0", "", "é")
}

// arguments is the text of tool arguments, as models write them.
func (r trRand) arguments() string {
	if r.chance(0.3) {
		return trPick(r, `{"input":"raw"}`, `{"command":"ls -la"}`, `{"command":["ls"]}`, `{"a":`, `{"input":"cut`)
	}
	return trPick(r, "", "{}", `{"cmd":"ls"}`, `{"input":"*** Begin Patch\n+é\n"}`, "{\"input\":\"raw\nline\tand \x01\"}", `{"input":5}`, "{bad", "null", "[1]", " ",
		`{"command":["bash","-lc","ls"],"timeout_ms":1000.0,"workdir":"/x"}`, `{"command":"ls -la","timeout_ms":1.50}`, `{"command":[]}`, `{"command":""}`,
		`{"b":1.0,"a":2.50,"z":"<&>"} x`, "{\n\"a\":\n1}", `{"n":1e+999}`, `{"n":12345678901234567890}`, "plain text", `{"a":"😀 \ud83d"}`)
}

func (r trRand) count() any {
	return trPick[any](r, json.Number("0"), json.Number("1"), json.Number("7"), json.Number("120"), json.Number("5000"), r.number())
}

func (r trRand) chatUsage() any {
	return r.object("prompt_tokens", r.count(), "completion_tokens", r.count(), "total_tokens", r.count(),
		"prompt_tokens_details", r.maybe(0.5, r.object("cached_tokens", r.maybe(0.8, r.count()), "cache_write_tokens", r.maybe(0.3, r.count()))),
		"completion_tokens_details", r.maybe(0.4, r.object("reasoning_tokens", r.count())))
}

func (r trRand) anthropicUsage() any {
	return r.object("input_tokens", r.maybe(0.8, r.count()), "output_tokens", r.maybe(0.8, r.count()), "cache_read_input_tokens", r.maybe(0.5, r.count()),
		"cache_creation_input_tokens", r.maybe(0.3, r.count()))
}

func (r trRand) responsesUsage() any {
	return r.object("input_tokens", r.count(), "output_tokens", r.count(), "input_tokens_details", r.maybe(0.5, r.object("cached_tokens", r.count())),
		"output_tokens_details", r.maybe(0.5, r.object("reasoning_tokens", r.count())))
}

func (r trRand) finish() any {
	return trPick[any](r, "stop", "stop", "length", "tool_calls", "tool_calls", "function_call", "content_filter", "error", "", nil)
}

func (r trRand) anthropicStop() any {
	return trPick[any](r, "end_turn", "stop_sequence", "max_tokens", "tool_use", "pause_turn", "refusal", "model_context_window_exceeded", nil)
}

func (r trRand) anthropicAnswer() any {
	content := r.some(5, func() any {
		return trPick(r, r.object("type", "text", "text", r.text()), r.object("type", "thinking", "thinking", r.text(), "signature", "s"),
			r.object("type", "tool_use", "id", r.toolID(), "name", r.toolName(), "input", trPick[any](r, r.object("q", r.number(), "<", r.text()), nil, []any{})),
			r.object("type", "server_tool_use", "id", "x"))
	})
	return r.object("id", trPick(r, "msg_1", "x", "msg_msg_2", ""), "type", "message", "model", "claude", "content", content,
		"stop_reason", r.anthropicStop(), "usage", r.maybe(0.8, r.anthropicUsage()))
}

// reasoning puts the thinking of a message under one of its names.
func (r trRand) reasoning(msg map[string]any, text string) {
	switch r.Intn(4) {
	case 0:
		msg["reasoning_content"] = text
	case 1:
		msg["reasoning"] = text
	case 2:
		msg["reasoning_details"] = []any{map[string]any{"type": "reasoning.text", "text": text}, r.other(), map[string]any{"text": r.text()}}
	default:
		msg["reasoning_content"], msg["reasoning"] = trPick(r, "", text), text
	}
}

func (r trRand) chatAnswer() any {
	if r.chance(0.05) {
		return r.errorBody()
	}
	content := trPick[any](r, r.text(), r.text(), nil, r.some(3, func() any { return r.object("type", "text", "text", r.text()) }))
	calls := r.some(3, func() any {
		return r.object("id", r.maybe(0.9, r.toolID()), "type", "function", "function", r.object("name", r.toolName(), "arguments", r.arguments()))
	})
	msg := r.object("role", "assistant", "content", content, "refusal", r.maybe(0.2, trPick[any](r, nil, "I cannot")), "tool_calls", r.maybe(0.6, calls),
		"function_call", r.maybe(0.1, r.object("name", r.toolName(), "arguments", r.arguments())))
	if r.chance(0.5) {
		r.reasoning(msg, r.text())
	}
	choices := []any{r.object("index", json.Number("0"), "message", msg, "finish_reason", r.finish())}
	if r.chance(0.05) {
		choices = nil
	}
	return r.object("id", trPick(r, "chatcmpl-1", "gen-2", "", "chatcmpl-"), "object", "chat.completion", "model", "up/m", "choices", choices,
		"usage", r.maybe(0.8, r.chatUsage()))
}

// ---- requests

func (r trRand) chatRequest() any {
	part := func() any {
		url := trPick(r, "https://a.b/c.png", "data:image/png;base64,QUJD", "")
		return trPick(r, r.object("type", "text", "text", r.text()), r.object("type", trPick(r, "input_text", "output_text", "audio"), "text", r.text()),
			r.object("type", "image_url", "image_url", trPick[any](r, url, r.object("url", url, "detail", r.maybe(0.5, trPick(r, "high", ""))))))
	}
	content := func() any { return trPick[any](r, r.text(), r.text(), nil, r.some(4, part)) }
	call := func() any {
		return r.object("id", r.toolID(), "type", "function", "function", r.object("name", r.toolName(), "arguments", r.maybe(0.9, r.arguments())))
	}
	messages := r.some(7, func() any {
		role := trPick(r, "system", "developer", "user", "user", "assistant", "assistant", "tool", "function")
		msg := r.object("role", role, "content", content())
		if role == "assistant" && r.chance(0.6) {
			msg["tool_calls"] = r.some(3, call)
		}
		if role == "tool" {
			msg["tool_call_id"] = r.toolID()
		}
		return msg
	})
	schema := r.object("type", "object", "properties", r.object("a", r.object("type", "string")), "minimum", r.number())
	tools := r.some(3, func() any {
		return r.object("type", "function", "function", r.object("name", r.toolName(), "description", r.maybe(0.7, r.text()), "parameters", r.maybe(0.8, schema),
			"strict", r.maybe(0.4, trPick[any](r, true, false, nil))))
	})
	if r.chance(0.05) {
		tools = []any{map[string]any{"type": "web_search"}}
	}
	format := r.object("type", trPick(r, "json_schema", "json_schema", "json_object", "text"), "json_schema", r.maybe(0.9, r.object("name", r.maybe(0.8, r.text()),
		"schema", r.maybe(0.9, schema), "strict", r.maybe(0.5, trPick[any](r, true, false, nil)))))
	return r.object("model", "gpt", "messages", messages, "tools", r.maybe(0.6, tools),
		"tool_choice", r.maybe(0.5, trPick[any](r, "auto", "none", "", nil, r.object("type", "function", "function", r.object("name", r.toolName())))),
		"reasoning_effort", r.maybe(0.4, trPick[any](r, "low", "high", "none", "")), "verbosity", r.maybe(0.2, trPick(r, "low", "")),
		"response_format", r.maybe(0.4, format), "parallel_tool_calls", r.maybe(0.3, trPick[any](r, true, false, nil)), "service_tier", r.maybe(0.2, "flex"),
		"prompt_cache_key", r.maybe(0.2, r.text()), "safety_identifier", r.maybe(0.2, nil), "temperature", json.Number("0.7"))
}

func (r trRand) responsesTools() []any {
	params := r.object("type", "object", "properties", r.object("cmd", r.object("type", "string")))
	function := func() any {
		return r.object("type", "function", "name", r.toolName(), "description", r.maybe(0.7, r.text()), "strict", r.maybe(0.4, trPick[any](r, true, false, nil)),
			"parameters", r.maybe(0.8, params))
	}
	return r.some(6, func() any {
		format := r.object("type", trPick(r, "grammar", "text"), "syntax", "lark", "definition", trPick(r, "start: x", ""))
		return trPick[any](r, function(), function(), r.object("type", "custom", "name", trPick(r, "apply_patch", r.toolName()), "description", r.maybe(0.7, r.text()),
			"format", r.maybe(0.8, format)), r.object("type", "local_shell"), r.object("type", trPick(r, "web_search", "tool_search")),
			r.object("type", "namespace", "name", trPick(r, "mcp__oracle", "mcp__", ""), "tools", r.some(3, func() any {
				return trPick(r, r.object("type", "function", "name", trPick(r, "connect_to_db", r.toolName()), "parameters", params), r.object("type", "custom", "name", "apply_patch"),
					r.object("type", "namespace", "name", "inner", "tools", []any{function()}))
			})))
	})
}

func (r trRand) responsesRequest() any {
	part := func() any {
		url := trPick(r, "https://a.b/c.png", "data:image/png;base64,QUJD", "")
		return trPick[any](r, r.text(), r.object("type", trPick(r, "input_text", "output_text", "refusal"), "text", r.text()), r.object("type", "input_text", "text", r.text()),
			r.object("type", "input_image", "image_url", trPick[any](r, url, url, r.object("url", url)), "url", r.maybe(0.3, url), "text", r.maybe(0.1, r.text())),
			r.object("type", "input_file", "filename", r.maybe(0.8, r.text()), "file_data", "QUJD"), r.object("type", "x", "b", r.number(), "a", "<"))
	}
	output := func() any {
		return trPick[any](r, r.text(), r.text(), r.some(4, part), nil, r.number(), r.object("b", r.number(), "a", r.text()))
	}
	id := func() string { return trPick(r, "c1", "c1", "c2", "c2", "c3", "") }
	message := func(role string) any {
		return r.object("type", r.maybe(0.8, "message"), "role", role, "content", trPick[any](r, r.text(), r.some(4, part)))
	}
	call := func() any {
		return r.object("type", "function_call", "call_id", r.maybe(0.9, id()), "id", r.maybe(0.5, "fc_1"), "name", r.toolName(), "namespace", r.maybe(0.2, "mcp__oracle"),
			"arguments", r.arguments())
	}
	input := r.some(12, func() any {
		switch r.Intn(13) {
		case 0:
			return r.text()
		case 1, 2:
			return message("user")
		case 3:
			return message(trPick(r, "assistant", "assistant", "system", "developer", "critic"))
		case 4, 5, 6:
			return call()
		case 7:
			return r.object("type", "custom_tool_call", "call_id", id(), "name", "apply_patch", "input", trPick[any](r, r.text(), output()))
		case 8:
			return r.object("type", "local_shell_call", "call_id", id(), "action", r.object("type", "exec", "command", trPick[any](r, []any{"ls"}, nil),
				"working_directory", r.maybe(0.5, trPick[any](r, "/x", nil)), "timeout_ms", r.maybe(0.5, r.number())))
		case 9, 10, 11:
			return r.object("type", trPick(r, "function_call_output", "custom_tool_call_output", "local_shell_call_output"), "call_id", id(), "output", output(),
				"status", r.maybe(0.3, trPick(r, "completed", "incomplete")))
		}
		return trPick(r, r.object("type", "reasoning", "encrypted_content", "gAAA", "summary", r.some(3, func() any { return r.object("type", "summary_text", "text", r.text()) })),
			r.object("type", "additional_tools", "tools", r.responsesTools()), r.object("type", "web_search_call", "id", "ws_1"))
	})
	if r.chance(0.3) {
		// Parallel calls, each with its reasoning before it.
		think := func() any {
			return r.object("type", "reasoning", "summary", []any{r.object("type", "summary_text", "text", trPick(r, "First.", "Then.", r.text()))})
		}
		input = append(input, think(), call(), think(), call(), think())
	}
	schema := r.object("type", "object", "maximum", r.number())
	format := r.object("type", trPick(r, "json_schema", "json_schema", "json_object", "text"), "name", r.maybe(0.8, r.text()), "schema", r.maybe(0.8, schema),
		"strict", r.maybe(0.5, trPick[any](r, true, false, nil)))
	choice := trPick[any](r, "auto", "required", nil, r.object("type", trPick(r, "function", "custom", "none", "auto", "required", "allowed_tools", "web_search"),
		"name", r.toolName(), "namespace", r.maybe(0.3, "mcp__oracle"), "mode", trPick(r, "auto", "required")))
	return r.object("model", "m", "instructions", r.maybe(0.7, r.text()), "stream", r.maybe(0.8, trPick[any](r, true, false, nil)), "input", trPick[any](r, input, input, input, input, r.text()),
		"tools", r.maybe(0.7, r.responsesTools()), "tool_choice", r.maybe(0.5, choice), "parallel_tool_calls", r.maybe(0.5, trPick[any](r, true, false)),
		"max_output_tokens", r.maybe(0.4, trPick(r, r.number(), nil)), "temperature", r.maybe(0.3, trPick(r, r.number(), nil)), "top_p", r.maybe(0.2, r.number()),
		"reasoning", r.maybe(0.5, r.object("effort", trPick(r, "low", "high", "none", ""), "summary", "auto")),
		"text", r.maybe(0.4, r.object("format", format, "verbosity", "low")))
}

// ---- streams

// resEvent is one event of a stream. data is a JSON value, or a text that goes out as it is.
type resEvent struct {
	name string
	data any
}

// resRaw is data that is no JSON value of the generator.
type resRaw string

// sse writes a stream as upstreams do: with any of the line ends, comments, pings and events in several data lines. A
// source with bad values also writes broken events, and a stream that ends anywhere.
func (r trRand) sse(events []resEvent, named bool) string {
	end := trPick(r, "\n", "\n", "\n", "\r\n", "\r\n", "\r")
	colon := trPick(r, ": ", ": ", ":")
	mixed := r.chance(0.1)
	var b strings.Builder
	line := func(s string) {
		b.WriteString(s)
		if mixed {
			end = trPick(r, "\n", "\r\n", "\r")
		}
		b.WriteString(end)
	}
	for _, e := range events {
		switch {
		case r.chance(0.03):
			line(": ping")
			line("")
		case r.chance(0.02):
			line("id: 7")
			line("retry:5")
		case r.bad > 0 && r.chance(0.03):
			line("data" + colon + trPick(r, "not json", "{", `{"a":`, "null", "[]", "", " [DONE] x"))
			line("")
		case r.bad > 0 && r.chance(0.02):
			line("event" + colon + trPick(r, "error", "response.completed", " "))
			line("")
		}
		if named || e.name != "" && r.chance(0.02) {
			line("event" + colon + e.name + trPick(r, "", "", " "))
		}
		text, ok := e.data.(resRaw)
		if !ok {
			text = resRaw(r.json(e.data))
		}
		for _, part := range strings.Split(strings.ReplaceAll(string(text), "\r\n", "\n"), "\n") {
			line("data" + colon + part)
		}
		if r.bad == 0 || !r.chance(0.02) {
			line("")
		}
	}
	text := b.String()
	if r.chance(0.2) {
		text = strings.TrimRight(text, "\r\n") + trPick(r, "", end)
	}
	if r.bad > 0 && r.chance(0.15) {
		text = strings.ToValidUTF8(text[:r.Intn(len(text)+1)], "")
	}
	return text
}

// pieces cuts a text as a model streams it.
func (r trRand) pieces(text string) []string {
	all := []string{}
	for len(text) > 0 {
		n := 1 + r.Intn(12)
		for n < len(text) && text[n]&0xc0 == 0x80 {
			n++
		}
		n = min(n, len(text))
		all, text = append(all, text[:n]), text[n:]
	}
	if len(all) == 0 || r.chance(0.05) {
		all = append(all, "")
	}
	return all
}

// chatStream is a stream of Chat Completions chunks.
func (r trRand) chatStream() string {
	id, model := trPick(r, "chatcmpl-1", "gen-2", ""), trPick(r, "up/m", "")
	events := []resEvent{}
	emit := func(delta any, finish, usage any) {
		choice := r.object("index", json.Number("0"), "delta", delta, "finish_reason", finish)
		events = append(events, resEvent{"", r.object("id", id, "object", "chat.completion.chunk", "created", json.Number("5"), "model", model,
			"choices", []any{choice}, "usage", usage)})
	}
	if r.chance(0.8) {
		emit(map[string]any{"role": "assistant", "content": trPick[any](r, "", nil)}, nil, trNone)
	}
	for range r.Intn(4) {
		switch r.Intn(5) {
		case 0, 1:
			for _, piece := range r.pieces(r.text()) {
				delta := map[string]any{}
				r.reasoning(delta, piece)
				if r.chance(0.05) {
					delta["content"] = r.text()
				}
				emit(delta, nil, trNone)
			}
		case 2, 3:
			key := trPick(r, "content", "content", "content", "content", "refusal")
			for _, piece := range r.pieces(r.text()) {
				emit(r.object(key, piece, "role", r.maybe(0.2, "assistant"), "refusal", r.maybe(0.02, piece)), trPick[any](r, nil, trNone), trNone)
			}
		default:
			r.chatCalls(emit)
		}
	}
	usage := r.maybe(0.8, r.chatUsage())
	apart := r.chance(0.6)
	if r.chance(0.9) {
		last := usage
		if apart {
			last = trPick[any](r, nil, trNone)
		}
		emit(map[string]any{}, r.finish(), last)
	}
	if apart {
		events = append(events, resEvent{"", r.object("id", id, "model", model, "choices", []any{}, "usage", usage)})
	}
	if r.chance(0.07) {
		events = append(events[:r.Intn(len(events)+1)], resEvent{"error", r.errorBody()})
	}
	if r.chance(0.85) {
		events = append(events, resEvent{"", resRaw(trPick(r, "[DONE]", "[DONE]", " [DONE]  "))})
	}
	if r.chance(0.05) {
		emit(map[string]any{"content": "after the end"}, "stop", trNone)
	}
	return r.sse(events, false)
}

// chatCalls streams parallel tool calls, with their arguments in pieces and sometimes mixed.
func (r trRand) chatCalls(emit func(delta any, finish, usage any)) {
	if r.chance(0.1) {
		name := r.maybe(0.9, r.toolName())
		for _, piece := range r.pieces(r.arguments()) {
			emit(map[string]any{"function_call": r.object("name", name, "arguments", piece)}, nil, trNone)
			name = trNone
		}
		return
	}
	type part struct {
		call  int
		first bool
		text  string
	}
	parts := []part{}
	calls := 1 + r.Intn(3)
	for call := range calls {
		for i, piece := range r.pieces(r.arguments()) {
			parts = append(parts, part{call, i == 0, piece})
		}
	}
	if r.chance(0.3) {
		// The first parts keep their order, the others mix.
		r.Shuffle(len(parts), func(i, j int) {
			if !parts[i].first && !parts[j].first {
				parts[i], parts[j] = parts[j], parts[i]
			}
		})
	}
	indexed, repeated := r.chance(0.85), r.chance(0.1)
	base := trPick(r, 0, 0, 0, 0, 1, 126, -1)
	ids := []string{r.toolID(), "call_a", "call_b"}
	names := []string{r.toolName(), r.toolName(), r.toolName()}
	open := []any{}
	for i, p := range parts {
		opens := p.first || repeated
		call := r.object("index", r.maybe(resIf(indexed), base+p.call), "id", r.maybe(resIf(opens), ids[p.call]), "type", r.maybe(resIf(opens), "function"),
			"function", r.object("name", r.maybe(resIf(opens), names[p.call]), "arguments", p.text))
		open = append(open, call)
		if i == len(parts)-1 || r.chance(0.9) {
			emit(r.object("tool_calls", open), nil, trNone)
			open = []any{}
		}
	}
}

func resIf(b bool) float64 {
	if b {
		return 1
	}
	return 0
}

// anthropicStream is a Messages event stream.
func (r trRand) anthropicStream() string {
	events := []resEvent{}
	emit := func(typ string, more ...any) {
		events = append(events, resEvent{typ, r.object(append([]any{"type", typ}, more...)...)})
	}
	if r.chance(0.95) {
		emit("message_start", "message", r.object("id", "msg_1", "model", "claude", "usage", r.maybe(0.9, r.anthropicUsage())))
	}
	for i := range r.Intn(5) {
		index := trPick(r, i, i, i, i, i, 0)
		var block any
		var deltas []any
		switch r.Intn(4) {
		case 0:
			block = r.object("type", "text", "text", "")
			for _, piece := range r.pieces(r.text()) {
				deltas = append(deltas, r.object("type", "text_delta", "text", piece))
			}
		case 1:
			block = r.object("type", "thinking", "thinking", "")
			for _, piece := range r.pieces(r.text()) {
				deltas = append(deltas, r.object("type", "thinking_delta", "thinking", piece))
			}
			deltas = append(deltas, r.object("type", "signature_delta", "signature", "s"))
		default:
			block = r.object("type", trPick(r, "tool_use", "tool_use", "server_tool_use"), "id", r.toolID(), "name", r.toolName(), "input", map[string]any{})
			for _, piece := range r.pieces(r.arguments()) {
				deltas = append(deltas, r.object("type", "input_json_delta", "partial_json", piece))
			}
		}
		emit("content_block_start", "index", index, "content_block", block)
		for _, delta := range deltas {
			emit("content_block_delta", "index", index, "delta", delta)
			if r.chance(0.05) {
				emit("ping")
			}
		}
		emit("content_block_stop", "index", index)
	}
	if r.chance(0.9) {
		emit("message_delta", "delta", r.object("stop_reason", r.anthropicStop(), "stop_sequence", nil), "usage", r.maybe(0.9, r.anthropicUsage()))
	}
	if r.chance(0.9) {
		emit("message_stop")
	}
	if r.chance(0.08) {
		events = events[:r.Intn(len(events)+1)]
		emit("error", "error", r.object("type", r.errorType(), "message", r.errorText()))
	}
	if r.chance(0.05) {
		emit("content_block_delta", "index", 0, "delta", r.object("type", "text_delta", "text", "after the end"))
	}
	return r.sse(events, r.chance(0.8))
}

// responsesStream is a Responses event stream.
func (r trRand) responsesStream() string {
	events := []resEvent{}
	named, untyped := r.chance(0.8), r.chance(0.1)
	emit := func(typ string, more ...any) {
		event := r.object(more...)
		if !named || !untyped {
			event["type"] = typ
		}
		events = append(events, resEvent{typ, event})
	}
	response := func(more ...any) any {
		return r.object(append([]any{"id", trPick(r, "resp_1", "x", ""), "model", trPick(r, "gpt", "")}, more...)...)
	}
	if r.chance(0.8) {
		emit("response.created", "response", response("status", "in_progress"))
		emit("response.in_progress", "response", response("status", "in_progress"))
	}
	items := []any{}
	for i := range r.Intn(5) {
		id := trPick(r, "item_1", "item_2", "item_3", "")
		var item map[string]any
		switch r.Intn(5) {
		case 0:
			emit("response.output_item.added", "output_index", i, "item", r.object("id", id, "type", "reasoning", "summary", []any{}))
			for _, piece := range r.pieces(r.text()) {
				emit(trPick(r, "response.reasoning_summary_text.delta", "response.reasoning_text.delta"), "item_id", id, "delta", piece)
			}
			item = r.object("id", id, "type", "reasoning", "summary", []any{}, "encrypted_content", "gAAA")
		case 1, 2:
			if r.chance(0.8) {
				emit("response.output_item.added", "output_index", i, "item", r.object("id", id, "type", "message", "content", []any{}))
			}
			text := r.text()
			for _, piece := range r.pieces(text) {
				emit("response.output_text.delta", "item_id", id, "delta", piece)
			}
			item = r.object("id", id, "type", "message", "content", []any{r.object("type", "output_text", "text", text, "annotations", []any{})})
		default:
			typ, key, delta := "function_call", "arguments", "response.function_call_arguments.delta"
			if r.chance(0.3) {
				typ, key, delta = "custom_tool_call", "input", "response.custom_tool_call_input.delta"
			}
			args := r.arguments()
			emit("response.output_item.added", "output_index", i, "item", r.object("id", id, "type", typ, "call_id", r.toolID(), "name", r.toolName()))
			if r.chance(0.8) {
				for _, piece := range r.pieces(args) {
					emit(delta, "item_id", trPick(r, id, id, id, id, "other"), "delta", piece)
				}
			}
			item = r.object("id", id, "type", typ, "call_id", r.toolID(), "name", r.toolName(), key, args)
		}
		if r.chance(0.9) {
			emit("response.output_item.done", "output_index", i, "item", item)
		}
		items = append(items, item)
	}
	if r.chance(0.5) {
		items = []any{}
	}
	switch r.Intn(12) {
	case 0:
		emit("response.failed", "response", response("status", "failed", "error", r.maybe(0.8, r.object("message", r.errorText()))))
	case 1:
		emit("error", "error", r.maybe(0.5, r.object("message", r.errorText())), "message", r.maybe(0.7, r.errorText()))
	case 2, 3, 4:
		reason := trPick(r, "max_output_tokens", "max_output_tokens", "content_filter", "")
		emit("response.incomplete", "response", response("status", "incomplete", "output", items, "incomplete_details", r.object("reason", reason),
			"usage", r.maybe(0.7, trPick[any](r, r.responsesUsage(), map[string]any{"output_tokens": 0}))))
	case 5:
	default:
		status := trPick(r, "completed", "completed", "completed", "completed", "completed", "completed", "failed", "cancelled")
		emit(trPick(r, "response.completed", "response.completed", "response.completed", "response.done"), "response", response("status", status, "output", items,
			"error", r.maybe(resIf(status == "failed")*0.8, r.object("message", r.errorText())), "usage", r.maybe(0.9, r.responsesUsage())))
	}
	if r.chance(0.05) {
		emit("response.output_text.delta", "delta", "after the end")
	}
	return r.sse(events, named)
}
