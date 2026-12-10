package translate

import (
	"encoding/json"
	"testing"
)

func TestWithoutNamelessToolUseDropsTheCallAndItsResult(t *testing.T) {
	in := []byte(`{"model":"m","messages":[` +
		`{"role":"assistant","content":[{"type":"tool_use","id":"t1","name":"Bash","input":{}},{"type":"tool_use","id":"t2","input":{}}]},` +
		`{"role":"user","content":[{"type":"tool_result","tool_use_id":"t2","content":"x"},{"type":"tool_result","tool_use_id":"t1","content":"y"}]},` +
		`{"role":"assistant","content":[{"type":"tool_use","id":"t3","input":{}}]}]}`)
	var got map[string]any
	if err := json.Unmarshal(WithoutNamelessToolUse(in), &got); err != nil {
		t.Fatal(err)
	}
	msgs := got["messages"].([]any)
	a := msgs[0].(map[string]any)["content"].([]any)
	if len(a) != 1 || a[0].(map[string]any)["name"] != "Bash" {
		t.Fatalf("assistant blocks = %v", a)
	}
	u := msgs[1].(map[string]any)["content"].([]any)
	if len(u) != 1 || u[0].(map[string]any)["tool_use_id"] != "t1" {
		t.Fatalf("tool_result blocks = %v", u)
	}
	last := msgs[2].(map[string]any)["content"].([]any)
	if len(last) != 1 || last[0].(map[string]any)["type"] != "text" {
		t.Fatalf("emptied assistant turn = %v, want the stand-in", last)
	}
}

// A user turn that held only the results of nameless calls must not go out with
// no blocks: Anthropic answers 400 "user messages must have non-empty content".
func TestWithoutNamelessToolUseLeavesNoEmptyUserTurn(t *testing.T) {
	in := []byte(`{"model":"m","messages":[{"role":"user","content":[{"type":"text","text":"hi"}]},` +
		`{"role":"assistant","content":[{"type":"text","text":"go"},{"type":"tool_use","id":"t1","input":{}}]},` +
		`{"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","content":"ok"}]}]}`)
	var got map[string]any
	if err := json.Unmarshal(WithoutNamelessToolUse(in), &got); err != nil {
		t.Fatal(err)
	}
	u := got["messages"].([]any)[2].(map[string]any)["content"].([]any)
	if len(u) != 1 || u[0].(map[string]any)["text"] != blankStandIn {
		t.Fatalf("emptied user turn = %v, want the stand-in", u)
	}
}

func TestWithoutNamelessToolUseKeepsCleanBodyBytes(t *testing.T) {
	in := []byte(`{"messages":[{"role":"assistant","content":[{"type":"tool_use","id":"t1","name":"Bash","input":{}}]}]}`)
	if out := WithoutNamelessToolUse(in); string(out) != string(in) {
		t.Fatalf("clean body changed: %s", out)
	}
}

func TestWithoutBlankTextDropsBlankSystemAndMessageBlocks(t *testing.T) {
	in := []byte(`{"model":"m","system":[{"type":"text","text":"keep"},{"type":"text","text":""},{"type":"text","text":"  \n"}],` +
		`"messages":[{"role":"user","content":[{"type":"text","text":" "},{"type":"text","text":"hi"}]},` +
		`{"role":"assistant","content":""},{"role":"user","content":[{"type":"text","text":""}]}]}`)
	var got map[string]any
	if err := json.Unmarshal(WithoutBlankText(in), &got); err != nil {
		t.Fatal(err)
	}
	if sys := got["system"].([]any); len(sys) != 1 || sys[0].(map[string]any)["text"] != "keep" {
		t.Fatalf("system = %v", got["system"])
	}
	msgs := got["messages"].([]any)
	if c := msgs[0].(map[string]any)["content"].([]any); len(c) != 1 || c[0].(map[string]any)["text"] != "hi" {
		t.Fatalf("message 0 = %v", msgs[0])
	}
	for _, i := range []int{1, 2} {
		if s := contentText(msgs[i].(map[string]any)["content"]); s != blankStandIn {
			t.Fatalf("message %d content = %q, want the stand-in", i, s)
		}
	}
}

func TestWithoutBlankTextDropsABlankSystemString(t *testing.T) {
	var got map[string]any
	_ = json.Unmarshal(WithoutBlankText([]byte(`{"system":"  ","messages":[{"role":"user","content":"hi"}]}`)), &got)
	if _, ok := got["system"]; ok {
		t.Fatalf("system kept: %v", got)
	}
}

// A body with nothing blank goes out byte for byte: Claude Code's prompt cache
// keys on those bytes.
func TestWithoutBlankTextKeepsTheBytesOfACleanBody(t *testing.T) {
	in := []byte(`{"system":[{"type":"text","text":"a"}],"model":"m","messages":[{"role":"user","content":[{"type":"text","text":"hi","cache_control":{"type":"ephemeral"}}]}]}`)
	if out := WithoutBlankText(in); string(out) != string(in) {
		t.Fatalf("clean body rewritten:\n%s", out)
	}
}

// A blank last assistant turn is dropped, not filled: filled, it becomes a
// prefill, which current models refuse.
func TestWithoutBlankTextDropsABlankLastAssistantTurn(t *testing.T) {
	var got map[string]any
	_ = json.Unmarshal(WithoutBlankText([]byte(`{"messages":[{"role":"user","content":"hi"},{"role":"assistant","content":[{"type":"text","text":" "}]}]}`)), &got)
	if msgs := got["messages"].([]any); len(msgs) != 1 {
		t.Fatalf("messages = %v", msgs)
	}
}

// Hermes replays both names of the reasoning field; vLLM-style upstreams refuse the pair as a
// duplicate field (NousResearch/hermes-agent#136486), so only reasoning_content goes on.
func TestWithoutDuplicateReasoningKeepsOnlyReasoningContent(t *testing.T) {
	in := []byte(`{"messages":[{"role":"assistant","content":"a","reasoning":"r","reasoning_content":"r"},{"role":"assistant","content":"b","reasoning":"only"}]}`)
	var got map[string]any
	_ = json.Unmarshal(WithoutDuplicateReasoning(in), &got)
	msgs := got["messages"].([]any)
	first, second := msgs[0].(map[string]any), msgs[1].(map[string]any)
	if _, ok := first["reasoning"]; ok || first["reasoning_content"] != "r" {
		t.Fatalf("first = %v", first)
	}
	if second["reasoning"] != "only" {
		t.Fatalf("a lone reasoning field must stay: %v", second)
	}
	clean := []byte(`{"messages":[{"role":"assistant","content":"a","reasoning_content":"r"}]}`)
	if string(WithoutDuplicateReasoning(clean)) != string(clean) {
		t.Fatal("clean body rewritten")
	}
}

func TestWithoutReasoningContentStripsAssistantField(t *testing.T) {
	in := []byte(`{"messages":[{"role":"user","content":"hi"},{"role":"assistant","content":"ok","reasoning_content":"secret think"}]}`)
	out := WithoutReasoningContent(in)
	var m map[string]any
	if err := json.Unmarshal(out, &m); err != nil {
		t.Fatal(err)
	}
	a := m["messages"].([]any)[1].(map[string]any)
	if _, ok := a["reasoning_content"]; ok {
		t.Fatalf("reasoning_content survived: %v", a)
	}
	if a["content"] != "ok" {
		t.Fatalf("content clobbered: %v", a)
	}
}

func TestWithoutReasoningContentKeepsCleanBodyBytes(t *testing.T) {
	in := []byte(`{"messages":[{"role":"assistant","content":"ok"}]}`)
	if out := WithoutReasoningContent(in); string(out) != string(in) {
		t.Fatalf("clean body changed: %s", out)
	}
}
