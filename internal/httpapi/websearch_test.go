package httpapi

import (
	"path/filepath"
	"strings"
	"testing"

	"github.com/louisphamdev/intact/internal/store"
)

func searchAPI(t *testing.T) *api {
	t.Helper()
	s, err := store.Open(filepath.Join(t.TempDir(), "t.db"))
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { s.Close() })
	if _, err := s.CreateConnection("antigravity", "ag", "fake-access-token"); err != nil {
		t.Fatal(err)
	}
	return &api{store: s}
}

// An active Antigravity account is not a search service: with no search service
// set, there is no searcher, and the reason names the variables to set.
func TestSearcherIgnoresAntigravityAccount(t *testing.T) {
	t.Setenv("INTACT_SEARCH_PROVIDER", "")
	a := searchAPI(t)
	if len(a.activeConnections("antigravity")) != 1 {
		t.Fatal("the test needs an active Antigravity account")
	}
	s, why := a.searcher()
	if s != nil {
		t.Fatalf("searcher = %T, want none", s)
	}
	if !strings.Contains(why, "INTACT_SEARCH_PROVIDER") || !strings.Contains(why, "INTACT_SEARCH_KEY") || strings.Contains(strings.ToLower(why), "antigravity") {
		t.Fatalf("reason = %q", why)
	}
}

func TestSearcherRefusesAntigravityProvider(t *testing.T) {
	t.Setenv("INTACT_SEARCH_PROVIDER", "antigravity")
	s, why := searchAPI(t).searcher()
	if s != nil || !strings.Contains(why, `unknown search provider "antigravity"`) {
		t.Fatalf("searcher = %T, reason = %q", s, why)
	}
}

func TestSearcherUsesSearchService(t *testing.T) {
	t.Setenv("INTACT_SEARCH_PROVIDER", "tavily")
	t.Setenv("INTACT_SEARCH_KEY", "k")
	s, why := searchAPI(t).searcher()
	if s == nil || why != "" {
		t.Fatalf("searcher = %T, reason = %q", s, why)
	}
}
