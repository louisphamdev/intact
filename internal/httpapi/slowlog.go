package httpapi

import (
	"log"
	"net/http"
	"time"
)

// slowHeaders is how long a /v1 caller may wait for response headers before the
// call is logged. Claude Code gives up after 3 minutes without headers and the
// upstream error log skips a call whose client went away, so without this line
// such a hang leaves no trace at all.
const slowHeaders = 15 * time.Second

// timedWriter records when the first header left.
type timedWriter struct {
	http.ResponseWriter
	headerAt time.Time
	status   int
}

func (w *timedWriter) Unwrap() http.ResponseWriter { return w.ResponseWriter }

func (w *timedWriter) WriteHeader(code int) {
	if w.headerAt.IsZero() {
		w.headerAt, w.status = time.Now(), code
	}
	w.ResponseWriter.WriteHeader(code)
}

func (w *timedWriter) Write(b []byte) (int, error) {
	if w.headerAt.IsZero() {
		w.headerAt, w.status = time.Now(), http.StatusOK
	}
	return w.ResponseWriter.Write(b)
}

// timeHeaders logs a /v1 call whose headers came late or never came. It runs
// after the token gate, so the line names the caller's key.
func timeHeaders(next http.HandlerFunc) http.HandlerFunc {
	return func(w http.ResponseWriter, r *http.Request) {
		start := time.Now()
		tw := &timedWriter{ResponseWriter: w}
		next(tw, r)
		total := time.Since(start)
		gone := r.Context().Err() != nil
		switch {
		case tw.headerAt.IsZero():
			if gone || total >= slowHeaders {
				log.Printf("v1 slow: %s %s client=%s no headers after %s (client gone=%v)",
					r.Method, r.URL.Path, clientOf(r), total.Round(time.Millisecond), gone)
			}
		case gone || tw.headerAt.Sub(start) >= slowHeaders:
			// gone: intact may still write an error header after the caller left,
			// so a caller that gave up is logged whatever the header time.
			log.Printf("v1 slow: %s %s client=%s headers after %s status=%d total=%s (client gone=%v)",
				r.Method, r.URL.Path, clientOf(r), tw.headerAt.Sub(start).Round(time.Millisecond),
				tw.status, total.Round(time.Millisecond), gone)
		}
	}
}
