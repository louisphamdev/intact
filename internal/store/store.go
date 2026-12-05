// Package store keeps provider credentials in a SQLite database, or in PostgreSQL when Open gets a postgres:// DSN.
package store

import (
	"database/sql"
	"fmt"
	"os"
	"strings"

	_ "modernc.org/sqlite"
)

// Store owns the database handle.
type Store struct {
	DB *sql.DB
	pg bool // PostgreSQL through the rewriting connector (pgdriver.go); false = SQLite
}

const schema = `
CREATE TABLE IF NOT EXISTS connections (
	id          TEXT PRIMARY KEY,
	provider    TEXT NOT NULL,
	label       TEXT NOT NULL,
	secret      TEXT NOT NULL,
	is_active   INTEGER NOT NULL DEFAULT 1,
	created_at  TEXT NOT NULL,
	updated_at  TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS usage_daily (
	day           TEXT NOT NULL,
	connection_id TEXT NOT NULL,
	model         TEXT NOT NULL,
	input_tokens  INTEGER NOT NULL DEFAULT 0,
	output_tokens INTEGER NOT NULL DEFAULT 0,
	cached_tokens INTEGER NOT NULL DEFAULT 0,
	requests      INTEGER NOT NULL DEFAULT 0,
	PRIMARY KEY (day, connection_id, model)
);`

// Open opens the database at path and applies the schema.
// WAL keeps a reader from blocking the writer, which matters because the
// dashboard reads while requests are being served.
func Open(path string) (*Store, error) {
	path = testRedirect(path)
	pg := IsPostgresDSN(path)
	if !pg && path != ":memory:" && !strings.HasPrefix(path, "file:") {
		f, err := os.OpenFile(path, os.O_CREATE|os.O_RDWR, 0o600)
		if err != nil {
			return nil, fmt.Errorf("open database file: %w", err)
		}
		_ = f.Close()
		if err := os.Chmod(path, 0o600); err != nil {
			return nil, fmt.Errorf("chmod database file: %w", err)
		}
	}
	var db *sql.DB
	var err error
	if pg {
		db, err = openPostgres(path)
	} else {
		db, err = sql.Open("sqlite", path+"?_journal=WAL&_timeout=5000&_sync=NORMAL")
	}
	if err != nil {
		return nil, fmt.Errorf("open database: %w", err)
	}
	st := &Store{DB: db, pg: pg}
	if _, err := db.Exec(schema); err != nil {
		db.Close()
		return nil, fmt.Errorf("apply schema: %w", err)
	}
	if _, err := db.Exec(modelsSchema); err != nil {
		db.Close()
		return nil, fmt.Errorf("apply models schema: %w", err)
	}
	if err := st.migrateModels(); err != nil {
		db.Close()
		return nil, err
	}
	if _, err := db.Exec(errorsSchema); err != nil {
		db.Close()
		return nil, fmt.Errorf("apply errors schema: %w", err)
	}
	if err := st.migrateErrors(); err != nil {
		db.Close()
		return nil, err
	}
	if _, err := db.Exec(errorVerdictsSchema); err != nil {
		db.Close()
		return nil, fmt.Errorf("apply error verdicts schema: %w", err)
	}
	if err := st.migrateVerdicts(); err != nil {
		db.Close()
		return nil, err
	}
	if _, err := db.Exec(notifySchema); err != nil {
		db.Close()
		return nil, fmt.Errorf("apply notify schema: %w", err)
	}
	if _, err := db.Exec(providerDefsSchema); err != nil {
		db.Close()
		return nil, fmt.Errorf("apply provider defs schema: %w", err)
	}
	if _, err := db.Exec(pendingSchema); err != nil {
		db.Close()
		return nil, fmt.Errorf("apply pending schema: %w", err)
	}
	if _, err := db.Exec(driftSchema); err != nil {
		db.Close()
		return nil, fmt.Errorf("apply drift schema: %w", err)
	}
	if err := st.migrateDrift(); err != nil {
		db.Close()
		return nil, err
	}
	if _, err := db.Exec(apiKeySchema); err != nil {
		db.Close()
		return nil, fmt.Errorf("apply api key schema: %w", err)
	}
	if _, err := db.Exec(contractSchema); err != nil {
		db.Close()
		return nil, fmt.Errorf("apply contract schema: %w", err)
	}
	if _, err := db.Exec(filterSchema); err != nil {
		db.Close()
		return nil, fmt.Errorf("apply filter schema: %w", err)
	}
	if _, err := db.Exec(profilesSchema); err != nil {
		db.Close()
		return nil, fmt.Errorf("apply profiles schema: %w", err)
	}
	if err := st.migrateProfiles(); err != nil {
		db.Close()
		return nil, err
	}
	if err := st.migrateAPIKeys(); err != nil {
		db.Close()
		return nil, fmt.Errorf("migrate api keys: %w", err)
	}
	if err := st.migrateOAuth(); err != nil {
		db.Close()
		return nil, err
	}
	if err := st.migrateUsageCached(); err != nil {
		db.Close()
		return nil, err
	}
	if err := st.MigrateContract(); err != nil {
		db.Close()
		return nil, fmt.Errorf("migrate contract: %w", err)
	}
	if err := st.seedFilters(); err != nil {
		db.Close()
		return nil, fmt.Errorf("seed filters: %w", err)
	}
	if !pg && path != ":memory:" && !strings.HasPrefix(path, "file:") {
		for _, p := range []string{path + "-wal", path + "-shm"} {
			if _, err := os.Stat(p); err == nil {
				if err := os.Chmod(p, 0o600); err != nil {
					db.Close()
					return nil, fmt.Errorf("chmod database sidecar: %w", err)
				}
			}
		}
	}
	return st, nil
}

// Close releases the database handle.
func (s *Store) Close() error { return s.DB.Close() }

// tableInfo returns a query with the columns of SQLite's PRAGMA table_info
// (cid, name, type, notnull, dflt_value, pk) for either engine; table is a constant from this package.
func (s *Store) tableInfo(table string) string {
	if !s.pg {
		return "PRAGMA table_info(" + table + ")"
	}
	return "SELECT ordinal_position, column_name, data_type, CASE WHEN is_nullable = 'NO' THEN 1 ELSE 0 END, " +
		"column_default, 0 FROM information_schema.columns WHERE table_schema = current_schema() AND table_name = '" +
		table + "' ORDER BY ordinal_position"
}
