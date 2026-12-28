//go:build rustbin

package httpapi

import (
	"bufio"
	"encoding/json"
	"fmt"
	"io"
	"log"
	"maps"
	"net"
	"net/http"
	"net/url"
	"os"
	"os/exec"
	"strconv"
	"strings"
	"sync"
	"time"

	"github.com/louisphamdev/intact/internal/auth"
	"github.com/louisphamdev/intact/internal/store"
)

// run.sh puts this file in internal/httpapi with an overlay, and makes newServer return viaRust: then the tests of
// this package send their requests to the Rust binary, which works on the same database.

// maxLive bounds the servers that run at once. No test starts so many, so the oldest one belongs to a finished test.
const maxLive = 6

var live struct {
	sync.Mutex
	all []*exec.Cmd
}

func viaRust(s *store.Store, base map[string]string, cfg *auth.Config) http.Handler {
	l, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		panic(err)
	}
	addr := l.Addr().String()
	l.Close()

	cmd := exec.Command(os.Getenv("INTACT_RUST_BIN"), "-addr", addr, "-db", s.TestPath())
	cmd.Env = os.Environ()
	set := func(name, value string) { cmd.Env = append(cmd.Env, name+"="+value) }
	// The addresses that tests change in variables of the Go server.
	urls := map[string]string{"copilot-token": copilotTokenURL, "telegram": telegramAPI}
	maps.Copy(urls, base)
	b, _ := json.Marshal(urls)
	set("INTACT_TEST_BASE_URLS", string(b))
	set("INTACT_ARENA_URL", arenaAPI)
	// Nothing leaves this machine: what a test does not replace must fail at once.
	for _, name := range []string{"HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy"} {
		set(name, "http://127.0.0.1:9")
	}
	set("NO_PROXY", "127.0.0.1,localhost,::1")
	set("no_proxy", "127.0.0.1,localhost,::1")
	if cfg == nil {
		cmd.Args = append(cmd.Args, "-insecure-no-auth")
		set("INTACT_TOTP_SECRET", "")
	} else {
		key, ttl := cfg.TestParts()
		set("INTACT_TOTP_SECRET", cfg.TOTPSecret)
		set("INTACT_API_TOKEN", cfg.APIToken)
		set("INTACT_SESSION_KEY", string(key))
		set("INTACT_SESSION_TTL", strconv.FormatInt(ttl, 10))
	}
	lines, err := cmd.StderrPipe()
	if err == nil {
		err = cmd.Start()
	}
	if err != nil {
		return failed(err.Error())
	}
	if pids, err := os.OpenFile(os.Getenv("INTACT_RUST_PIDS"), os.O_APPEND|os.O_CREATE|os.O_WRONLY, 0o600); err == nil {
		fmt.Fprintln(pids, cmd.Process.Pid)
		pids.Close()
	}
	live.Lock()
	live.all = append(live.all, cmd)
	if len(live.all) > maxLive {
		live.all[0].Process.Kill()
		live.all = live.all[1:]
	}
	live.Unlock()

	// The log of the server goes where the log of the Go one goes: some tests read it there.
	ready := make(chan string, 1)
	go func() {
		var early strings.Builder
		up := false
		in := bufio.NewScanner(lines)
		in.Buffer(nil, 16<<20)
		for in.Scan() {
			line := in.Text()
			if !up && strings.Contains(line, "intact listening on") {
				up = true
				ready <- ""
				continue
			}
			if !up {
				early.WriteString(line + "\n")
			}
			fmt.Fprintln(log.Writer(), line)
		}
		if !up {
			ready <- "the Rust server did not start: " + early.String()
		}
		cmd.Wait()
	}()
	select {
	case why := <-ready:
		if why != "" {
			return failed(why)
		}
	case <-time.After(30 * time.Second):
		return failed("the Rust server did not start in 30 s")
	}
	client := &http.Transport{DisableCompression: true}
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) { forward(client, addr, w, r) })
}

// settle is the time that a server gets after an answer: a write to PostgreSQL takes longer than one to SQLite.
var settle = func() time.Duration {
	if os.Getenv("INTACT_TEST_PG_DSN") != "" {
		return 30 * time.Millisecond
	}
	return 2 * time.Millisecond
}()

func failed(why string) http.Handler {
	return http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) { http.Error(w, why, 599) })
}

func forward(client *http.Transport, addr string, w http.ResponseWriter, r *http.Request) {
	// go test -json puts this line under its test, so run.sh can tell which tests reached the Rust server.
	fmt.Println("RUSTBIN", r.Method, r.URL.Path)
	out := r.Clone(r.Context())
	out.RequestURI, out.Host = "", r.Host
	out.URL = &url.URL{Scheme: "http", Host: addr, Path: r.URL.Path, RawPath: r.URL.RawPath, RawQuery: r.URL.RawQuery}
	if _, ok := out.Header["User-Agent"]; !ok {
		out.Header["User-Agent"] = []string{""}
	}
	resp, err := client.RoundTrip(out)
	if err != nil {
		if r.Context().Err() == nil {
			http.Error(w, "the Rust server gave no answer: "+err.Error(), 599)
		}
		return
	}
	defer resp.Body.Close()
	for name, values := range resp.Header {
		w.Header()[name] = values
	}
	w.WriteHeader(resp.StatusCode)
	// The Go handler has written its usage row when it returns. Over a connection the answer can end before that.
	defer time.Sleep(settle)
	buf := make([]byte, 32<<10)
	for {
		n, err := resp.Body.Read(buf)
		if n > 0 {
			w.Write(buf[:n])
			http.NewResponseController(w).Flush()
		}
		if err != nil {
			if err != io.EOF && r.Context().Err() == nil {
				log.Printf("RUSTBIN the answer broke: %v", err)
			}
			return
		}
	}
}
