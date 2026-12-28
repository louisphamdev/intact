package translate

import (
	"bytes"
	"encoding/json"
	"strings"
)

// blankStandIn replaces a message whose text was all blank: Anthropic refuses
// an empty message as it refuses an empty block.
const blankStandIn = "(empty)"

// WithoutBlankText drops the empty and whitespace-only text blocks of an
// Anthropic Messages body, which Anthropic answers with a 400 ("text content
// blocks must be non-empty"). A body with none goes out unchanged, byte for byte.
func WithoutBlankText(body []byte) []byte {
	dec := json.NewDecoder(bytes.NewReader(body))
	dec.UseNumber()
	var m obj
	if dec.Decode(&m) != nil {
		return body
	}
	changed := false
	switch s := m["system"].(type) {
	case string:
		if strings.TrimSpace(s) == "" {
			delete(m, "system")
			changed = true
		}
	case []any:
		kept, dropped := withoutBlankBlocks(s)
		if dropped {
			changed = true
			if len(kept) == 0 {
				delete(m, "system")
			} else {
				m["system"] = kept
			}
		}
	}
	msgs := list(m["messages"])
	if n := len(msgs); n > 0 && str(asObj(msgs[n-1])["role"]) == "assistant" && isBlankContent(asObj(msgs[n-1])["content"]) {
		m["messages"] = msgs[:n-1]
		msgs = msgs[:n-1]
		changed = true
	}
	for _, raw := range msgs {
		msg := asObj(raw)
		switch c := msg["content"].(type) {
		case string:
			if strings.TrimSpace(c) == "" {
				msg["content"] = blankStandIn
				changed = true
			}
		case []any:
			kept, dropped := withoutBlankBlocks(c)
			if dropped {
				changed = true
				if len(kept) == 0 {
					kept = []any{obj{"type": "text", "text": blankStandIn}}
				}
				msg["content"] = kept
			}
		}
	}
	if !changed {
		return body
	}
	out, err := json.Marshal(m)
	if err != nil {
		return body
	}
	return out
}

func withoutBlankBlocks(blocks []any) ([]any, bool) {
	kept := blocks[:0:0]
	for _, b := range blocks {
		bm := asObj(b)
		if str(bm["type"]) == "text" && strings.TrimSpace(str(bm["text"])) == "" {
			continue
		}
		kept = append(kept, b)
	}
	return kept, len(kept) != len(blocks)
}

func isBlankContent(c any) bool {
	switch v := c.(type) {
	case string:
		return strings.TrimSpace(v) == ""
	case []any:
		kept, _ := withoutBlankBlocks(v)
		return len(kept) == 0
	}
	return false
}

// WithoutNamelessToolUse drops tool_use blocks with no name and the tool_result
// blocks that answer them. Anthropic answers a nameless tool_use with a 400
// ("tool_use.name: Field required") and a tool_result without its call with
// another 400; Claude Code can send both when a turn is cut short. A body with
// none goes out unchanged, byte for byte.
func WithoutNamelessToolUse(body []byte) []byte {
	if !bytes.Contains(body, []byte(`"tool_use"`)) {
		return body
	}
	dec := json.NewDecoder(bytes.NewReader(body))
	dec.UseNumber()
	var m obj
	if dec.Decode(&m) != nil {
		return body
	}
	changed := false
	orphans := map[string]bool{}
	msgs := list(m["messages"])
	for _, raw := range msgs {
		msg := asObj(raw)
		blocks, ok := msg["content"].([]any)
		if !ok {
			continue
		}
		for _, b := range blocks {
			if bm := asObj(b); str(bm["type"]) == "tool_use" && strings.TrimSpace(str(bm["name"])) == "" {
				if id := str(bm["id"]); id != "" {
					orphans[id] = true
				}
			}
		}
	}
	for _, raw := range msgs {
		msg := asObj(raw)
		blocks, ok := msg["content"].([]any)
		if !ok {
			continue
		}
		kept := blocks[:0:0]
		for _, b := range blocks {
			bm := asObj(b)
			switch str(bm["type"]) {
			case "tool_use":
				if strings.TrimSpace(str(bm["name"])) == "" {
					changed = true
					continue
				}
			case "tool_result":
				if orphans[str(bm["tool_use_id"])] {
					changed = true
					continue
				}
			}
			kept = append(kept, b)
		}
		if changed && len(kept) != len(blocks) {
			// Anthropic refuses a message of either role with no blocks.
			if len(kept) == 0 {
				kept = []any{obj{"type": "text", "text": blankStandIn}}
			}
			msg["content"] = kept
		}
	}
	if !changed {
		return body
	}
	out, err := json.Marshal(m)
	if err != nil {
		return body
	}
	return out
}

// WithoutDuplicateReasoning drops `reasoning` from a chat message that also
// carries `reasoning_content`: serde-based upstreams read both as one field
// and refuse the pair. A body with no such message goes out unchanged.
func WithoutDuplicateReasoning(body []byte) []byte {
	if !bytes.Contains(body, []byte(`"reasoning_content"`)) {
		return body
	}
	dec := json.NewDecoder(bytes.NewReader(body))
	dec.UseNumber()
	var m obj
	if dec.Decode(&m) != nil {
		return body
	}
	changed := false
	for _, raw := range list(m["messages"]) {
		msg := asObj(raw)
		if _, both := msg["reasoning_content"]; both {
			if _, ok := msg["reasoning"]; ok {
				delete(msg, "reasoning")
				changed = true
			}
		}
	}
	if !changed {
		return body
	}
	out, err := json.Marshal(m)
	if err != nil {
		return body
	}
	return out
}

// WithoutReasoningContent drops the `reasoning_content` field from chat messages.
// Strict serde-based upstreams (e.g. Mistral) reject the whole request with 422
// extra_forbidden when an assistant message carries it. A body with no such field
// goes out unchanged, byte for byte.
func WithoutReasoningContent(body []byte) []byte {
	if !bytes.Contains(body, []byte(`"reasoning_content"`)) {
		return body
	}
	dec := json.NewDecoder(bytes.NewReader(body))
	dec.UseNumber()
	var m obj
	if dec.Decode(&m) != nil {
		return body
	}
	changed := false
	for _, raw := range list(m["messages"]) {
		msg := asObj(raw)
		if _, ok := msg["reasoning_content"]; ok {
			delete(msg, "reasoning_content")
			changed = true
		}
	}
	if !changed {
		return body
	}
	out, err := json.Marshal(m)
	if err != nil {
		return body
	}
	return out
}

// WithoutUnsignedThinking drops the thinking blocks of an Anthropic Messages body that carry no
// signature. Anthropic itself refuses them ("Invalid `signature` in `thinking` block"), and intact
// writes exactly such blocks (signature "") when it answers from a converted route, so a client that
// replays that turn to the real API would fail. Signed blocks stay untouched, byte for byte in a body
// with none to drop. A turn left empty gets the stand-in text, or goes when it is a trailing prefill.
func WithoutUnsignedThinking(body []byte) []byte {
	if !bytes.Contains(body, []byte(`"thinking"`)) {
		return body
	}
	dec := json.NewDecoder(bytes.NewReader(body))
	dec.UseNumber()
	var m obj
	if dec.Decode(&m) != nil {
		return body
	}
	changed := false
	msgs := list(m["messages"])
	kept := []any{} // never null: the last message can be the one that goes
	for i, raw := range msgs {
		msg := asObj(raw)
		blocks, ok := msg["content"].([]any)
		if !ok {
			kept = append(kept, raw)
			continue
		}
		var keep []any
		dropped := false
		for _, b := range blocks {
			bm := asObj(b)
			if str(bm["type"]) == "thinking" && strings.TrimSpace(str(bm["signature"])) == "" {
				dropped = true
				continue
			}
			keep = append(keep, b)
		}
		if !dropped {
			kept = append(kept, raw)
			continue
		}
		changed = true
		if len(keep) == 0 {
			if i == len(msgs)-1 && str(msg["role"]) == "assistant" {
				continue
			}
			keep = []any{obj{"type": "text", "text": blankStandIn}}
		}
		msg["content"] = keep
		kept = append(kept, msg)
	}
	if !changed {
		return body
	}
	m["messages"] = kept
	out, err := json.Marshal(m)
	if err != nil {
		return body
	}
	return out
}
