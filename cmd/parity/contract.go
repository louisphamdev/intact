//go:build parity || parity_contract

package main

// The functions of internal/contract and internal/drift. A call of contract.script or drift.script runs a list of
// operations on a fresh database; the result is one text for each operation and the tables at the end.
// rust/parity/src/contract.rs does the same, step for step.

import (
	"bytes"
	"cmp"
	"compress/gzip"
	"context"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"math/rand"
	"os"
	"path/filepath"
	"regexp"
	"slices"
	"strings"
	"time"
	"unicode/utf8"

	"github.com/louisphamdev/intact/internal/contract"
	"github.com/louisphamdev/intact/internal/drift"
	"github.com/louisphamdev/intact/internal/store"
)

// rawBytes turns the characters U+E000 to U+E0FF into the byte that they stand for, so a line can hold any bytes.
func rawBytes(text string) []byte {
	var out []byte
	for _, c := range text {
		if c >= 0xE000 && c <= 0xE0FF {
			out = append(out, byte(c-0xE000))
		} else {
			out = utf8.AppendRune(out, c)
		}
	}
	return out
}

func rawText(b []byte) string {
	var out strings.Builder
	for len(b) > 0 {
		c, n := utf8.DecodeRune(b)
		if c == utf8.RuneError && n == 1 || c >= 0xE000 && c <= 0xE0FF {
			c, n = 0xE000+rune(b[0]), 1
		}
		out.WriteRune(c)
		b = b[n:]
	}
	return out.String()
}

// shapeText prints a record with its leaves in one order: Go walks an object in a random order. A record over a
// limit keeps random leaves, so only their number is printed.
func shapeText(rec contract.ShapeRecord) string {
	if rec.Records == nil {
		rec.Records = []contract.Record{} // Reduce always makes a record
	}
	for i := range rec.Records {
		leaves := rec.Records[i].Leaves
		if len(leaves) > 1000 {
			cuts := 0
			for _, l := range leaves {
				if l.Type == "cut" {
					cuts++
				}
			}
			rec.Records[i].Leaves = []contract.Leaf{{Path: "many", Len: len(leaves), Deltas: cuts}}
			continue
		}
		slices.SortStableFunc(leaves, func(a, b contract.Leaf) int {
			if a.Path != b.Path || !strings.Contains(a.Path, "{*}") {
				return strings.Compare(a.Path, b.Path)
			}
			return cmp.Or(strings.Compare(a.Type, b.Type), cmp.Compare(a.Len, b.Len), strings.Compare(a.Hash, b.Hash), strings.Compare(a.Enum, b.Enum))
		})
	}
	b, _ := rec.MarshalJSON()
	return string(b)
}

func errText(err error) string {
	if err == nil {
		return ""
	}
	text, _, _ := strings.Cut(err.Error(), " before offset")
	return text
}

func init() {
	functions["drift.paths"] = func(a []json.RawMessage) any {
		paths := drift.Paths(rawBytes(arg[string](a[0])))
		if len(paths) > 1000 {
			return len(paths)
		}
		return paths
	}
	functions["drift.split"] = func(a []json.RawMessage) any {
		out := [][2]string{}
		for _, e := range drift.SplitSSE(rawBytes(arg[string](a[0]))) {
			out = append(out, [2]string{e.Name, hex.EncodeToString(e.Body)})
		}
		return out
	}
	functions["drift.names"] = func(a []json.RawMessage) any {
		k := arg[string](a[0])
		return []any{drift.IDLike(k), drift.ParityLegacyPath(k)}
	}
	functions["drift.types"] = func(a []json.RawMessage) any {
		x, y := arg[string](a[0]), arg[string](a[1])
		return []any{drift.MergeTypes(x, y), drift.SubsetOf(x, y)}
	}
	functions["drift.script"] = driftScript
	functions["contract.reduce"] = func(a []json.RawMessage) any {
		return shapeText(contract.Reduce(rawBytes(arg[string](a[0])), arg[bool](a[1]), []byte(arg[string](a[2]))))
	}
	functions["contract.diff"] = func(a []json.RawMessage) any {
		c, out := contract.Diff(arg[contract.ShapeRecord](a[0]), arg[contract.ShapeRecord](a[1]), arg[[]contract.Mapping](a[2]), arg[[]string](a[3]), "m", "anthropic", "request")
		b, _ := json.Marshal(append([]contract.Candidate{}, c...))
		return []any{string(b), append([]string{}, out...)}
	}
	functions["contract.versions"] = func(a []json.RawMessage) any {
		return contract.CompareVersions(arg[string](a[0]), arg[string](a[1]))
	}
	functions["contract.valid"] = func(a []json.RawMessage) any {
		v := arg[string](a[0])
		now := time.Date(2026, 9, 24, 12, 0, 0, 0, time.UTC)
		return []any{contract.IsValidTraceID(v), contract.IsValidModelID(v), contract.IsValidFormat(v), errText(contract.ValidateToolVersion(v)), errText(contract.ValidateSwitcherVersion(v, now))}
	}
	functions["contract.half"] = func(a []json.RawMessage) any {
		var h contract.HalfPayload
		if json.Unmarshal(rawBytes(arg[string](a[0])), &h) != nil {
			return "error"
		}
		return []string{h.ToolRequest, h.ToolResponse, h.ToolVersion, h.SwitcherVersion, h.Converter.InFormat, h.Converter.OutFormat}
	}
	functions["contract.decompress"] = func(a []json.RawMessage) any {
		b, err := contract.DecompressHalf(rawBytes(arg[string](a[0])), arg[bool](a[1]))
		if err != nil && arg[bool](a[2]) {
			return "error" // two decoders find a broken byte at different places
		}
		if len(b) > 100_000 {
			return len(b)
		}
		return outcome(hex.EncodeToString(b), errorOf(errText(err)))
	}
	functions["contract.alert"] = func(a []json.RawMessage) any {
		return contract.FormatChangeAlert(arg[int](a[0]), arg[string](a[1]))
	}
	functions["contract.script"] = labScript

	generators = append(generators,
		func(r *rand.Rand) (string, []any) {
			return "contract.reduce", []any{docText(r), false, pick(r, "k", "key", "")}
		},
		func(r *rand.Rand) (string, []any) { return "contract.reduce", []any{streamText(r), true, "key"} },
		func(r *rand.Rand) (string, []any) { return "contract.reduce", []any{streamText(r), true, "key"} },
		func(r *rand.Rand) (string, []any) { return "contract.diff", diffArgs(r) },
		func(r *rand.Rand) (string, []any) { return "contract.diff", diffArgs(r) },
		func(r *rand.Rand) (string, []any) { return "contract.versions", []any{version(r), version(r)} },
		func(r *rand.Rand) (string, []any) { return "contract.valid", []any{validText(r)} },
		func(r *rand.Rand) (string, []any) { return "contract.half", []any{halfText(r)} },
		func(r *rand.Rand) (string, []any) { return "contract.decompress", gzipArgs(r) },
		func(r *rand.Rand) (string, []any) {
			if chance(r, 75) { // a script takes much longer than another call
				return "contract.diff", diffArgs(r)
			}
			return "contract.script", []any{labOps(r)}
		},
		func(r *rand.Rand) (string, []any) { return "drift.paths", []any{docText(r)} },
		func(r *rand.Rand) (string, []any) { return "drift.split", []any{streamText(r)} },
		func(r *rand.Rand) (string, []any) { return "drift.names", []any{pathText(r)} },
		func(r *rand.Rand) (string, []any) { return "drift.types", []any{typeSet(r), typeSet(r)} },
		func(r *rand.Rand) (string, []any) {
			if chance(r, 75) {
				return "contract.reduce", []any{docText(r), false, "key"}
			}
			return "drift.script", []any{driftOps(r)}
		},
		func(r *rand.Rand) (string, []any) {
			return "contract.alert", []any{r.Intn(300), pick(r, "", "fnd_0123456789abcdef0123")}
		},
	)
}

func errorOf(text string) error {
	if text == "" {
		return nil
	}
	return errors.New(text)
}

func pick[T any](r *rand.Rand, all ...T) T { return all[r.Intn(len(all))] }

func chance(r *rand.Rand, percent int) bool { return r.Intn(100) < percent }

// ---- random documents ----

var (
	fieldKeys = []string{"model", "role", "type", "content", "text", "input", "messages", "tools", "function", "name", "parameters", "delta", "arguments",
		"metadata", "properties", "status", "object", "finish_reason", "stop_reason", "event", "ping", "error", "index", "usage", "id", "answers", "headers",
		"extra_body", "$defs", "x-y$", "a", "args", "message_stop", "Type"}
	nameKeys = []string{"call_abcdefgh12", "a1b2c3", "0123456789abcdef", "toolu_01ab", "tên", "", "odd.key", "{*}", "odd[]", "top_logprobs", "safety_identifier",
		strings.Repeat("k", 65), "fee_feefeefee", "ab_cdefghijklmnopqrstuvwx", "a b", "12\n3", "deadbeef-deadbeef", "\ue080\ue0ffx", "\ue0f0\ue09f\ue099"}
	texts = []string{"", "x", "user", "assistant", "message_start", "text_delta", "gpt-5.1:high", "a/b.c-d_e", "hello world", "tiếng Việt 🙂", "  padded  ", "{}", "[]", "{broken}",
		"[1,2", " [1,{\"b\":2}] ", "\u00a0{\"a\":1}\u2003", "{\"a\":1} tail}", "[] []", strings.Repeat("e", 64), strings.Repeat("e", 65), "line\nline", "\ue0c3", "\ue0e2\ue082x", "<&>\u2028", "\x00\x1f"}
)

// docGen makes the text of random documents. When exact is set, two keys of one object never collapse to one name:
// Go takes one of them at random.
type docGen struct {
	r     *rand.Rand
	exact bool
	space string // what may stand between two tokens
}

func (g docGen) gap() string {
	if g.space == "" || !chance(g.r, 6) {
		return ""
	}
	return string(g.space[g.r.Intn(len(g.space))])
}

// quoted writes a text as a JSON string, some of its characters as escapes.
func (g docGen) quoted(text string) string {
	var out strings.Builder
	out.WriteByte('"')
	for _, c := range text {
		switch {
		case c == '"' || c == '\\':
			out.WriteString("\\" + string(c))
		case c < 0x20 || c < 0xE000 && chance(g.r, 1):
			fmt.Fprintf(&out, "\\u%04x", c)
		default:
			out.WriteRune(c)
		}
	}
	if chance(g.r, 2) {
		out.WriteString(pick(g.r, `\ud83d\ude42`, `\ud83d`, `\ude42x`, `\ud83dA`, `\/`, `\q`, `\u12`, "\n"))
	}
	out.WriteByte('"')
	return out.String()
}

func (g docGen) value(depth int, parent string, narrow bool) string {
	r := g.r
	kind := r.Intn(12)
	if depth <= 0 {
		kind = r.Intn(6)
	}
	switch kind {
	case 0:
		return pick(r, "null", "true", "false")
	case 1:
		return pick(r, "0", "-1", "3.14", "1e5", "1E+5", "-0", "12345678901234567890", "1e400", "0.5e-7", "7")
	case 2, 3:
		return g.quoted(pick(r, texts...))
	case 4:
		return g.quoted(pick(r, fieldKeys...))
	case 5:
		if !chance(r, 30) {
			return g.quoted(pick(r, texts...))
		}
		inner := docGen{r: r, exact: g.exact}
		return g.quoted(inner.value(2, "", g.exact))
	case 6, 7, 8:
		n := pick(r, 0, 1, 1, 2, 3)
		items := make([]string, n)
		for i := range items {
			items[i] = g.gap() + g.value(depth-1, parent, narrow) + g.gap()
		}
		return "[" + g.gap() + strings.Join(items, ",") + "]"
	default:
		return g.object(depth, parent, narrow)
	}
}

var segment = regexp.MustCompile(`^[A-Za-z0-9_$-]{1,64}$`)

// isName tells whether a key collapses to "{*}".
func isName(quoted string) bool {
	var key string
	return json.Unmarshal([]byte(quoted), &key) != nil || !segment.MatchString(key) || drift.IDLike(key)
}

func (g docGen) object(depth int, parent string, narrow bool) string {
	r := g.r
	narrow = narrow || g.exact && (drift.DynamicParents[parent] || drift.DataParents[parent] || parent == "input")
	n := pick(r, 0, 1, 2, 3, 4)
	if narrow {
		n = min(n, 1)
	}
	var fields []string
	names := 0
	add := func(key string) {
		text := g.quoted(key)
		if g.exact && isName(text) {
			if names++; names > 1 {
				return
			}
		}
		fields = append(fields, g.gap()+text+g.gap()+":"+g.gap()+g.value(depth-1, key, narrow)+g.gap())
	}
	for range n {
		if chance(r, 15) {
			add(pick(r, nameKeys...))
		} else {
			add(pick(r, fieldKeys...))
		}
	}
	if !g.exact && chance(r, 1) {
		for i := range pick(r, 96, 97) - len(fields) {
			fields = append(fields, fmt.Sprintf(`"w%c%c":1`, 'a'+i/26, 'a'+i%26))
		}
	}
	return "{" + strings.Join(fields, ",") + "}"
}

// broken damages a text at times.
func broken(r *rand.Rand, text string) string {
	if !chance(r, 8) {
		return text
	}
	c := []rune(text)
	at := r.Intn(len(c) + 1)
	switch r.Intn(4) {
	case 0:
		return string(c[:at])
	case 1:
		return text + pick(r, " ", "\n", "x", "{}", "]", "\ue0ff")
	case 2:
		return string(c[:at]) + pick(r, "\ue080", "\ue0ff", ",", "\"", "\\", "\u00a0", "0", "-", "\x01") + string(c[at:])
	default:
		if at == len(c) {
			return ""
		}
		return string(c[:at]) + string(c[at+1:])
	}
}

func list(n int, item string) string {
	return "[" + strings.TrimSuffix(strings.Repeat(item+",", n), ",") + "]"
}

func docText(r *rand.Rand) string {
	switch r.Intn(120) {
	case 0: // about 1500 leaves of one path
		return `{"m":` + list(1497+r.Intn(6), pick(r, "1", `"text"`, `{"a":1}`)) + `,"n":1}`[:pick(r, 1, 7)]
	case 1: // more than 1500 paths
		var all []string
		for i := range 15 + r.Intn(4) {
			var fields []string
			for k := range 90 {
				fields = append(fields, fmt.Sprintf(`"f%c%c":1`, 'a'+k/26, 'a'+k%26))
			}
			all = append(all, fmt.Sprintf(`"o%c":{%s}`, 'a'+i, strings.Join(fields, ",")))
		}
		return "{" + strings.Join(all, ",") + "}"
	case 2: // about 12 levels
		n := 10 + r.Intn(6)
		open, end := pick(r, [2]string{`{"a":`, "}"}, [2]string{"[", "]"}, [2]string{`{"content":[`, "]}"}, [2]string{`{"$defs":`, "}"}), pick(r, "1", "{}", `"{\"a\":1}"`)
		return strings.Repeat(open[0], n) + end + strings.Repeat(open[1], n)
	}
	g := docGen{r: r, space: " \n\t\r"}
	if chance(r, 85) {
		return broken(r, pick(r, "", "", " ", "\u00a0", "\n\t")+g.object(5, "", false))
	}
	return broken(r, g.value(4, "", false))
}

func streamText(r *rand.Rand) string {
	if r.Intn(150) == 0 { // about 5000 leaves in all
		event := "event: " + pick(r, "ping", "content_block_delta") + "\ndata: {\"m\":" + list(1240+r.Intn(20), `"x"`) + "}\n\n"
		return strings.Repeat(event, 3+r.Intn(4)) + pick(r, "", "data: {\"a\":1}\n\n", "event: ping\ndata: {broken\n\n")
	}
	g := docGen{r: r, exact: true, space: " \t\r"}
	names := []string{"", "message_start", "content_block_delta", "content_block_delta", "message_delta", "response.output_text.delta", "ping", "custom", " error ", "x.delta", "\ue0ff", "\ue0e2\ue082delta"}
	var out strings.Builder
	end := pick(r, "\n", "\n", "\n", "\r\n", "\r\r\n")
	for range r.Intn(7) {
		name := pick(r, names...)
		if chance(r, 60) {
			out.WriteString("event:" + pick(r, " ", "", "  ") + name + end)
		}
		var body string
		switch r.Intn(8) {
		case 0:
			body = g.object(4, "", false)
		case 1:
			body = pick(r, "[DONE]", "[1]", "", " {\"a\":1}", "{", "{}", "null")
		case 2:
			body = `{"type":` + g.value(1, "", true) + `,"message":` + g.object(3, "", false) + `}`
		case 3:
			body = `{"choices":[{"index":0,"delta":` + g.object(2, "", false) + `,"finish_reason":` + pick(r, "null", `"stop"`) + `}]}`
		case 4:
			body = `{"type":"response.output_text.delta","delta":` + g.quoted(pick(r, texts...)) + `,"item_id":"msg_` + pick(r, "1", "2") + `"}`
		case 5:
			body = pick(r, `{`, `{"type":"x",`) + `"TYPE":` + pick(r, `"ping"`, `null`, `5`, `""`, `"message_delta"`) +
				pick(r, "", `,"TYPE":"x"`, `,"Type":"ping"`, `,"TYPE":true`) + `,"content":[{"text":"a"},{"text":"b"}],"n":` + pick(r, "1", "1e400") + `}`
		default:
			body = `{"type":"content_block_delta","index":` + pick(r, "0", "1") + `,"delta":{"type":"text_delta",` + pick(r, `"text"`, `"partial_json"`, `"thinking"`, `"top_logprobs"`) + `:` + g.quoted(pick(r, texts...)) + `}}`
		}
		body = broken(r, body)
		if at := strings.Index(body, ","); at > 0 && chance(r, 8) {
			body = body[:at] + end + "data:" + body[at:]
		}
		out.WriteString(pick(r, "data: ", "data:", "data: ", "data: ", "data:  ", "Data: ") + body + end)
		if chance(r, 10) {
			out.WriteString(pick(r, ": comment", "id: 1", "retry: 5", "\t", "data", "event") + end)
		}
		if !chance(r, 5) {
			out.WriteString(end)
		}
	}
	text := out.String()
	if chance(r, 20) {
		text = strings.TrimRight(text, "\r\n")
	}
	return text
}

func pathText(r *rand.Rand) string {
	parts := make([]string, 1+r.Intn(3))
	for i := range parts {
		switch r.Intn(6) {
		case 0:
			parts[i] = pick(r, nameKeys...)
		case 1:
			parts[i] = pick(r, fieldKeys...)
		default: // a random name of the two rules
			sets := []string{"abc", "abcdefghijklmnopqrstuvwxyz", "0123456789", "abcdef0123456789", "abcXYZ019", "ABCDEF-0"}
			var words []string
			for range 1 + r.Intn(3) {
				set := pick(r, sets...)
				word := make([]byte, pick(r, 1, 2, 3, 4, 6, 7, 8, 9, 16, 20, 21))
				for k := range word {
					word[k] = set[r.Intn(len(set))]
				}
				words = append(words, string(word))
			}
			parts[i] = strings.Join(words, "_")
		}
		parts[i] += pick(r, "", "", "[]", "[][]", "]")
	}
	return strings.Join(parts, ".")
}

func typeSet(r *rand.Rand) string {
	if chance(r, 20) {
		return "null"
	}
	all := []string{"array", "boolean", "number", "object", "string"}
	var out []string
	for _, t := range all {
		if chance(r, 40) {
			out = append(out, t)
		}
	}
	if len(out) == 0 {
		return pick(r, all...)
	}
	return strings.Join(out, "|")
}

// ---- diff, versions, halves ----

func leafPath(r *rand.Rand) string {
	parts := make([]string, 1+r.Intn(5))
	for i := range parts {
		parts[i] = pick(r, "a", "b", "tools[]", "type", "id", "Date", "created", "{*}", "x", "schema", "function", "v[]")
	}
	return strings.Join(parts, ".")
}

func randomLeaves(r *rand.Rand, n int) []contract.Leaf {
	leaves := []contract.Leaf{}
	for range n {
		l := contract.Leaf{Path: leafPath(r), Type: pick(r, "string", "string", "string", "number", "boolean", "null", "array", "object", "cut", "invalid")}
		switch {
		case l.Type == "string" && chance(r, 40):
			l.Enum = pick(r, "stop", "text", "user")
		case l.Type == "string":
			l.Len, l.Hash = pick(r, 0, 5, 7, 8, 9, 30), pick(r, "", "h1", "h2", "h3", "h4")
		case l.Type == "cut" && !chance(r, 10):
			l.Path = pick(r, "{cut}", l.Path+".{cut}", l.Path+".{cut}", l.Path+".{cut}")
		case l.Type == "invalid" && chance(r, 50):
			l.Path = ""
		}
		leaves = append(leaves, l)
	}
	return leaves
}

func randomRecord(r *rand.Rand, n int) contract.ShapeRecord {
	rec := contract.ShapeRecord{ReducerVersion: 1, Records: []contract.Record{}}
	for range pick(r, 0, 1, 1, 1, 2) {
		rec.Records = append(rec.Records, contract.Record{Event: pick(r, "", "ping", "message_start"), Leaves: randomLeaves(r, r.Intn(n+1))})
	}
	return rec
}

func diffArgs(r *rand.Rand) []any {
	in := randomRecord(r, 9)
	// The output has most of the fields of the input, some of them moved or changed.
	out := contract.ShapeRecord{ReducerVersion: 1, Records: []contract.Record{{Leaves: []contract.Leaf{}}}}
	leaves := &out.Records[0].Leaves
	for _, rec := range in.Records {
		for _, l := range rec.Leaves {
			parts := strings.Split(l.Path, ".")
			at := r.Intn(len(parts))
			switch r.Intn(7) {
			case 0:
				continue
			case 1:
				parts[at] = pick(r, "renamed", "function.parameters", "a.b.c")
			case 2:
				parts = slices.Delete(parts, at, at+1)
			case 3:
				l.Type = pick(r, "null", "string", "number", "cut")
			case 4:
				l.Enum = pick(r, "", "stop", "user")
			}
			l.Path = strings.Join(parts, ".")
			*leaves = append(*leaves, l)
		}
	}
	r.Shuffle(len(*leaves), func(i, j int) { (*leaves)[i], (*leaves)[j] = (*leaves)[j], (*leaves)[i] })
	*leaves = append(*leaves, randomLeaves(r, r.Intn(4))...)
	if r.Intn(100) == 0 {
		in.Records = append(in.Records, contract.Record{Leaves: randomLeaves(r, 400)})
		*leaves = append(*leaves, randomLeaves(r, 60)...)
	}
	mappings, noise := []contract.Mapping{}, []string{}
	for range r.Intn(3) {
		mappings = append(mappings, contract.Mapping{InPath: leafPath(r), OutPath: leafPath(r)})
		if n := len(*leaves); n > 0 && len(in.Records) > 0 && len(in.Records[0].Leaves) > 0 {
			mappings = append(mappings, contract.Mapping{InPath: in.Records[0].Leaves[0].Path, OutPath: (*leaves)[r.Intn(n)].Path})
		}
	}
	for range r.Intn(3) {
		noise = append(noise, pick(r, "x", "V", "type", "a.b", "schema", ""))
	}
	return []any{in, out, mappings, noise}
}

func version(r *rand.Rand) string {
	parts := make([]string, pick(r, 3, 3, 3, 3, 1, 2, 4))
	for i := range parts {
		parts[i] = pick(r, "0", "1", "2", "9", "10", "010", "", "x", "+5", "-3", "99999999999999999999", "-99999999999999999999", "1_0")
		if chance(r, 60) {
			parts[i] = pick(r, "1", "2", "10")
		}
	}
	return strings.Join(parts, ".") + pick(r, "", "+20260923T120000Z", "+20260923T140000Z", "+", "+a+b")
}

func validText(r *rand.Rand) string {
	var v string
	switch r.Intn(6) {
	case 0:
		v = pick(r, "openai", "openai-chat", "anthropic", "responses", "responses-ws", "vertex", "auto", "antigravity", "gemini", "OpenAI", "")
	case 1:
		v = strings.Repeat(pick(r, "a", "Z", "0", "_", "-", ".", "/", "@", ":", "+", "é", "\n"), pick(r, 1, 15, 16, 17, 64, 65, 128, 129))
	case 2:
		v = "trace-0123456789" + pick(r, "", "abc", " ", ".")
	case 3:
		v = pick(r, "1.2.3", "12345.0.1", "123456.0.1", "1.2", "1..3", "1.2.3.4", "0.0.0") + pick(r, "", "-", "+", " ") + pick(r, "", "beta.1", strings.Repeat("a", 32), strings.Repeat("a", 33), "a_b", "é")
	default:
		time := fmt.Sprintf("%04d%02d%02dT%02d%02d%02dZ", pick(r, 2026, 2026, 2026, 2024, 0, 2027), pick(r, 9, 9, 2, 0, 12, 13, 6), pick(r, 24, 25, 25, 0, 29, 30, 31, 32), pick(r, 0, 12, 12, 23, 24), pick(r, 0, 0, 59, 60), pick(r, 0, 1, 59, 60))
		v = pick(r, "1.2.3", "1.2.3", "1.2.3", "1.2", "01.2.3") + pick(r, "+", "+", "+", "+", "-", "") + time + pick(r, "", "", "", "", "x")
	}
	if chance(r, 5) {
		c := []rune(v)
		at := r.Intn(len(c) + 1)
		v = string(c[:at]) + pick(r, "x", "٣", " ", "\n", "0") + string(c[at:])
	}
	return v
}

func halfText(r *rand.Rand) string {
	g := docGen{r: r, space: " \n"}
	value := func() string {
		if chance(r, 90) {
			return g.quoted(pick(r, texts...))
		}
		return pick(r, "null", "null", "1", "{}", "[]", "true")
	}
	var fields []string
	for _, name := range []string{"toolRequest", "toolResponse", "toolVersion", "switcherVersion"} {
		if chance(r, 85) {
			fields = append(fields, `"`+name+`":`+value())
		}
	}
	if chance(r, 80) {
		fields = append(fields, `"converter":`+pick(r, "null", "{}", `{"inFormat":`+value()+`,"outFormat":`+value()+`}`, `{"outFormat":`+value()+`,"other":[1]}`))
	}
	if chance(r, 20) {
		fields = append(fields, `"extra":`+g.value(2, "", false))
	}
	r.Shuffle(len(fields), func(i, j int) { fields[i], fields[j] = fields[j], fields[i] })
	return broken(r, "{"+strings.Join(fields, ",")+"}")
}

func gzipArgs(r *rand.Rand) []any {
	text := rawBytes(docText(r))
	large := r.Intn(100) == 0
	if large {
		text = make([]byte, contract.MaxHalfBytes+r.Intn(3)-1)
	}
	var buf bytes.Buffer
	for range pick(r, 1, 1, 1, 2) {
		level := pick(r, 0, 1, 6, 9)
		if large {
			level = 6
		}
		zw, _ := gzip.NewWriterLevel(&buf, level)
		if chance(r, 10) {
			zw.Name, zw.Comment, zw.Extra = "half.json", "comment", []byte("extra")
		}
		_, _ = zw.Write(text)
		_ = zw.Close()
	}
	b := buf.Bytes()
	switch r.Intn(12) {
	case 0:
		return []any{rawText(b[:r.Intn(len(b))]), true, false}
	case 1:
		return []any{rawText(append(b, "tail"...)), chance(r, 50), false}
	case 2:
		at, bits := r.Intn(len(b)), 8
		if bytes.HasSuffix(b[:at], []byte("\x1f\x8b\x08")) {
			bits = 5 // the port refuses an archive with a reserved flag, and Go does not
		}
		b[at] ^= byte(1 << r.Intn(bits))
		return []any{rawText(b), true, true}
	case 3:
		if !large {
			return []any{rawText(text), chance(r, 20), false}
		}
	}
	return []any{rawText(b), chance(r, 70), false}
}

// ---- the observer ----

type driftOp struct {
	Op       string             `json:"op,omitzero"`
	Dir      string             `json:"dir,omitzero"`
	Provider string             `json:"provider,omitzero"`
	Client   string             `json:"client,omitzero"`
	Endpoint string             `json:"endpoint,omitzero"`
	Body     string             `json:"body,omitzero"`
	SSE      bool               `json:"sse,omitzero"`
	Times    int                `json:"times,omitzero"`
	Fields   []store.ShapeField `json:"fields,omitzero"`
}

// freshStore opens an empty database in a file: a second connection of ":memory:" would be another database. The
// file is in memory where the system can do that, because each script would wait for the disk.
func freshStore() (*store.Store, func()) {
	base := "/dev/shm"
	if _, err := os.Stat(base); err != nil {
		base = ""
	}
	dir, err := os.MkdirTemp(base, "parity-contract")
	if err != nil {
		panic(err)
	}
	s, err := store.Open(filepath.Join(dir, "db"))
	if err != nil {
		panic(err)
	}
	return s, func() { s.Close(); os.RemoveAll(dir) }
}

func table(s *store.Store, sql string) []string {
	out := []string{}
	rows, err := s.DB.Query(sql)
	if err != nil {
		return []string{err.Error()}
	}
	defer rows.Close()
	for rows.Next() {
		var text string
		if err := rows.Scan(&text); err != nil {
			panic(err)
		}
		// The sample of a change can end in half a character, which the port leaves out.
		out = append(out, strings.ReplaceAll(strings.ToValidUTF8(text, ""), "\ufffd", ""))
	}
	return out
}

func columns(names string) string {
	all := strings.Split(names, " ")
	for i := range all {
		all[i] = "quote(" + all[i] + ")"
	}
	return "SELECT " + strings.Join(all, " || ' ' || ")
}

func driftScript(a []json.RawMessage) any {
	s, end := freshStore()
	defer end()
	o := drift.ParityObserver(s)
	fields := func(op driftOp) []string {
		out := []string{}
		for _, f := range o.Fields(op.Dir, op.Provider, op.Endpoint) {
			out = append(out, fmt.Sprintf("%s %s %s %d %d %d %t %t", f.Key, f.Path, f.Type, f.Seen, f.FirstObs, f.LastObs, f.Gone, f.LastAt != ""))
		}
		slices.Sort(out)
		return out
	}
	var out []any
	for _, op := range arg[[]driftOp](a[0]) {
		switch op.Op {
		case "observe":
			for range op.Times {
				if op.Client == "" {
					o.Observe(op.Dir, op.Provider, op.Endpoint, rawBytes(op.Body), op.SSE)
				} else {
					o.ObserveFrom(op.Dir, op.Provider, op.Client, op.Endpoint, rawBytes(op.Body), op.SSE)
				}
			}
			o.Drain()
		case "seed":
			out = append(out, o.Seed(op.Dir, op.Provider, op.Endpoint, rawBytes(op.Body), op.SSE))
		case "flush":
			o.Flush()
		case "load":
			if err := s.SaveShapes(map[string]int64{op.Dir: int64(op.Times)}, op.Fields); err != nil {
				panic(err)
			}
			o = drift.ParityObserver(s)
		case "fields":
			out = append(out, fields(op))
		}
	}
	o.Flush()
	return append(out, fields(driftOp{}),
		table(s, columns("key observations")+" FROM shape_keys ORDER BY key"),
		table(s, columns("key path type seen first_obs last_obs gone last_at<>'' legacy")+" FROM shape_fields ORDER BY key, path"),
		table(s, columns("at<>'' direction provider endpoint event path kind old_type new_type sample client client_key_id acked")+
			" FROM shape_changes ORDER BY direction, provider, endpoint, client, event, path, kind, id"))
}

func driftOps(r *rand.Rand) []driftOp {
	g := docGen{r: r, exact: true}
	// Each document of a script has most of these fields.
	base := []string{`"model":"m"`, `"temperature":1`, `"messages":[{"role":"user","content":"tiếng Việt 🙂 hello"}]`, `"top_logprobs":5`, `"tools":[{"input_schema":{"properties":{"city":{"type":"string"}}}}]`,
		`"nested":{"deep":{"x":[1,{"y":null}]}}`, `"metadata":{"user_id":"u"}`, `"safety_identifier":"` + strings.Repeat("é", 150) + `"`}
	doc := func() string {
		if chance(r, 5) {
			return broken(r, g.object(3, "", false))
		}
		var fields []string
		for _, f := range base {
			switch {
			case chance(r, 12):
			case chance(r, 10):
				name, _, _ := strings.Cut(f, ":")
				fields = append(fields, name+":"+pick(r, "null", "null", `"text"`, "1", `[1]`, `{"x":1}`))
			default:
				fields = append(fields, f)
			}
		}
		if chance(r, 20) {
			fields = append(fields, `"new":`+pick(r, "1", `{"a":{"b":1}}`, `[{"a":1}]`))
		}
		r.Shuffle(len(fields), func(i, j int) { fields[i], fields[j] = fields[j], fields[i] })
		return "{" + strings.Join(fields, ",") + "}"
	}
	var ops []driftOp
	for range 3 + r.Intn(9) {
		op := driftOp{Op: "observe", Dir: pick(r, "request", "request", "response"), Provider: pick(r, "p", "p", "p|q"), Endpoint: pick(r, "chat", "chat", "a|b", "c@d"), Client: pick(r, "", "", "cli", "a|b"), Body: doc(), Times: pick(r, 1, 1, 2, 4, 20, 21, 25)}
		if chance(r, 60) {
			op.Dir, op.Provider, op.Endpoint, op.Client = "request", "p", "chat", ""
		}
		switch r.Intn(12) {
		case 0:
			op.Op = "seed"
		case 1:
			op.Op = "flush"
		case 2:
			op.Op = "fields"
			op.Dir, op.Provider, op.Endpoint = pick(r, "", op.Dir), pick(r, "", op.Provider), pick(r, "", op.Endpoint, "c")
		case 3:
			op = driftOp{Op: "load", Dir: "request|p|chat|", Times: 30, Fields: []store.ShapeField{}}
			for range r.Intn(4) {
				first := int64(1 + r.Intn(5))
				op.Fields = append(op.Fields, store.ShapeField{Key: pick(r, op.Dir, op.Dir, "request|p|other|"), Path: pick(r, "{*}", "nested.{*}", "model", "gone_field"), Type: typeSet(r),
					Seen: int64(r.Intn(30)), FirstObs: first, LastObs: first + int64(r.Intn(30)), Gone: chance(r, 20), LastAt: pick(r, "", "2026-09-24T12:00:00Z"), Legacy: chance(r, 70)})
			}
		case 4:
			op.SSE = true
			op.Body = "data: " + op.Body + "\n\nevent: x\ndata: " + doc() + "\n\ndata: [DONE]\n\n"
		}
		ops = append(ops, op)
	}
	return ops
}

// ---- the lab ----

type labShape struct {
	Half      string `json:"half"`
	Direction string `json:"direction"`
	Record    string `json:"record"`
}

type labOp struct {
	Op       string               `json:"op,omitzero"`
	ID       string               `json:"id,omitzero"`
	Key      string               `json:"key,omitzero"`
	Trusted  bool                 `json:"trusted,omitzero"`
	Model    string               `json:"model,omitzero"`
	Provider string               `json:"provider,omitzero"`
	Agent    string               `json:"agent,omitzero"`
	Endpoint string               `json:"endpoint,omitzero"`
	Body     string               `json:"body,omitzero"`
	Fill     int                  `json:"fill,omitzero"`
	SSE      bool                 `json:"sse,omitzero"`
	Complete bool                 `json:"complete,omitzero"`
	Half     contract.HalfPayload `json:"half,omitzero"`
	Trace    store.ContractTrace  `json:"trace,omitzero"`
	Shapes   []labShape           `json:"shapes,omitzero"`
	Times    int                  `json:"times,omitzero"`
	Answers  map[string]string    `json:"answers,omitzero"`
	Fail     bool                 `json:"fail,omitzero"`
	NoModel  bool                 `json:"noModel,omitzero"`
	Path     string               `json:"path,omitzero"`
	Type     string               `json:"type,omitzero"`
	Status   string               `json:"status,omitzero"`
	Who      string               `json:"who,omitzero"`
	Action   string               `json:"action,omitzero"`
}

// labJudge gives the wanted answers and writes down what it was asked.
type labJudge struct {
	op    labOp
	asked []string
}

func (j *labJudge) HasDecisionModel() bool { return !j.op.NoModel }

func (j *labJudge) JudgeCandidates(_ context.Context, keyID string, candidates []contract.Candidate, unmatched []string, approved []contract.Mapping, _ []string) (map[string]string, error) {
	b, _ := json.Marshal([]any{keyID, candidates, append([]string{}, unmatched...), append([]contract.Mapping{}, approved...)})
	j.asked = append(j.asked, string(b))
	if j.op.Fail {
		return nil, errors.New("timeout")
	}
	out := map[string]string{}
	for _, c := range candidates {
		if v, ok := j.op.Answers[c.Path]; ok {
			out[c.Path] = v
		} else if v, ok := j.op.Answers["*"]; ok {
			out[c.Path] = v
		}
	}
	return out, nil
}

var labIDs = regexp.MustCompile(`fnd_[0-9a-f]{20}|golden_[0-9a-f]{32}`)

func labScript(a []json.RawMessage) any {
	s, end := freshStore()
	defer end()
	judge, alerts := &labJudge{}, []string{}
	var captures *contract.CaptureManager
	var consumer *contract.Consumer
	open := map[string]*contract.Capture{}
	start := func() error {
		captures = contract.NewCaptureManager(s, []byte("key"))
		consumer = contract.NewConsumer(s, contract.NewJudgeManager(s, judge), func(model, tool, text string) {
			alerts = append(alerts, model+" "+tool+" "+text)
		})
		captures.SetEnqueue(func(id string) { consumer.Enqueue(id) })
		consumer.SetReleaseQueueSlot(captures.ReleaseQueueSlot)
		open = map[string]*contract.Capture{}
		return consumer.StartupRecovery()
	}
	if err := start(); err != nil {
		panic(err)
	}
	var keys []string // name, id, name, id …
	keyOf := func(name string) string {
		for i := 0; i < len(keys); i += 2 {
			if keys[i] == name {
				return keys[i+1]
			}
		}
		return name
	}
	clean := func(text string) string {
		for i := 0; i < len(keys); i += 2 {
			text = strings.ReplaceAll(text, keys[i+1], keys[i])
		}
		return labIDs.ReplaceAllStringFunc(text, func(id string) string { return id[:4] })
	}
	run := func(op labOp) string {
		c := open[op.ID]
		key := keyOf(op.Key)
		switch op.Op {
		case "key":
			k, err := s.CreateAPIKey(op.ID, nil)
			if err != nil {
				panic(err)
			}
			keys = append(keys, op.ID, k.ID)
			return errText(s.SetAPIKeyTrusted(k.ID, op.Trusted))
		case "trust":
			return errText(s.SetAPIKeyTrusted(key, op.Trusted))
		case "claim", "golden":
			var ok bool
			if op.Op == "claim" {
				c, ok = captures.ClaimTraced(op.ID, key, op.Trusted, op.Model, op.Provider, op.Endpoint)
			} else {
				c, ok = captures.ClaimGolden(key, op.Trusted, op.Provider, op.Agent, op.Endpoint)
			}
			if ok {
				open[op.ID] = c
			}
			return fmt.Sprint(ok)
		case "req", "resp":
			if c == nil {
				return "no capture"
			}
			body := append(bytes.Repeat([]byte(" "), op.Fill), rawBytes(op.Body)...)
			if op.Op == "req" {
				c.WriteReq(body)
			} else {
				c.WriteResp(body)
			}
			return ""
		case "seal", "abort":
			if c == nil {
				return "no capture"
			}
			delete(open, op.ID)
			if op.Op == "abort" {
				c.ReleaseOnAbort()
				return ""
			}
			close(c.ProducerDone)
			var failed error
			if !op.Complete {
				failed = errors.New("broken off")
			}
			return errText(c.Seal(op.SSE, failed, nil))
		case "half":
			code, err := captures.SubmitHalf(op.ID, key, op.Trusted, &op.Half)
			return fmt.Sprintf("%d %s", code, errText(err))
		case "insert":
			for i := range op.Times {
				n := fmt.Sprintf("%c%c", 'a'+i/26, 'a'+i%26)
				t := op.Trace
				t.ID, t.KeyID = strings.ReplaceAll(op.ID, "%n", n), key
				if err := s.InsertContractTrace(t); err != nil {
					return "not new"
				}
				for _, sh := range op.Shapes {
					if err := s.InsertContractShape(t.ID, sh.Half, sh.Direction, strings.ReplaceAll(sh.Record, "%n", n), 1); err != nil {
						panic(err)
					}
				}
			}
			return ""
		case "process":
			for _, id := range table(s, "SELECT id FROM contract_traces WHERE status = 'queued' ORDER BY rowid") {
				consumer.ProcessTraceSync(id)
			}
			return ""
		case "judge":
			judge.op = op
			return ""
		case "leases":
			_, err := s.DB.Exec("UPDATE contract_signatures SET lease_until = ? WHERE verdict_state = 'pending'", op.Times)
			return errText(err)
		case "resolve":
			ids := table(s, "SELECT id FROM contract_findings WHERE path = '"+op.Path+"' ORDER BY model, client_format, direction LIMIT 1")
			return errText(contract.ResolveFinding(s, append(ids, "unknown")[0], op.Status, keyOf(op.Who), "note"))
		case "review":
			sig, err := s.ReviewSignatureVerdict(op.Model, "anthropic", op.Endpoint, op.Path, op.Type, op.Action)
			if err != nil {
				return errText(err)
			}
			t, err := s.GetContractTrace(sig.FirstTraceID)
			if err != nil {
				return "no trace"
			}
			target, _ := strings.CutPrefix(sig.Verdict, "renamed:")
			if op.Action == "reject" {
				target = ""
			}
			return errText(contract.HandleLostCandidate(s, t, contract.Candidate{Model: sig.Model, ClientFormat: sig.ClientFormat, Direction: sig.Direction, Path: sig.Path, Type: sig.Type}, target))
		case "policy":
			b, _ := json.Marshal(consumer.GetPolicy())
			return string(b)
		case "restart":
			return errText(start())
		}
		panic("no operation " + op.Op)
	}
	out := []any{}
	for _, op := range arg[[]labOp](a[0]) {
		result := run(op)
		states := table(s, "SELECT id || '=' || status || trusted FROM contract_traces ORDER BY rowid DESC LIMIT 12")
		out = append(out, clean(op.Op+" "+result+" | "+strings.Join(states, " ")))
	}
	var shapes []string
	for _, line := range table(s, "SELECT trace_id || ' ' || half || ' ' || direction || ' ' || (created_at > 0) || ' ' || record FROM contract_shapes ORDER BY trace_id, half, direction") {
		at := strings.Index(line, "{")
		var rec contract.ShapeRecord
		if at >= 0 && json.Unmarshal([]byte(line[at:]), &rec) == nil {
			line = line[:at] + shapeText(rec)
		}
		shapes = append(shapes, line)
	}
	slices.SortStableFunc(shapes, func(a, b string) int { return strings.Compare(clean(a), clean(b)) })
	tables := [][]string{
		table(s, columns("id key_id trusted created>0 provider model client_format upstream_format tool tool_version switcher_version status reducer_version direction")+" FROM contract_traces ORDER BY rowid"),
		shapes,
		table(s, columns("kind subject direction half format event path type seen first_seen>0 last_seen>=first_seen gone reducer_version key_id first_trace_id")+" FROM contract_learned ORDER BY kind, subject, direction, half, format, event, path"),
		table(s, columns("model client_format direction path type verdict verdict_state error_count judged_at>0 lease_until>1000 key_id first_trace_id reducer_version")+" FROM contract_signatures ORDER BY model, client_format, direction, path, type"),
		table(s, columns("id model client_format direction path reducer_version tool class mapping confidence first_trace first_trace_trusted last_trace exempt_trace count status fixed_in clean_traces created_at>0 updated_at>=created_at")+
			" FROM contract_findings ORDER BY model, client_format, direction, path"),
		table(s, columns("path at>0 who old_status new_status note")+" FROM contract_finding_history JOIN contract_findings f ON f.id = finding_id ORDER BY contract_finding_history.id"),
		table(s, columns("name count updated_at>0")+" FROM contract_counters ORDER BY name"),
		judge.asked,
		alerts,
		{fmt.Sprint(consumer.DroppedCount())},
	}
	for _, t := range tables {
		for i := range t {
			t[i] = clean(t[i])
		}
		out = append(out, strings.Join(t, "\n"))
	}
	return out
}

func recordText(r *rand.Rand, paths []string) string {
	if chance(r, 2) {
		return pick(r, "{broken", `{"records":null}`, `{"reducerVersion":1,"records":[{"leaves":null}]}`, "[]")
	}
	rec := contract.ShapeRecord{ReducerVersion: 1, Records: []contract.Record{{Event: pick(r, "", "", "ping", "message_start", "custom")}}}
	for range pick(r, 0, 0, 0, 1) {
		rec.Records = append(rec.Records, contract.Record{Event: pick(r, "ping", "message_start"), Leaves: randomLeaves(r, 2)})
	}
	for _, p := range paths {
		if chance(r, 80) {
			rec.Records[0].Leaves = append(rec.Records[0].Leaves, contract.Leaf{Path: p, Type: pick(r, "string", "string", "string", "number"), Len: 5})
		}
	}
	if chance(r, 4) {
		rec.Records[0].Leaves = append(rec.Records[0].Leaves, contract.Leaf{Path: pick(r, "{cut}", "a.{cut}"), Type: "cut"})
	}
	b, _ := json.Marshal(rec)
	return string(b)
}

func labOps(r *rand.Rand) []labOp {
	ops := []labOp{{Op: "key", ID: "@1", Trusted: true}, {Op: "key", ID: "@2"}, {Op: "judge", Answers: map[string]string{"*": pick(r, "lost", "lost", "lost", "noise", "normalized", "renamed:0", "renamed:7", "renamed:x", "other")}, NoModel: chance(r, 10)}}
	paths := []string{"lost_a", "lost_b", "a.b.c", "tools[].x", "kept"}
	sent := []string{`{"model":"m"}`, `{"messages":[{"content":[{"text":"hello world"}]}]}`, `{"messages":[{"content":[{"type":"text"}]}]}`, `[1,"two",null]`, "", "not json"}
	answers := []string{`{"content":[{"text":"an answer"}]}`, `{"status":"ok"}`, `[]`, "",
		"event: content_block_delta\ndata: {\"delta\":{\"text\":\"a\"}}\n\nevent: content_block_delta\ndata: {\"delta\":{\"text\":\"b\"}}\n\n", "data: [DONE]\n\n", "event: ping\ndata: {\"a\":1}\n\n"}
	switchers := []string{"1.0.0+20260924T000000Z", "1.1.0+20260924T000000Z", "0.9.0+20260924T000000Z", "2.0.0+20260924T000000Z", ""}
	traces := 0
	trace := func() string {
		traces++
		if traces > 1 && chance(r, 5) {
			traces--
		}
		return fmt.Sprintf("trace-%010d", traces)
	}
	key := func() (string, bool) {
		switch r.Intn(6) {
		case 0:
			return "@2", chance(r, 20)
		case 1:
			return "", true
		case 2:
			return "", chance(r, 50)
		case 3:
			return "unknown", chance(r, 50)
		}
		return "@1", !chance(r, 10)
	}
	half := func() contract.HalfPayload {
		return contract.HalfPayload{ToolRequest: pick(r, sent...), ToolResponse: pick(r, answers...), ToolVersion: pick(r, "", "1.0.0", "1.0.1", "2.0.0"), SwitcherVersion: pick(r, switchers[:4]...),
			Converter: contract.ConverterFormat{InFormat: pick(r, "anthropic", "openai"), OutFormat: pick(r, "openai", "responses")}}
	}
	// One exchange that intact captures, with its half before or after the seal. The server writes a request once.
	written := map[string]bool{}
	exchange := func(id, name string, trusted bool) {
		ops = append(ops, labOp{Op: "claim", ID: id, Key: name, Trusted: trusted, Model: pick(r, "m", "m", "m2", "bad model"), Provider: "p"})
		if chance(r, 95) && !written[id] {
			written[id] = true
			fill := 0
			if r.Intn(150) == 0 {
				fill = contract.MaxHalfBytes - 20 + r.Intn(40)
			}
			ops = append(ops, labOp{Op: "req", ID: id, Body: pick(r, sent...), Fill: fill})
		}
		submit := labOp{Op: "half", ID: id, Key: name, Trusted: trusted, Half: half()}
		if chance(r, 5) {
			submit.Key, submit.Trusted = key()
		}
		early := chance(r, 40)
		if early {
			ops = append(ops, submit)
		}
		answer := pick(r, answers...)
		at := r.Intn(len(answer) + 1)
		ops = append(ops, labOp{Op: "resp", ID: id, Body: answer[:at]}, labOp{Op: "resp", ID: id, Body: answer[at:]})
		switch r.Intn(15) {
		case 0:
			delete(written, id)
			ops = append(ops, labOp{Op: "abort", ID: id})
		case 1:
		default:
			delete(written, id)
			ops = append(ops, labOp{Op: "seal", ID: id, SSE: strings.Contains(answer, "data:") != chance(r, 5), Complete: !chance(r, 8)})
		}
		if !early || chance(r, 15) {
			ops = append(ops, submit)
		}
	}
	insert := func(times int, lost []string) {
		id := trace()
		if times > 1 {
			id += "%n"
		}
		name, trusted := key()
		if chance(r, 50) {
			name, trusted = "@1", true
		}
		t := store.ContractTrace{Trusted: trusted, Created: 5, Provider: "p", Model: pick(r, "m", "m", "m", "m2", ""), ClientFormat: "anthropic", UpstreamFormat: pick(r, "openai", "openai", "responses"),
			Tool: pick(r, "", "", "claude", "codex", "other"), ToolVersion: pick(r, "", "1.0.0", "1.0.0", "1.1.0"), SwitcherVersion: pick(r, switchers...), Status: pick(r, "queued", "queued", "queued", "queued", "queued", "open", "lost"), ReducerVersion: 1}
		answer := recordText(r, paths)
		op := labOp{Op: "insert", ID: id, Key: name, Trace: t, Times: times, Shapes: []labShape{
			{"switcher", "request", recordText(r, lost)}, {"intact", "request", recordText(r, paths[4:])}, {"intact", "response", answer}, {"switcher", "response", recordText(r, paths)}}}
		op.Shapes = slices.DeleteFunc(op.Shapes, func(labShape) bool { return chance(r, 10) })
		ops = append(ops, op)
	}
	steps := 4 + r.Intn(14)
	for range steps {
		switch r.Intn(20) {
		case 0, 1, 2, 3:
			name, trusted := key()
			exchange(trace(), name, trusted)
		case 4:
			if chance(r, 30) { // the queue of an untrusted key
				for range 7 + r.Intn(4) {
					exchange(trace(), "unknown", false)
				}
			}
		case 5: // slots
			name, trusted := key()
			for range pick(r, 2, 3, 3, 18) {
				ops = append(ops, labOp{Op: "claim", ID: trace(), Key: name, Trusted: trusted, Model: "m", Provider: "p"})
			}
		case 6, 7:
			name, trusted := key()
			for i := range 1 + r.Intn(6) {
				id := fmt.Sprintf("golden%d-%d", len(ops), i)
				ops = append(ops, labOp{Op: "golden", ID: id, Key: name, Trusted: trusted, Provider: pick(r, "p", "p", "q"), Endpoint: "e",
					Agent: pick(r, "claude-cli/1.0.0 (x)", "claude-cli/1.0.0", "claude-cli/1.0."+fmt.Sprint(i), "codex_cli_rs/0."+fmt.Sprint(i)+".0\tx", "claude-cli/ 1.0.0", "claude-cli/x", "curl/1.0.0", "claude-cli/1.0.0-beta.1\nx")},
					labOp{Op: "req", ID: id, Body: pick(r, sent...)}, labOp{Op: "resp", ID: id, Body: pick(r, answers[:4]...)})
				if chance(r, 85) {
					ops = append(ops, labOp{Op: pick(r, "seal", "seal", "seal", "abort"), ID: id, Complete: true})
				}
			}
		case 8, 9, 10, 11, 12:
			insert(1, paths)
		case 13:
			insert(pick(r, 5, 19, 20, 21), paths[:4])
			ops = append(ops, labOp{Op: "process"}, labOp{Op: "policy"})
		case 14:
			if chance(r, 10) { // the calls of a day
				insert(55, []string{"field_%n"})
			}
			ops = append(ops, labOp{Op: "policy"})
		case 15:
			ops = append(ops, labOp{Op: "judge", Answers: map[string]string{pick(r, paths...): pick(r, "lost", "noise", "renamed:0", "renamed:1", "renamed:01", ""), "*": pick(r, "lost", "normalized", "bad")}, Fail: chance(r, 20), NoModel: chance(r, 10)})
		case 16:
			ops = append(ops, labOp{Op: "leases", Times: pick(r, 0, 1, 9_000_000_000_000)})
		case 17:
			ops = append(ops, labOp{Op: "resolve", Path: pick(r, paths...), Status: pick(r, "fixed", "fixed", "wontfix", "wontfix", "open"), Who: pick(r, "session", "master", "review:x", "@1", "key-admin")})
		case 18:
			ops = append(ops, labOp{Op: "review", Model: "m", Endpoint: pick(r, "request", "response"), Path: pick(r, paths...), Type: "string", Action: pick(r, "approve", "approve", "reject")})
		case 19:
			ops = append(ops, pick(r, labOp{Op: "restart"}, labOp{Op: "trust", Key: "@1", Trusted: chance(r, 50)}, labOp{Op: "trust", Key: "@2", Trusted: true}))
		}
		if chance(r, 60) {
			ops = append(ops, labOp{Op: "process"})
		}
	}
	return append(ops, labOp{Op: "process"}, labOp{Op: "policy"})
}
