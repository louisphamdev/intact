//go:build pgtest

package store

import (
	"crypto/rand"
	"crypto/sha256"
	"database/sql"
	"encoding/hex"
	"os"
	"strings"
	"sync"

	_ "github.com/jackc/pgx/v5/stdlib"
)

// testRedirect runs the whole test suite on PostgreSQL: with INTACT_TEST_PG_DSN set, every SQLite path a test
// opens becomes its own schema in that database. The same path maps to the same schema, so a test that reopens
// its file sees its data; :memory: gets a fresh schema each time.
func testRedirect(path string) string {
	base := os.Getenv("INTACT_TEST_PG_DSN")
	if base == "" || IsPostgresDSN(path) {
		return path
	}
	var id string
	if path == ":memory:" || strings.HasPrefix(path, "file:") {
		b := make([]byte, 8)
		_, _ = rand.Read(b)
		id = hex.EncodeToString(b)
	} else {
		sum := sha256.Sum256([]byte(path))
		id = hex.EncodeToString(sum[:8])
	}
	schema := "t_" + id
	pgAdminOnce.Do(func() { pgAdmin, _ = sql.Open("pgx", base) })
	if pgAdmin != nil {
		_, _ = pgAdmin.Exec("CREATE SCHEMA IF NOT EXISTS " + schema)
	}
	sep := "?"
	if strings.Contains(base, "?") {
		sep = "&"
	}
	return base + sep + "search_path=" + schema
}

var (
	pgAdminOnce sync.Once
	pgAdmin     *sql.DB
)
