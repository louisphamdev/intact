package httpapi

import (
	"context"
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"path/filepath"
	"sync/atomic"
	"testing"
	"time"

	"github.com/louisphamdev/intact/internal/store"
)

// expireQuota makes the cached entry older than quotaTTL, as if a minute passed.
func expireQuota(a *api, id string) {
	a.quota.mu.Lock()
	q := a.quota.m[id]
	q.FetchedAt = time.Now().Add(-2 * quotaTTL).UTC().Format(time.RFC3339)
	a.quota.m[id] = q
	a.quota.mu.Unlock()
}

// A 429 from the usage endpoint holds further reads for at least
// quotaBackoffMin, also for refresh=1, instead of reading again each minute.
func TestQuota429BacksOff(t *testing.T) {
	orig := quotaFetchers["claude"]
	t.Cleanup(func() { quotaFetchers["claude"] = orig })
	s, err := store.Open(filepath.Join(t.TempDir(), "t.db"))
	if err != nil {
		t.Fatal(err)
	}
	defer s.Close()
	a, _ := newServer(s, nil, nil)
	c, _ := s.CreateConnection("claude", "k", "sec")

	var calls atomic.Int32
	quotaFetchers["claude"] = func(_ *api, _ context.Context, _ store.Connection, _ string) (AccountQuota, error) {
		calls.Add(1)
		return AccountQuota{}, &quotaHTTPError{Status: 429, Msg: "Rate limited"}
	}
	first := a.quotaFor(context.Background(), c, false)
	if first.Error == "" || calls.Load() != 1 {
		t.Fatalf("first read: err=%q calls=%d", first.Error, calls.Load())
	}
	expireQuota(a, c.ID)
	a.quotaFor(context.Background(), c, false)
	a.quotaFor(context.Background(), c, true)
	if n := calls.Load(); n != 1 {
		t.Fatalf("usage calls during backoff = %d, want 1", n)
	}

	// After the backoff the next read goes out again.
	a.quota.mu.Lock()
	q := a.quota.m[c.ID]
	if until := time.Until(q.retryUntil); until < quotaBackoffMin-time.Minute {
		t.Errorf("backoff %v, want about %v", until, quotaBackoffMin)
	}
	q.retryUntil = time.Now().Add(-time.Second)
	a.quota.m[c.ID] = q
	a.quota.mu.Unlock()
	expireQuota(a, c.ID)
	a.quotaFor(context.Background(), c, false)
	if n := calls.Load(); n != 2 {
		t.Fatalf("usage calls after backoff = %d, want 2", n)
	}
}

// Retry-After longer than the minimum wins, capped at quotaBackoffMax.
func TestQuotaBackoffRetryAfter(t *testing.T) {
	h := http.Header{}
	h.Set("Retry-After", "900")
	if d := quotaBackoff(&quotaHTTPError{Status: 429, RetryAfter: retryAfter(h)}); d != 15*time.Minute {
		t.Errorf("Retry-After 900 -> %v, want 15m", d)
	}
	h.Set("Retry-After", "99999")
	if d := quotaBackoff(&quotaHTTPError{Status: 429, RetryAfter: retryAfter(h)}); d != quotaBackoffMax {
		t.Errorf("huge Retry-After -> %v, want %v", d, quotaBackoffMax)
	}
	if d := quotaBackoff(&quotaHTTPError{Status: 429}); d != quotaBackoffMin {
		t.Errorf("no Retry-After -> %v, want %v", d, quotaBackoffMin)
	}
	if d := quotaBackoff(&quotaHTTPError{Status: 500}); d != 0 {
		t.Errorf("500 -> %v, want 0", d)
	}
}

// The quota page keeps the last good windows of an account whose read now
// fails, marked stale with the error; the cache used for routing does not.
func TestQuotaListShowsLastGoodWhenReadFails(t *testing.T) {
	orig := quotaFetchers["claude"]
	t.Cleanup(func() { quotaFetchers["claude"] = orig })
	s, err := store.Open(filepath.Join(t.TempDir(), "t.db"))
	if err != nil {
		t.Fatal(err)
	}
	defer s.Close()
	cfg := authConfig()
	a, h := newServer(s, nil, cfg)
	c, _ := s.CreateConnection("claude", "k", "sec")

	var fail atomic.Bool
	quotaFetchers["claude"] = func(_ *api, _ context.Context, _ store.Connection, _ string) (AccountQuota, error) {
		if fail.Load() {
			return AccountQuota{}, &quotaHTTPError{Status: 429, Msg: "Rate limited"}
		}
		return AccountQuota{Windows: []QuotaWindow{{Name: "5h", UsedPct: 40}}}, nil
	}
	get := func() AccountQuota {
		req := loopbackRequest("GET", "/api/quota", nil)
		req.Header.Set("Authorization", "Bearer "+cfg.APIToken)
		rec := httptest.NewRecorder()
		h.ServeHTTP(rec, req)
		var d struct{ Accounts []AccountQuota }
		if err := json.Unmarshal(rec.Body.Bytes(), &d); err != nil || len(d.Accounts) != 1 {
			t.Fatalf("/api/quota: %d %s", rec.Code, rec.Body.String())
		}
		return d.Accounts[0]
	}
	good := get()
	if good.Source != "api" || len(good.Windows) != 1 {
		t.Fatalf("good read: %+v", good)
	}
	fail.Store(true)
	expireQuota(a, c.ID)
	got := get()
	if got.Source != "stale" || len(got.Windows) != 1 || got.Windows[0].UsedPct != 40 || got.Error == "" {
		t.Fatalf("failed read: %+v, want stale 5h=40 with error", got)
	}
	if got.FetchedAt != good.FetchedAt {
		t.Errorf("stale fetchedAt %q, want the good read's %q", got.FetchedAt, good.FetchedAt)
	}
	a.quota.mu.Lock()
	cached := a.quota.m[c.ID]
	a.quota.mu.Unlock()
	if len(cached.Windows) != 0 || cached.Error == "" {
		t.Errorf("routing cache got stale windows: %+v", cached)
	}
}
