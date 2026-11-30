package translate

import (
	"bytes"
	"fmt"
	"io"
	"strings"
	"testing"
)

// Probe for CPA#8594: Gemini-provided functionCall.id must survive translation
// to Responses call_id and Anthropic tool_use.id on both stream and whole paths.
func probeGeminiToolChunks(id string) string {
	var b bytes.Buffer
	src := `data: {"candidates":[{"content":{"parts":[{"functionCall":{"id":"` + id + `","name":"get_weather","args":{"city":"HCM"}}}],"role":"model"},"finishReason":"STOP"}]}` + "\n\n"
	GeminiStreamToOpenAI(capFlush{&b}, strings.NewReader(src), nil, nil)
	return b.String()
}

func TestProbe8594GeminiToolIDSurvivesEveryRoute(t *testing.T) {
	const id = "tool_AbC-123"
	chunks := probeGeminiToolChunks(id)
	t.Logf("gemini->chat chunks: %s", chunks)
	if !strings.Contains(chunks, `"id":"`+id+`"`) {
		t.Errorf("RED: Gemini functionCall.id lost in GeminiStreamToOpenAI")
	}

	var rb, ab bytes.Buffer
	OpenAIStreamToResponses(capFlush{&rb}, strings.NewReader(chunks), nil)
	OpenAIStreamToAnthropic(capFlush{&ab}, strings.NewReader(chunks), Reply{})
	t.Logf("chat->responses: %s", rb.String())
	t.Logf("chat->anthropic: %s", ab.String())
	if !strings.Contains(rb.String(), `"call_id":"`+id+`"`) {
		t.Errorf("RED: id lost on stream Chat->Responses call_id")
	}
	if !strings.Contains(ab.String(), `"id":"`+id+`"`) {
		t.Errorf("RED: id lost on stream Chat->Anthropic tool_use.id")
	}

	body := []byte(fmt.Sprintf(`{"id":"chatcmpl-1","object":"chat.completion","model":"m","choices":[{"index":0,"message":{"role":"assistant","content":"","tool_calls":[{"id":%q,"type":"function","function":{"name":"get_weather","arguments":"{\"city\":\"HCM\"}"}}]},"finish_reason":"tool_calls"}]}`, id))
	outR, errR := OpenAIResponseToResponses(body, nil)
	if errR != nil || !bytes.Contains(outR, []byte(`"call_id":"`+id+`"`)) {
		t.Errorf("RED: whole Chat->Responses lost id: %v %s", errR, outR)
	}
	outA, errA := OpenAIResponseToAnthropic(body, Reply{})
	if errA != nil || !bytes.Contains(outA, []byte(`"id":"`+id+`"`)) {
		t.Errorf("RED: whole Chat->Anthropic lost id: %v %s", errA, outA)
	}

	native := []byte(fmt.Sprintf(`{"id":"msg_1","type":"message","role":"assistant","model":"m","content":[{"type":"tool_use","id":%q,"name":"get_weather","input":{"city":"HCM"}}],"stop_reason":"tool_use","usage":{"input_tokens":1,"output_tokens":1}}`, id))
	chat, errN := AnthropicResponseToOpenAI(native)
	if errN != nil || !bytes.Contains(chat, []byte(`"id":"`+id+`"`)) {
		t.Errorf("RED: native Anthropic tool_use.id lost: %v %s", errN, chat)
	}

	// IDs with characters Anthropic rejects are deliberately rewritten (toolID),
	// hash-suffixed; record the actual behavior rather than assume.
	odd := "gemini.id|42"
	oddChunks := probeGeminiToolChunks(odd)
	var ob bytes.Buffer
	OpenAIStreamToAnthropic(capFlush{&ob}, strings.NewReader(oddChunks), Reply{})
	t.Logf("non-allowed-id stream Chat->Anthropic: %s", ob.String())
}

// Probe for 9router#5920: literal property names that are JSON Schema keywords.
func TestProbe5920GeminiSchemaLiteralPropertyNames(t *testing.T) {
	schema := obj{
		"type": "object",
		"properties": obj{
			"type":       obj{"type": "string"},
			"required":   obj{"type": "array", "items": obj{"type": "string"}},
			"items":      obj{"type": "string"},
			"properties": obj{"type": "string"},
			"enum":       obj{"type": "string", "enum": []any{"a", "b"}},
			"const":      obj{"type": "integer"},
			"not":        obj{"type": "boolean"},
			"title":      obj{"type": "string"},
			"city":       obj{"type": "string"},
		},
		"required": []any{"type", "required", "items", "not", "title"},
	}
	out := asObj(CleanGeminiSchema(schema))
	props := asObj(out["properties"])
	for _, name := range []string{"type", "required", "items", "properties", "enum", "const", "not", "title", "city"} {
		if props[name] == nil {
			t.Errorf("RED: literal property %q dropped from properties", name)
		}
	}
	for _, name := range []string{"type", "required", "items", "not", "title"} {
		found := false
		for _, r := range list(out["required"]) {
			if str(r) == name {
				found = true
			}
		}
		if !found {
			t.Errorf("RED: required entry %q dropped", name)
		}
	}
	t.Logf("cleaned schema: %v", out)

	union := obj{"oneOf": []any{
		obj{"type": "object", "properties": obj{"type": obj{"type": "integer"}, "city": obj{"type": "string"}}, "required": []any{"type"}},
		obj{"type": "string"},
	}}
	uout := asObj(CleanGeminiSchema(union))
	t.Logf("cleaned oneOf: %v", uout)
	if asObj(asObj(uout["properties"])["type"]) == nil {
		t.Errorf("RED: literal property type dropped in oneOf branch")
	}
}

// Probe for headroom#4980: CR-only SSE terminators in the shared converter.
func TestProbe4980CROnlySSEFramesInConverters(t *testing.T) {
	src := "data: {\"n\":1}\r\rdata: {\"n\":2}\r\rdata: {\"n\":3}\r\r"
	var got []string
	err := sseEvents(strings.NewReader(src), func(_, data string) bool {
		got = append(got, data)
		return true
	})
	t.Logf("sseEvents CR-only: %d events %q err=%v", len(got), got, err)
	if len(got) != 3 {
		t.Errorf("RED: CR-only stream parsed as %d events, want 3", len(got))
	}

	var b bytes.Buffer
	geminiCR := "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"a\"}]}}]}\r\r" +
		"data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"b\"}]},\"finishReason\":\"STOP\"}]}\r\r"
	GeminiStreamToOpenAI(capFlush{&b}, strings.NewReader(geminiCR), nil, nil)
	t.Logf("Gemini CR-only output: %s", b.String())
	if !strings.Contains(b.String(), `"content":"a"`) || !strings.Contains(b.String(), `"content":"b"`) || strings.Contains(b.String(), `"error"`) {
		t.Errorf("RED: CR-only Gemini frames collapsed: %s", b.String())
	}
}

// Probe for bifrost#10617: a translated Anthropic route must still surface a cut.
func TestProbe10617TranslatedAnthropicStreamSignalsCut(t *testing.T) {
	var b bytes.Buffer
	src := &truncReader{s: "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"model\":\"m\"}}\n\n" +
		"event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"partial\"}}\n\n"}
	AnthropicStreamToOpenAI(capFlush{&b}, src)
	out := b.String()
	t.Logf("translated cut Anthropic stream: %s", out)
	if !strings.Contains(out, "error") || strings.Contains(out, `"finish_reason":"stop"`) {
		t.Errorf("RED: translated Anthropic route faked completion on cut")
	}
}

var _ = io.EOF
