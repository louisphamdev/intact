package httpapi

import (
	"context"
	"errors"
	"fmt"
	"net/http"
	"sort"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"time"

	"github.com/louisphamdev/intact/internal/provider"
	"github.com/louisphamdev/intact/internal/store"
)

// QuotaWindow is one limit of an account: a rolling window, a monthly pool,
// a model's share. UsedPct is 0–100, or -1 when the provider gives no ratio.
type QuotaWindow struct {
	Name      string  `json:"name"`
	UsedPct   float64 `json:"usedPct"`
	Used      string  `json:"used,omitempty"`
	Limit     string  `json:"limit,omitempty"`
	ResetAt   string  `json:"resetAt,omitempty"`
	Unlimited bool    `json:"unlimited,omitempty"`
}

// AccountQuota is what intact knows of one account's quota.
type AccountQuota struct {
	ConnectionID string        `json:"connectionId"`
	Provider     string        `json:"provider"`
	Label        string        `json:"label"`
	Plan         string        `json:"plan,omitempty"`
	Source       string        `json:"source"` // "api": read from the provider; "headers": from the last answer; "stale": last good read, Error says why it is not current
	Windows      []QuotaWindow `json:"windows"`
	Resets       []QuotaReset  `json:"resets"`
	ResetsError  string        `json:"resetsError,omitempty"`
	Error        string        `json:"error,omitempty"`
	FetchedAt    string        `json:"fetchedAt"`

	// Block-present flags for Claude fresh read validation in claimReset.
	HasJuniperTide bool `json:"-"`
	HasCedarEmber  bool `json:"-"`

	// doneAt is when the read finished, at full precision; FetchedAt is rounded
	// to the second and marks the start.
	doneAt time.Time
	// retryUntil holds every read of this account after the provider
	// answered 429, so the page and classify429 do not keep the limit alive.
	retryUntil time.Time
}

const (
	quotaTTL        = time.Minute
	quotaBackoffMin = 5 * time.Minute
	quotaBackoffMax = 30 * time.Minute
)

// quotaBackoff is how long to stop reading after err: Retry-After within
// [quotaBackoffMin, quotaBackoffMax] for a 429, else 0.
func quotaBackoff(err error) time.Duration {
	var he *quotaHTTPError
	if !errors.As(err, &he) || he.Status != http.StatusTooManyRequests {
		return 0
	}
	return min(max(he.RetryAfter, quotaBackoffMin), quotaBackoffMax)
}

type quotaFlight struct {
	seq  uint64
	done chan struct{}
	res  AccountQuota
}

type quotaCache struct {
	mu        sync.Mutex
	seq       atomic.Uint64
	m         map[string]AccountQuota
	highWater map[string]uint64
	flights   map[string]*quotaFlight
	// lastGood is each account's last read with windows. Only the quota
	// list shows it; routing and classify429 read m, which holds the error.
	lastGood map[string]AccountQuota
}

// put stores res as the account's current quota; the caller holds mu.
func (qc *quotaCache) put(id string, res AccountQuota) {
	qc.m[id] = res
	if res.Error == "" && len(res.Windows) > 0 {
		if qc.lastGood == nil {
			qc.lastGood = map[string]AccountQuota{}
		}
		qc.lastGood[id] = res
	}
}

// withLastGood answers a failed read that has no windows with the account's
// last good read, marked stale and carrying the current error.
func (a *api) withLastGood(q AccountQuota) AccountQuota {
	if q.Error == "" || len(q.Windows) > 0 {
		return q
	}
	a.quota.mu.Lock()
	g, ok := a.quota.lastGood[q.ConnectionID]
	a.quota.mu.Unlock()
	if !ok {
		return q
	}
	g.Source, g.Error = "stale", q.Error
	return g
}

type quotaFetcher func(a *api, ctx context.Context, c store.Connection, token string) (AccountQuota, error)

// quotaFetchers read an account's quota from the provider's own endpoint.
var quotaFetchers = map[string]quotaFetcher{}

// quotaFetcherFor is the built-in reader of the account's provider, or the
// quotaUrl reader of a declared provider that sets one.
func (a *api) quotaFetcherFor(c store.Connection) (quotaFetcher, bool) {
	if fetch, ok := quotaFetchers[provider.Base(c.Provider)]; ok {
		return fetch, true
	}
	if p, ok := a.providerFor(c); ok && p.QuotaURL != "" {
		return quotaDeclared, true
	}
	return nil, false
}

// quotaFor returns an account's quota: from the provider when it has a quota
// endpoint, otherwise from the rate-limit headers of its last answer.
func (a *api) quotaFor(ctx context.Context, c store.Connection, refresh bool) AccountQuota {
	a.quota.mu.Lock()
	if a.quota.m == nil {
		a.quota.m = map[string]AccountQuota{}
	}
	if a.quota.highWater == nil {
		a.quota.highWater = map[string]uint64{}
	}
	if a.quota.flights == nil {
		a.quota.flights = map[string]*quotaFlight{}
	}

	q, hit := a.quota.m[c.ID]
	if hit && time.Now().Before(q.retryUntil) {
		a.quota.mu.Unlock()
		return q
	}
	if hit && !refresh {
		if t, err := time.Parse(time.RFC3339, q.FetchedAt); err == nil && time.Since(t) < quotaTTL {
			a.quota.mu.Unlock()
			return q
		}
	}

	hw := a.quota.highWater[c.ID]
	if !refresh {
		if f := a.quota.flights[c.ID]; f != nil && f.seq > hw {
			done := f.done
			a.quota.mu.Unlock()
			select {
			case <-done:
				a.quota.mu.Lock()
				cached, ok := a.quota.m[c.ID]
				a.quota.mu.Unlock()
				if ok {
					return cached
				}
				return f.res
			case <-ctx.Done():
				return AccountQuota{
					ConnectionID: c.ID, Provider: c.Provider, Label: c.Label,
					Windows: []QuotaWindow{}, Resets: []QuotaReset{},
					Error:     ctx.Err().Error(),
					FetchedAt: time.Now().UTC().Format(time.RFC3339),
				}
			}
		}
	}

	seq := a.quota.seq.Add(1)
	var myFlight *quotaFlight
	if !refresh {
		myFlight = &quotaFlight{seq: seq, done: make(chan struct{})}
		a.quota.flights[c.ID] = myFlight
	}
	a.quota.mu.Unlock()

	doFetch := func() AccountQuota {
		res := AccountQuota{
			ConnectionID: c.ID, Provider: c.Provider, Label: c.Label,
			Windows: []QuotaWindow{}, Resets: []QuotaReset{},
			FetchedAt: time.Now().UTC().Format(time.RFC3339),
		}
		fctx, cancel := context.WithTimeout(context.WithoutCancel(ctx), 20*time.Second)
		defer cancel()
		if fetch, ok := a.quotaFetcherFor(c); ok {
			token, err := a.secretFor(fctx, c.ID)
			if err == nil {
				var got AccountQuota
				if got, err = fetch(a, fctx, c, token); err == nil {
					got.ConnectionID, got.Provider, got.Label, got.Source, got.FetchedAt = c.ID, c.Provider, c.Label, "api", res.FetchedAt
					if got.Windows == nil {
						got.Windows = []QuotaWindow{}
					}
					if got.Resets == nil {
						got.Resets = []QuotaReset{}
					}
					res = got
				}
			}
			if err != nil {
				res.Error = err.Error()
				if d := quotaBackoff(err); d > 0 {
					res.retryUntil = time.Now().Add(d)
				}
			}
		}
		if len(res.Windows) == 0 {
			if snap, ok := a.rate.get(c.ID); ok {
				res.Windows = windowsFromHeaders(snap.Headers)
				res.Source = "headers"
				if len(res.Windows) > 0 {
					res.Error = ""
				}
			}
		}
		res.doneAt = time.Now()
		if res.Windows == nil {
			res.Windows = []QuotaWindow{}
		}
		if res.Resets == nil {
			res.Resets = []QuotaReset{}
		}
		return res
	}

	if refresh {
		res := doFetch()
		a.quota.mu.Lock()
		if seq > a.quota.highWater[c.ID] {
			a.quota.highWater[c.ID] = seq
			a.quota.put(c.ID, res)
		}
		a.quota.mu.Unlock()
		return res
	}

	go func() {
		res := doFetch()
		a.quota.mu.Lock()
		if seq > a.quota.highWater[c.ID] {
			a.quota.highWater[c.ID] = seq
			a.quota.put(c.ID, res)
		}
		myFlight.res = res
		close(myFlight.done)
		if a.quota.flights[c.ID] == myFlight {
			delete(a.quota.flights, c.ID)
		}
		a.quota.mu.Unlock()
	}()

	select {
	case <-myFlight.done:
		a.quota.mu.Lock()
		cached, ok := a.quota.m[c.ID]
		a.quota.mu.Unlock()
		if ok {
			return cached
		}
		return myFlight.res
	case <-ctx.Done():
		return AccountQuota{
			ConnectionID: c.ID, Provider: c.Provider, Label: c.Label,
			Windows: []QuotaWindow{}, Resets: []QuotaReset{},
			Error:     ctx.Err().Error(),
			FetchedAt: time.Now().UTC().Format(time.RFC3339),
		}
	}
}

// freshQuota calls the fetcher directly, no header fallback, no flight,
// stores through the sequence rule, fills the same fields as quotaFor,
// 20-second timeout on context.WithoutCancel.
func (a *api) freshQuota(ctx context.Context, c store.Connection) (AccountQuota, error) {
	fetch, ok := a.quotaFetcherFor(c)
	if !ok {
		return AccountQuota{}, fmt.Errorf("no quota fetcher for provider %q", c.Provider)
	}
	fctx, cancel := context.WithTimeout(context.WithoutCancel(ctx), 20*time.Second)
	defer cancel()
	token, err := a.secretFor(fctx, c.ID)
	if err != nil {
		return AccountQuota{}, err
	}
	seq := a.quota.seq.Add(1)
	got, err := fetch(a, fctx, c, token)
	if err != nil {
		return AccountQuota{}, err
	}
	got.ConnectionID = c.ID
	got.Provider = c.Provider
	got.Label = c.Label
	got.Source = "api"
	got.FetchedAt = time.Now().UTC().Format(time.RFC3339)
	if got.Windows == nil {
		got.Windows = []QuotaWindow{}
	}
	if got.Resets == nil {
		got.Resets = []QuotaReset{}
	}
	a.quota.mu.Lock()
	if a.quota.m == nil {
		a.quota.m = map[string]AccountQuota{}
	}
	if a.quota.highWater == nil {
		a.quota.highWater = map[string]uint64{}
	}
	if seq > a.quota.highWater[c.ID] {
		a.quota.highWater[c.ID] = seq
		a.quota.put(c.ID, got)
	}
	a.quota.mu.Unlock()
	return got, nil
}

// invalidateQuota clears an account's quota cache entry and raises the high-water mark.
func (a *api) invalidateQuota(connID string) {
	a.quota.mu.Lock()
	if a.quota.m != nil {
		delete(a.quota.m, connID)
	}
	if a.quota.highWater == nil {
		a.quota.highWater = map[string]uint64{}
	}
	a.quota.highWater[connID] = a.quota.seq.Add(1)
	a.quota.mu.Unlock()
}

// quotaList serves every active account's quota, read in parallel.
// Query: provider, connection, refresh=1.
func (a *api) quotaList(allowRefresh bool) http.HandlerFunc {
	return func(w http.ResponseWriter, r *http.Request) {
		conns, err := a.store.ListConnections()
		if err != nil {
			writeError(w, http.StatusInternalServerError, "cannot read connections")
			return
		}
		wantProvider := r.URL.Query().Get("provider")
		wantConn := r.URL.Query().Get("connection")
		refresh := false
		if allowRefresh && r.URL.Query().Get("refresh") == "1" {
			sfs := r.Header.Get("Sec-Fetch-Site")
			if sfs == "" || sfs == "same-origin" {
				refresh = true
			}
		}
		var list []store.Connection
		for _, c := range conns {
			if _, ok := a.providerFor(c); ok && c.IsActive &&
				(wantProvider == "" || c.Provider == wantProvider) &&
				(wantConn == "" || c.ID == wantConn) {
				list = append(list, c)
			}
		}
		out := make([]AccountQuota, len(list))
		var wg sync.WaitGroup
		for i, c := range list {
			wg.Add(1)
			go func(i int, c store.Connection) {
				defer wg.Done()
				ctx, cancel := context.WithTimeout(r.Context(), 20*time.Second)
				defer cancel()
				out[i] = a.withLastGood(a.quotaFor(ctx, c, refresh))
			}(i, c)
		}
		wg.Wait()
		sort.SliceStable(out, func(i, j int) bool {
			if out[i].Provider != out[j].Provider {
				return out[i].Provider < out[j].Provider
			}
			return out[i].Label < out[j].Label
		})
		writeJSON(w, map[string]any{"accounts": out})
	}
}

// windowsFromHeaders reads the rate-limit headers providers send with each
// answer: OpenAI-style x-ratelimit-{limit,remaining,reset}-{requests,tokens},
// Codex's x-codex-{primary,secondary}-*, Copilot's x-quota-snapshot-*.
// It never returns nil: the JSON of one account with null windows breaks the
// whole Quota page.
func windowsFromHeaders(h map[string]string) []QuotaWindow {
	out := []QuotaWindow{}
	// Codex: primary (short) and secondary (weekly) windows.
	for _, w := range []string{"primary", "secondary"} {
		used, ok := h["x-codex-"+w+"-used-percent"]
		if !ok {
			continue
		}
		pct, _ := strconv.ParseFloat(used, 64)
		qw := QuotaWindow{Name: w, UsedPct: pct}
		if mins, err := strconv.Atoi(h["x-codex-"+w+"-window-minutes"]); err == nil && mins > 0 {
			qw.Name = windowName(mins)
		}
		if at, err := strconv.ParseInt(h["x-codex-"+w+"-reset-at"], 10, 64); err == nil && at > 0 {
			qw.ResetAt = time.Unix(at, 0).UTC().Format(time.RFC3339)
		}
		out = append(out, qw)
	}
	// OpenAI-style request and token limits.
	for _, kind := range []string{"requests", "tokens"} {
		limit, remaining := h["x-ratelimit-limit-"+kind], h["x-ratelimit-remaining-"+kind]
		if limit == "" || remaining == "" {
			continue
		}
		l, _ := strconv.ParseFloat(limit, 64)
		rm, _ := strconv.ParseFloat(remaining, 64)
		qw := QuotaWindow{Name: kind, UsedPct: -1, Limit: limit, Used: strconv.FormatFloat(l-rm, 'f', -1, 64)}
		if l > 0 {
			qw.UsedPct = 100 * (l - rm) / l
		}
		if d := h["x-ratelimit-reset-"+kind]; d != "" {
			if dur, err := time.ParseDuration(d); err == nil {
				qw.ResetAt = time.Now().Add(dur).UTC().Format(time.RFC3339)
			}
		}
		out = append(out, qw)
	}
	// Copilot: x-quota-snapshot-<name>: ent=…&rem=…&ov=…&rst=… style values.
	for k, v := range h {
		name, ok := strings.CutPrefix(k, "x-quota-snapshot-")
		if !ok {
			continue
		}
		vals := map[string]string{}
		for _, part := range strings.Split(v, "&") {
			if kk, vv, ok := strings.Cut(part, "="); ok {
				vals[kk] = vv
			}
		}
		qw := QuotaWindow{Name: name, UsedPct: -1}
		if vals["ent"] == "-1" {
			qw.Unlimited = true
		}
		// ent is the entitlement (the window's total), rem the remaining count,
		// so used percent is (ent-rem)/ent. rem is a count, not a percent: on a
		// 500-unit window with 450 left, 100-rem would read -350.
		if rem, err := strconv.ParseFloat(vals["rem"], 64); err == nil && !qw.Unlimited {
			qw.Limit = vals["ent"]
			if ent, err := strconv.ParseFloat(vals["ent"], 64); err == nil && ent > 0 {
				qw.UsedPct = 100 * (ent - rem) / ent
				qw.Used = strconv.FormatFloat(ent-rem, 'f', -1, 64)
			}
		}
		if rst := vals["rst"]; rst != "" {
			qw.ResetAt = rst
		}
		out = append(out, qw)
	}
	sort.SliceStable(out, func(i, j int) bool { return out[i].Name < out[j].Name })
	return out
}

// windowName names a window by its length: 300 minutes is "5h", 10080 "7d".
func windowName(mins int) string {
	switch {
	case mins%1440 == 0:
		return strconv.Itoa(mins/1440) + "d"
	case mins%60 == 0:
		return strconv.Itoa(mins/60) + "h"
	}
	return strconv.Itoa(mins) + "m"
}
