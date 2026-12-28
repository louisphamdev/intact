// Command parity compares the Rust port with the Go packages it replaces.
//
//	parity gen <seed> <count>   prints random calls, one JSON line each: {"f": "package.Name", "a": [arguments]}
//	parity run                  reads such lines and prints the result of each call of the Go function
//
// rust/parity runs the same lines on the port. Each group has a file and a build tag of its own, so it builds while
// another one is being changed; the tag parity is for all groups.
package main

import (
	"bufio"
	"encoding/json"
	"fmt"
	"math/rand"
	"os"
	"strconv"
)

// call is one line: a function and its arguments.
type call struct {
	F string            `json:"f"`
	A []json.RawMessage `json:"a"`
}

var (
	// functions maps "package.Name" to a function of the raw arguments. Its result is printed as JSON.
	functions = map[string]func(args []json.RawMessage) any{}
	// generators make one random call each. gen takes them in turn.
	generators []func(r *rand.Rand) (name string, args []any)
)

// arg reads one argument.
func arg[T any](raw json.RawMessage) T {
	var v T
	if err := json.Unmarshal(raw, &v); err != nil {
		panic(fmt.Sprintf("argument %s: %v", raw, err))
	}
	return v
}

// outcome is a result with its error, as the port prints a Result.
func outcome(v any, err error) any {
	if err != nil {
		return map[string]any{"error": err.Error()}
	}
	return map[string]any{"ok": v}
}

func main() {
	out := bufio.NewWriter(os.Stdout)
	defer out.Flush()
	enc := json.NewEncoder(out)
	switch {
	case len(os.Args) == 4 && os.Args[1] == "gen":
		seed, _ := strconv.ParseInt(os.Args[2], 10, 64)
		count, _ := strconv.Atoi(os.Args[3])
		r := rand.New(rand.NewSource(seed))
		for i := 0; i < count && len(generators) > 0; i++ {
			name, args := generators[i%len(generators)](r)
			if args == nil {
				args = []any{}
			}
			_ = enc.Encode(map[string]any{"f": name, "a": args})
		}
	case len(os.Args) == 2 && os.Args[1] == "run":
		in := bufio.NewReaderSize(os.Stdin, 1<<20)
		dec := json.NewDecoder(in)
		for {
			var c call
			if err := dec.Decode(&c); err != nil {
				return
			}
			f, ok := functions[c.F]
			if !ok {
				fmt.Fprintln(os.Stderr, "no function "+c.F)
				os.Exit(2)
			}
			_ = enc.Encode(f(c.A))
		}
	default:
		fmt.Fprintln(os.Stderr, "usage: parity gen <seed> <count> | parity run")
		os.Exit(2)
	}
}
