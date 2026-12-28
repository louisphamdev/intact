//go:build parity || parity_translate

package main

import (
	"encoding/json"
	"errors"
	"io"
	"math/rand"
	"regexp"
	"slices"
	"strings"
)

// What the two halves of the group use: random JSON bodies, and results without their random ids and times.

// trRand makes values. bad is how often a field of an object is missing, null or of another type.
type trRand struct {
	*rand.Rand
	bad float64
	// typed is for a function that reads into a struct: a repeated key whose first value has a wrong type is an error there,
	// and the port reads the last one.
	typed bool
}

// trNew returns a source whose objects are all right in half of the calls.
func trNew(r *rand.Rand) trRand {
	if r.Intn(2) == 0 {
		return trRand{Rand: r}
	}
	return trRand{Rand: r, bad: []float64{0.02, 0.05, 0.15}[r.Intn(3)]}
}

func trPick[T any](r trRand, all ...T) T { return all[r.Intn(len(all))] }

// chance is true in p of 1.
func (r trRand) chance(p float64) bool { return r.Float64() < p }

// some returns 0 to most values of one kind.
func (r trRand) some(most int, each func() any) []any {
	out := []any{}
	for n := r.Intn(most + 1); n > 0; n-- {
		out = append(out, each())
	}
	return out
}

// text is a string that a rule of the translators can treat in a special way.
func (r trRand) text() string {
	switch r.Intn(12) {
	case 0:
		return ""
	case 1:
		return trPick(r, " ", "\n\t ", "\u00a0\u3000")
	case 2:
		return trPick(r, `say "x" \ y`, "<b>&amp;</b>", "a\u2028b\u2029", "tab\tnul\x00\x7f\b\f", "\ufffd")
	case 3:
		return trPick(r, "xin chào anh", "日本語のテキスト", "😀 emoji 👩‍💻", "é")
	case 4:
		return strings.Repeat(trPick(r, "a", "long text ", "chữ ", "😀"), 1+r.Intn(40))
	}
	return trPick(r, "hi", "ok", "do it", "line one\nline two", "null", "0", "{}", "[1]") + trPick(r, "", "", " more")
}

// number is a number text, small or at a limit that the translators know.
func (r trRand) number() any {
	return json.Number(trPick(r, "0", "1", "2", "5", "-1", "0.7", "1.0", "2.50", "1e+3", "1024", "1025", "1500", "1501", "4096", "6000",
		"6001", "8192", "8193", "20000", "64000", "64001", "200000", "99999999999999999999", "-99999999999999999999"))
}

// other is a value of any type, for the place of another one.
func (r trRand) other() any {
	return trPick[any](r, nil, nil, true, false, json.Number("7"), json.Number("1.50"), "", "text", []any{}, []any{nil}, []any{"a", json.Number("1")},
		map[string]any{}, map[string]any{"a": "b"}, []any{map[string]any{"type": "text", "text": "in a list"}})
}

// object takes pairs of a key and a value. A pair with the value trNone is left out.
func (r trRand) object(pairs ...any) map[string]any {
	out := map[string]any{}
	for i := 0; i < len(pairs); i += 2 {
		v := pairs[i+1]
		switch {
		case v == trNone:
		case !r.chance(r.bad):
			out[pairs[i].(string)] = v
		case r.Intn(3) > 0:
			out[pairs[i].(string)] = r.other()
		}
	}
	return out
}

// trNone is the value of a field that is not there.
var trNone any = new(struct{ int })

// maybe is the value in p of 1, else trNone.
func (r trRand) maybe(p float64, v any) any {
	if r.chance(p) {
		return v
	}
	return trNone
}

// json writes a value with its keys in a random order, and sometimes with white space, characters that Go escapes and a
// repeated key.
func (r trRand) json(v any) string {
	var b strings.Builder
	spaced, plain := r.chance(0.2), r.chance(0.5)
	space := func() {
		if spaced && r.Intn(3) == 0 {
			b.WriteString(trPick(r, " ", "\n  ", "\t", "\r\n"))
		}
	}
	var write func(v any)
	quote := func(s string) {
		q, _ := json.Marshal(s)
		text := string(q)
		if plain {
			text = strings.NewReplacer(`\u003c`, "<", `\u003e`, ">", `\u0026`, "&", `\u2028`, "\u2028").Replace(text)
		}
		b.WriteString(text)
	}
	write = func(v any) {
		space()
		switch x := v.(type) {
		case map[string]any:
			b.WriteByte('{')
			keys := make([]string, 0, len(x))
			for k := range x {
				keys = append(keys, k)
			}
			// A map has a random order of its own, which a seed does not repeat.
			slices.Sort(keys)
			r.Shuffle(len(keys), func(i, j int) { keys[i], keys[j] = keys[j], keys[i] })
			if len(keys) > 0 && r.chance(r.bad/4) {
				// The last value of a repeated key wins.
				quote(trPick(r, keys...))
				b.WriteByte(':')
				if r.typed {
					write(nil)
				} else {
					write(r.other())
				}
				b.WriteByte(',')
			}
			for i, k := range keys {
				if i > 0 {
					b.WriteByte(',')
				}
				space()
				quote(k)
				space()
				b.WriteByte(':')
				write(x[k])
			}
			b.WriteByte('}')
		case []any:
			b.WriteByte('[')
			for i, e := range x {
				if i > 0 {
					b.WriteByte(',')
				}
				write(e)
			}
			b.WriteByte(']')
		case string:
			quote(x)
		default:
			q, _ := json.Marshal(v)
			b.Write(q)
		}
		space()
	}
	write(v)
	return b.String()
}

// body is json for a whole request or answer: a few of them are no object, cut, or followed by more text.
func (r trRand) body(v any) string {
	if r.bad > 0 && r.chance(0.04) {
		v = r.other()
	}
	text := r.json(v)
	if r.bad > 0 && r.chance(0.04) {
		if r.Intn(2) == 0 {
			return text + trPick(r, " x", "{}", "\n\n", "]")
		}
		return text[:r.Intn(len(text)+1)]
	}
	return text
}

var (
	trID   = regexp.MustCompile(`[0-9a-f]{24}`)
	trTime = regexp.MustCompile(`"(created|created_at)":[0-9]+`)
)

// trFixed replaces what differs between two runs: the random ids and the times.
func trFixed(text string) string {
	return trTime.ReplaceAllString(trID.ReplaceAllString(text, "ID"), `"$1":0`)
}

// trResult is the body or the error of a translator. The two JSON readers word a broken text differently.
func trResult(body []byte, err error) any {
	var syntax *json.SyntaxError
	if errors.As(err, &syntax) || errors.Is(err, io.EOF) || errors.Is(err, io.ErrUnexpectedEOF) {
		err = errors.New("syntax error")
	}
	return outcome(trFixed(string(body)), err)
}

// trCuts are the places where a stream text is cut into the pieces that a converter gets.
func trCuts(r trRand, text string) []int {
	cuts := []int{}
	switch r.Intn(4) {
	case 0:
		for i := 1; i < len(text) && len(text) < 3000; i++ {
			cuts = append(cuts, i)
		}
	case 1:
	default:
		for at := r.Intn(200) + 1; at < len(text); at += r.Intn(200) + 1 {
			cuts = append(cuts, at)
		}
	}
	return cuts
}

// trReader returns a text in pieces, and then an error when there is one.
type trReader struct {
	text string
	cuts []int
	at   int
	err  string
}

func (p *trReader) Read(b []byte) (int, error) {
	if p.at == len(p.text) {
		if p.err != "" {
			return 0, errors.New(p.err)
		}
		return 0, io.EOF
	}
	end := len(p.text)
	for _, c := range p.cuts {
		if c > p.at {
			end = c
			break
		}
	}
	n := copy(b, p.text[p.at:end])
	p.at += n
	return n, nil
}

// trWriter collects what a converter writes.
type trWriter struct{ strings.Builder }

func (*trWriter) Flush() error { return nil }
