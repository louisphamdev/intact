//go:build parity || parity_translate

package main

import (
	"encoding/base64"
	"encoding/json"
	"math/rand"
	"strings"

	"github.com/louisphamdev/intact/internal/translate"
)

// The requests of internal/translate, the tool names, and the whole Gemini route.

// reqSigs is a translate.Signatures. put lists what a stream recorded.
type reqSigs struct {
	known map[string]string
	put   []string
}

func (s *reqSigs) Get(id string) string { return s.known[id] }
func (s *reqSigs) Put(id, sig string)   { s.put = append(s.put, trFixed(id+"="+sig)) }

// reqNames is the vocabulary of these tools, nil without a provider.
func reqNames(tools []string, provider string) *translate.ToolNames {
	if provider == "" {
		return nil
	}
	return translate.NewToolNames(tools, provider)
}

func init() {
	for name, f := range map[string]func(body []byte, a []json.RawMessage) any{
		"Stream": func(body []byte, _ []json.RawMessage) any { return translate.Stream(body) },
		"OpenAIToAnthropicFor": func(body []byte, a []json.RawMessage) any {
			return trResult(translate.OpenAIToAnthropicFor(body, translate.AnthropicOptions{Adaptive: arg[bool](a[1])}))
		},
		"AnthropicToolNames": func(body []byte, _ []json.RawMessage) any {
			return append([]string{}, translate.AnthropicToolNames(body)...)
		},
		"AnthropicToOpenAIFor": func(body []byte, a []json.RawMessage) any {
			names := reqNames(translate.AnthropicToolNames(body), arg[string](a[1]))
			return trResult(translate.AnthropicToOpenAIFor(body, names, translate.HubOptions{ReplayReasoning: arg[bool](a[2])}))
		},
		"WithoutBlankText":          func(body []byte, _ []json.RawMessage) any { return string(translate.WithoutBlankText(body)) },
		"WithoutNamelessToolUse":    func(body []byte, _ []json.RawMessage) any { return string(translate.WithoutNamelessToolUse(body)) },
		"WithoutDuplicateReasoning": func(body []byte, _ []json.RawMessage) any { return string(translate.WithoutDuplicateReasoning(body)) },
		"WithoutReasoningContent":   func(body []byte, _ []json.RawMessage) any { return string(translate.WithoutReasoningContent(body)) },
		"WithoutUnsignedThinking":   func(body []byte, _ []json.RawMessage) any { return string(translate.WithoutUnsignedThinking(body)) },
		"HealResponsesCallOutputs": func(body []byte, _ []json.RawMessage) any {
			healed, changed := translate.HealResponsesCallOutputs(body)
			return []any{string(healed), changed}
		},
		"ExpandGatewayCompactions": func(body []byte, a []json.RawMessage) any {
			return trResult(translate.ExpandGatewayCompactions(body, arg[bool](a[1])))
		},
		"EncodeCompaction": func(summary []byte, _ []json.RawMessage) any { return translate.EncodeCompaction(string(summary)) },
		"DecodeCompaction": func(capsule []byte, _ []json.RawMessage) any {
			return outcome(translate.DecodeCompaction(string(capsule)))
		},
		"ShortenChatToolNames": func(body []byte, _ []json.RawMessage) any {
			short, back := translate.ShortenChatToolNames(body)
			return []any{string(short), back}
		},
		"ShortToolName": func(name []byte, _ []json.RawMessage) any { return translate.ShortToolName(string(name)) },
		"GeminiCutNames": func(body []byte, a []json.RawMessage) any {
			return reqBack(translate.GeminiCutNames(body), arg[[]string](a[1]))
		},
		"CleanGeminiSchema": func(schema []byte, _ []json.RawMessage) any {
			d := json.NewDecoder(strings.NewReader(string(schema)))
			d.UseNumber()
			var v any
			if err := d.Decode(&v); err != nil {
				panic(err)
			}
			return translate.CleanGeminiSchema(v)
		},
		"OpenAIToGemini": func(body []byte, a []json.RawMessage) any {
			names := reqNames(arg[[]string](a[2]), arg[string](a[3]))
			return trResult(translate.OpenAIToGemini(body, &reqSigs{known: arg[map[string]string](a[1])}, names))
		},
		"GeminiStreamToOpenAI": func(text []byte, a []json.RawMessage) any {
			var out trWriter
			sigs := &reqSigs{put: []string{}}
			src := &trReader{text: string(text), cuts: arg[[]int](a[1]), err: arg[string](a[2])}
			translate.GeminiStreamToOpenAI(&out, src, sigs, reqNames(arg[[]string](a[3]), arg[string](a[4])))
			return []any{trFixed(out.String()), sigs.put}
		},
	} {
		functions["translate."+name] = func(a []json.RawMessage) any { return f([]byte(arg[string](a[0])), a) }
	}
	functions["translate.ToolNames"] = func(a []json.RawMessage) any {
		names, answers := reqNames(arg[[]string](a[0]), arg[string](a[1])), arg[[]string](a[2])
		sent := []string{}
		for _, n := range answers {
			sent = append(sent, names.ToProvider(n))
		}
		return []any{sent, reqBack(names, answers)}
	}

	add := func(name string, args func(r trRand) []any) {
		generators = append(generators, func(r *rand.Rand) (string, []any) { return "translate." + name, args(trNew(r)) })
	}
	chat := func(r trRand) []any { return []any{r.body(r.reqChat())} }
	messages := func(r trRand) []any { return []any{r.body(r.reqMessages())} }
	typed := func(r trRand) trRand { r.typed = true; return r }
	responses := func(r trRand) []any { return []any{typed(r).body(r.reqResponses())} }
	add("Stream", chat)
	for range 3 {
		add("OpenAIToAnthropicFor", func(r trRand) []any { return append(chat(r), r.Intn(2) == 0) })
		add("AnthropicToOpenAIFor", func(r trRand) []any { return append(messages(r), r.reqProvider(), r.Intn(2) == 0) })
		add("OpenAIToGemini", func(r trRand) []any {
			sigs := map[string]any{}
			for _, id := range r.some(3, func() any { return r.reqID() }) {
				sigs[id.(string)] = trPick(r, "sig", "c2ln", "")
			}
			return []any{r.body(reqOnlyCalls(r.reqChat())), sigs, r.reqTools(), r.reqProvider()}
		})
		add("CleanGeminiSchema", func(r trRand) []any { return []any{r.json(r.reqSchema(3, r.Intn(2) == 0))} })
		add("GeminiStreamToOpenAI", func(r trRand) []any {
			text := r.reqGeminiStream()
			return []any{text, trCuts(r, text), trPick(r, "", "", "", "unexpected EOF"), r.reqTools(), r.reqProvider()}
		})
		add("ToolNames", func(r trRand) []any {
			return []any{r.reqTools(), r.reqProvider(), r.some(12, func() any { return r.reqToolName() })}
		})
	}
	add("AnthropicToolNames", messages)
	add("WithoutBlankText", messages)
	add("WithoutBlankText", messages)
	add("WithoutNamelessToolUse", messages)
	add("WithoutUnsignedThinking", messages)
	add("WithoutDuplicateReasoning", chat)
	add("WithoutReasoningContent", chat)
	add("HealResponsesCallOutputs", responses)
	add("HealResponsesCallOutputs", responses)
	add("ExpandGatewayCompactions", func(r trRand) []any { return append(responses(r), r.Intn(2) == 0) })
	add("EncodeCompaction", func(r trRand) []any { return []any{r.text()} })
	add("DecodeCompaction", func(r trRand) []any { return []any{r.reqCapsule()} })
	add("ShortenChatToolNames", func(r trRand) []any { return chat(typed(r)) })
	add("ShortToolName", func(r trRand) []any { return []any{r.reqToolName()} })
	add("GeminiCutNames", func(r trRand) []any { return append(chat(r), r.reqTools()) })
}

func reqBack(names *translate.ToolNames, answers []string) []string {
	out := []string{}
	for _, n := range answers {
		out = append(out, names.ToClient(n))
	}
	return out
}

// reqOnlyCalls keeps only the objects of each tool_calls: the Go code panics at another value.
func reqOnlyCalls(v any) any {
	request, _ := v.(map[string]any)
	messages, _ := request["messages"].([]any)
	for _, m := range messages {
		if m, _ := m.(map[string]any); m != nil {
			calls, _ := m["tool_calls"].([]any)
			kept := []any{}
			for _, c := range calls {
				if _, ok := c.(map[string]any); ok {
					kept = append(kept, c)
				}
			}
			if calls != nil {
				m["tool_calls"] = kept
			}
		}
	}
	return v
}

func (r trRand) reqProvider() string {
	return trPick(r, "", "codex", "antigravity", "gemini", "google", "groq", "claude")
}

func (r trRand) reqID() string {
	return trPick(r, "call_1", "call_1", "call_2", "call_2", "c.3|x", "gọi:4", "toolu_ok-1", "")
}

var reqLong = strings.Repeat("a_long_name_", 5)

func (r trRand) reqToolName() string {
	switch r.Intn(6) {
	case 0:
		// The names that differ only behind the cut, for the upstream and for Gemini.
		return trPick(r, "mcp__server__", "", "9") + reqLong + trPick(r, "abcd", "abcde", "efghijk", "abcdefghijkl", "xyz.tool:one")
	case 1:
		return trPick(r, "get weather", "get_weather", "get.weather", "9lives", "_9lives", "é", "đọc_file", "-x", "", "a__b", "a__b__c", "mcp__github__create_issue")
	case 2:
		word := func() string {
			return trPick(r, "read", "Run", "shell", "write", "LS", "plan", "url", "deploy", "File", "todo", "ask", "skill", "2", "é")
		}
		return word() + trPick(r, "", "_", "-", ".", " ") + word() + trPick(r, "", "_"+word())
	}
	return trPick(r, "Bash", "PowerShell", "Read", "Write", "Edit", "MultiEdit", "NotebookEdit", "Grep", "Glob", "TodoWrite", "TaskList", "WebFetch",
		"WebSearch", "LSP", "Skill", "Agent", "AskUserQuestion", "Monitor", "shell", "apply_patch", "update_plan", "read_file", "list_dir",
		"glob_file_search", "rg", "run_shell_command", "grep_search", "list_directory", "write_file", "replace", "google_web_search", "write_todos",
		"ask_user", "activate_skill", "web_fetch", "str_replace_editor", "filePath", "ReadFile", "runCommand", "webSearch")
}

func (r trRand) reqTools() []any { return r.some(8, func() any { return r.reqToolName() }) }

func (r trRand) reqModel() string {
	return trPick(r, "gpt-5.6", "gemini-3-pro", "Claude-opus-5-5", "m")
}

func (r trRand) reqArguments() string {
	return trPick(r, `{"a":1}`, `{"b":1.0,"a":"<x>"}`, ` {"path":"é"} `, "", " ", "{", "[1]", `{"a":1} x`, "null", `"text"`, `{"n":99999999999999999999}`, `{"n":1e+999}`)
}

func (r trRand) reqImageURL() string {
	return trPick(r, "data:image/png;base64,QUJD", "data:image/png;base64,", "data:text/plain,abc", "data:nothing", "https://example.com/a.png?x=1&y=2", "")
}

// reqContent is the content of a chat message.
func (r trRand) reqContent() any {
	switch r.Intn(8) {
	case 0:
		return nil
	case 1, 2:
		return r.some(4, func() any {
			switch r.Intn(4) {
			case 0:
				if r.Intn(3) == 0 {
					return r.object("type", "image_url", "image_url", r.reqImageURL())
				}
				return r.object("type", "image_url", "image_url", r.object("url", r.reqImageURL(), "detail", r.maybe(0.3, "low")))
			case 1:
				return trPick[any](r, r.object("type", trPick(r, "input_audio", "refusal", "")), "bare text", nil)
			}
			return r.object("type", trPick(r, "text", "text", "input_text", "output_text"), "text", r.text())
		})
	}
	return r.text()
}

// reqChat is a Chat Completions request.
func (r trRand) reqChat() any {
	msgs := []any{}
	for n := r.Intn(6); n > 0; n-- {
		switch r.Intn(8) {
		case 0, 1:
			msgs = append(msgs, r.object("role", trPick(r, "system", "developer"), "content", r.reqContent()))
		case 2, 3:
			msgs = append(msgs, r.object("role", "user", "content", r.reqContent(), "reasoning", r.maybe(0.1, "x")))
		case 4:
			msgs = append(msgs, r.object("role", "tool", "tool_call_id", r.reqID(), "content", r.reqContent()))
		case 5:
			if r.Intn(8) == 0 {
				msgs = append(msgs, trPick[any](r, r.object("role", trPick(r, "function", "", "ro\"le\n\u00e9\u200b"), "content", "x"), "bare", nil))
				continue
			}
			fallthrough
		default:
			// A turn with calls, most of them answered, sometimes in another order or with a message between.
			ids := r.some(3, func() any { return r.reqID() })
			calls := []any{}
			for _, id := range ids {
				calls = append(calls, r.object("id", id, "type", "function", "function", r.object("name", r.reqToolName(), "arguments", r.reqArguments())))
			}
			var list any = calls
			if len(calls) == 0 {
				list = trNone
			}
			msgs = append(msgs, r.object("role", "assistant", "content", r.reqContent(), "tool_calls", list,
				"reasoning_content", r.maybe(0.3, r.text()), "reasoning", r.maybe(0.3, r.text())))
			r.Shuffle(len(ids), func(i, j int) { ids[i], ids[j] = ids[j], ids[i] })
			for _, id := range ids {
				if r.Intn(6) == 0 {
					msgs = append(msgs, r.object("role", "user", "content", r.reqContent()))
				}
				if r.Intn(6) > 0 {
					msgs = append(msgs, r.object("role", "tool", "tool_call_id", id, "content", r.reqContent()))
				}
			}
		}
	}
	tools := r.some(5, func() any {
		return r.object("type", "function", "function", r.object("name", r.reqToolName(), "description", r.maybe(0.7, r.text()),
			"parameters", r.maybe(0.8, r.reqSchema(1, false)), "strict", r.maybe(0.2, true)))
	})
	name := r.reqToolName()
	if len(tools) > 0 && r.Intn(3) > 0 {
		fn, _ := tools[r.Intn(len(tools))].(map[string]any)["function"].(map[string]any)
		name, _ = fn["name"].(string)
	}
	return r.object("model", r.reqModel(), "messages", msgs, "tools", r.maybe(0.7, tools),
		"tool_choice", r.maybe(0.5, trPick[any](r, "auto", "none", "required", "other", r.object("type", "function", "function", r.object("name", name)))),
		"max_tokens", r.maybe(0.5, r.number()), "max_completion_tokens", r.maybe(0.3, r.number()), "stream", r.maybe(0.6, trPick(r, true, true, false)),
		"temperature", r.maybe(0.3, r.number()), "top_p", r.maybe(0.3, r.number()), "user", r.maybe(0.2, r.text()),
		"stop", r.maybe(0.3, trPick[any](r, "END", "", []any{"a", "b"}, []any{})), "parallel_tool_calls", r.maybe(0.3, trPick(r, true, false)),
		"reasoning_effort", r.maybe(0.6, trPick(r, "none", "minimal", "low", "medium", "high", "xhigh", "max", "", "HIGH", "odd")),
		"response_format", r.maybe(0.3, r.object("type", trPick(r, "json_schema", "json_object", "text"), "json_schema", r.maybe(0.8, r.object("name", "x", "schema", r.reqSchema(1, false))))))
}

func (r trRand) reqImageSource() any {
	switch r.Intn(8) {
	case 0, 1, 2:
		return r.object("type", "url", "url", "https://example.com/a.png?x=1&y=2")
	case 3:
		return r.object("type", trPick(r, "file", "url", "é\"\t"))
	}
	return r.object("type", "base64", "media_type", "image/png", "data", "QUJD")
}

// reqBlock is a content block of a Messages turn.
func (r trRand) reqBlock() any {
	switch r.Intn(16) {
	case 0, 1:
		return r.object("type", "thinking", "thinking", r.text(), "signature", r.maybe(0.9, trPick(r, "sig", "", " ")))
	case 2:
		return r.object("type", "image", "source", r.reqImageSource())
	case 3:
		return r.object("type", "tool_addition", "tool", r.object("type", trPick(r, "tool_definition", "tool_definition", "tool_reference"), "definition", r.reqTool()))
	case 4, 5, 6:
		return r.object("type", "tool_use", "id", r.reqID(), "name", trPick(r, r.reqToolName(), r.reqToolName(), " "),
			"input", trPick[any](r, r.object("path", r.text(), "n", r.number()), r.reqArguments(), nil))
	case 7, 8, 9:
		var content any = r.text()
		if r.Intn(2) == 0 {
			content = r.some(3, func() any {
				return trPick[any](r, r.object("type", "text", "text", r.text()), r.object("type", "image", "source", r.reqImageSource()), "bare", r.object("type", "document"))
			})
		}
		return r.object("type", "tool_result", "tool_use_id", r.reqID(), "content", content, "is_error", r.maybe(0.3, trPick(r, true, false)))
	case 10:
		if r.Intn(6) == 0 {
			return trPick[any](r, r.object("type", "document"), r.object("type", "other"), "bare", nil)
		}
	}
	return r.object("type", "text", "text", r.text(), "cache_control", r.maybe(0.1, r.object("type", "ephemeral")))
}

// reqTool is a tool of a Messages request, now and then a server tool.
func (r trRand) reqTool() any {
	if r.Intn(6) == 0 {
		return r.object("type", "web_search_20260209", "name", trPick(r, "web_search", "Read"))
	}
	return r.object("name", r.reqToolName(), "description", r.maybe(0.7, r.text()), "input_schema", r.reqSchema(1, false), "strict", r.maybe(0.2, trPick(r, true, false)))
}

// reqMessages is an Anthropic Messages request.
func (r trRand) reqMessages() any {
	text := func() any { return r.object("type", "text", "text", r.text()) }
	msgs := r.some(6, func() any {
		var content any = r.text()
		if r.Intn(4) > 0 {
			content = r.some(4, r.reqBlock)
		}
		return r.object("role", trPick(r, "user", "assistant", "assistant", "system"), "content", content)
	})
	choice := r.object("type", trPick(r, "auto", "any", "none", "tool", "odd"), "name", r.reqToolName(), "disable_parallel_tool_use", r.maybe(0.4, trPick(r, true, false)))
	schema := r.object("type", trPick(r, "json_schema", "json_schema", "text"), "schema", r.reqSchema(1, false))
	return r.object("model", r.reqModel(), "messages", msgs, "tools", r.maybe(0.7, r.some(5, r.reqTool)), "tool_choice", r.maybe(0.5, choice),
		"system", r.maybe(0.7, trPick[any](r, r.text(), r.some(3, text), []any{text(), r.reqBlock()})),
		"max_tokens", r.number(), "temperature", r.maybe(0.3, r.number()), "top_p", r.maybe(0.2, r.number()), "stream", r.maybe(0.7, trPick(r, true, false)),
		"thinking", r.maybe(0.6, r.object("type", trPick(r, "enabled", "adaptive", "disabled"), "budget_tokens", r.number())),
		"output_config", r.maybe(0.5, r.object("effort", r.maybe(0.7, trPick(r, "low", "medium", "high", "max", "")), "format", r.maybe(0.5, schema))),
		"output_format", r.maybe(0.2, schema), "metadata", r.maybe(0.3, r.object("user_id", r.text())), "stop_sequences", r.maybe(0.3, r.some(2, func() any { return "END" })))
}

// reqSchema is a JSON Schema. It has enum or const and never both: Go walks a map in a random order, so with both in one
// schema its result is random.
func (r trRand) reqSchema(depth int, constant bool) any {
	sub := func() any { return r.reqSchema(depth-1, constant) }
	pairs := []any{"type", r.maybe(0.8, trPick[any](r, "object", "object", "array", "string", "integer", "null", []any{"null", "string"}, []any{"object", "null"}, []any{}))}
	field := func(p float64, key string, v func() any) {
		if r.chance(p) {
			pairs = append(pairs, key, v())
		}
	}
	names := []string{"path", "count", "é", ""}
	if depth > 0 {
		field(0.6, "properties", func() any {
			props := map[string]any{}
			for _, n := range r.some(3, func() any { return trPick(r, names...) }) {
				props[n.(string)] = sub()
			}
			return props
		})
		field(0.3, "items", func() any { return trPick[any](r, sub(), sub(), []any{sub(), sub()}, []any{}, []any{true}, true) })
		field(0.2, "anyOf", func() any { return r.some(3, sub) })
		field(0.2, "oneOf", func() any { return r.some(3, sub) })
		field(0.2, "allOf", func() any { return r.some(3, sub) })
	}
	if constant {
		field(0.2, "const", func() any {
			return trPick[any](r, "a", r.number(), true, nil, map[string]any{"b": "<", "a": r.number()}, []any{})
		})
	} else {
		field(0.2, "enum", func() any {
			return r.some(3, func() any { return trPick[any](r, "a", r.number(), false, nil, []any{"<"}) })
		})
	}
	field(0.4, "required", func() any {
		return r.some(3, func() any { return trPick[any](r, "path", "count", "é", "gone", json.Number("1")) })
	})
	field(0.3, "description", func() any { return r.text() })
	field(0.2, "minimum", func() any { return r.number() })
	field(0.4, trPick(r, strings.Fields(`minLength maxLength exclusiveMinimum exclusiveMaximum minItems maxItems format multipleOf uniqueItems
		contains unevaluatedProperties unevaluatedItems contentSchema prefixItems additionalItems default examples $schema $defs definitions $ref
		$comment $id deprecated readOnly writeOnly additionalProperties propertyNames patternProperties enumDescriptions not dependencies
		dependentSchemas dependentRequired title optional if then else contentMediaType contentEncoding strict encrypted cache_control example
		discriminator x-order x- xml nullable pattern Title`)...), func() any { return r.other() })
	return r.object(pairs...)
}

func (r trRand) reqCapsule() string {
	encoded := func(json string) string {
		return translate.CompactionPrefix + base64.RawURLEncoding.EncodeToString([]byte(json))
	}
	switch r.Intn(10) {
	case 0:
		return trPick(r, "gAAAAABnative", "", "llm-gateway-compact-v0:e30", translate.CompactionPrefix)
	case 1:
		return translate.CompactionPrefix + trPick(r, "e30=", "e3", "e31", "e30\n", "{}", "****", "e30")
	case 2:
		return encoded(trPick(r, `{"summary":5}`, `{"summary":null}`, `{"summary":" "}`, `[]`, `null`, `{"other":"x"}`, `{"summary":"x"} x`, `{"summary":"x","n":1}`))
	}
	return translate.EncodeCompaction(r.text())
}

// reqResponses is a Responses request for the healing of calls and the capsules.
func (r trRand) reqResponses() any {
	kinds := []string{"function_call", "custom_tool_call", "local_shell_call", "function_call_output", "custom_tool_call_output", "local_shell_call_output"}
	items := r.some(8, func() any {
		switch r.Intn(12) {
		case 0:
			return r.object("type", "message", "role", "user", "content", r.text())
		case 1:
			return r.object("type", "reasoning", "summary", []any{}, "encrypted_content", "x")
		case 2:
			return r.object("type", trPick(r, "compaction", "compaction_summary"), "encrypted_content", r.reqCapsule())
		case 3:
			return trPick[any](r, r.object("type", "web_search_call", "call_id", r.reqID()), "bare", nil, json.Number("1.0"))
		}
		return r.object("type", trPick(r, kinds...), "call_id", r.reqID(), "output", r.maybe(0.3, r.text()), "n", r.maybe(0.2, r.number()))
	})
	return r.object("model", r.reqModel(), "input", trPick[any](r, items, items, items, items, items, "text"), "temperature", r.maybe(0.3, r.number()), "note", r.maybe(0.2, r.text()))
}

// reqGeminiStream is the text of an event stream, with the events of Antigravity or of Gemini itself.
func (r trRand) reqGeminiStream() string {
	wrapped, end := r.Intn(2) == 0, trPick(r, "\n", "\n", "\r\n", "\r")
	part := func() any {
		signature := r.maybe(0.3, trPick(r, "c2ln", "sig2", ""))
		switch r.Intn(7) {
		case 0, 1:
			return r.object("functionCall", r.object("id", r.maybe(0.7, r.reqID()), "name", r.reqToolName(), "args", r.maybe(0.9, trPick[any](r, r.object("b", r.number(), "a", r.text()), r.reqArguments()))),
				"thoughtSignature", signature)
		case 2:
			return r.object("text", r.text(), "thought", trPick(r, true, true, false), "thoughtSignature", signature)
		case 3:
			return trPick[any](r, r.object("thoughtSignature", signature), "bare", nil, r.object("inlineData", r.object("data", "QUJD")))
		}
		return r.object("text", r.text(), "thoughtSignature", signature)
	}
	var b strings.Builder
	for i, n := 0, r.Intn(6); i <= n; i++ {
		if r.Intn(8) == 0 {
			b.WriteString(trPick(r, ": ping", "event: message", "id: 1", "retry: 5", "data", "data: [DONE]", "data: {broken", "data:", "data: null") + end + trPick(r, "", end))
		}
		candidate := []any{"content", r.object("role", "model", "parts", r.some(3, part)), "index", json.Number("0")}
		answer := []any{"modelVersion", r.reqModel(), "responseId", r.maybe(0.8, "resp-é"), "usageMetadata",
			r.maybe(0.4, r.object("promptTokenCount", r.number(), "candidatesTokenCount", r.maybe(0.8, r.number()), "thoughtsTokenCount", r.maybe(0.5, r.number()),
				"cachedContentTokenCount", r.maybe(0.5, r.number())))}
		if i == n && r.Intn(8) > 0 || r.Intn(20) == 0 {
			candidate = append(candidate, "finishReason", trPick(r, "STOP", "STOP", "STOP", "MAX_TOKENS", "SAFETY", "RECITATION", "BLOCKLIST", "PROHIBITED_CONTENT",
				"SPII", "OTHER", "", "MALFORMED_FUNCTION_CALL"), "finishMessage", r.maybe(0.5, r.text()))
		}
		if r.Intn(20) == 0 {
			answer = append(answer, "promptFeedback", r.object("blockReason", trPick(r, "SAFETY", "")))
		}
		event := r.object(append(answer, "candidates", trPick[any](r, []any{r.object(candidate...)}, []any{r.object(candidate...)}, []any{}))...)
		if wrapped {
			event = r.object("response", event, "traceId", "t")
		}
		if r.Intn(20) == 0 {
			event = r.object("error", r.object("message", r.text(), "status", trPick(r, "UNAVAILABLE", ""), "code", json.Number("503")))
		}
		text := strings.NewReplacer("\r\n", end+"data: ", "\n", end+"data:").Replace(r.json(event))
		b.WriteString("data:" + trPick(r, " ", "") + text + end + end)
	}
	text := b.String()
	if r.Intn(4) == 0 {
		return text[:r.Intn(len(text)+1)]
	}
	return text
}
