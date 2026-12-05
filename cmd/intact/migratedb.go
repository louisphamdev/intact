package main

import (
	"database/sql"
	"errors"
	"flag"
	"fmt"
	"strings"

	"github.com/louisphamdev/intact/internal/store"
)

// runMigrateDB copies every table of a SQLite intact database into a PostgreSQL one.
// Both sides are opened through store.Open first, so they carry the same schema and migrations.
// The target may hold only what Open seeds; it is emptied and filled in one transaction,
// and the row counts of every table must match before the command reports success.
func runMigrateDB(args []string) error {
	fs := flag.NewFlagSet("migrate-db", flag.ContinueOnError)
	from := fs.String("from", "", "SQLite database file to copy (work on a copy of a stopped instance's file)")
	to := fs.String("to", "", "target postgres:// DSN; the password comes from PGPASSWORD")
	force := fs.Bool("force", false, "replace a target that already holds accounts or usage")
	if err := fs.Parse(args); err != nil {
		return err
	}
	if *from == "" || store.IsPostgresDSN(*from) || !store.IsPostgresDSN(*to) {
		return errors.New("usage: intact migrate-db -from <sqlite file> -to postgres://user@host:5432/db")
	}
	src, err := store.Open(*from)
	if err != nil {
		return fmt.Errorf("open source: %w", err)
	}
	defer src.Close()
	dst, err := store.Open(*to)
	if err != nil {
		return fmt.Errorf("open target: %w", err)
	}
	defer dst.Close()

	tables, err := stringList(src.DB, `SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name`)
	if err != nil {
		return fmt.Errorf("list source tables: %w", err)
	}
	if !*force {
		for _, t := range []string{"connections", "api_keys", "usage_daily"} {
			var n int64
			if err := dst.DB.QueryRow(`SELECT COUNT(*) FROM ` + t).Scan(&n); err != nil {
				return fmt.Errorf("check target %s: %w", t, err)
			}
			if n > 0 {
				return fmt.Errorf("target table %s already has %d rows; use -force to replace it", t, n)
			}
		}
	}
	tx, err := dst.DB.Begin()
	if err != nil {
		return err
	}
	defer tx.Rollback()
	counts := map[string]int64{}
	var copied []string
	for _, t := range tables {
		var present bool
		if err := tx.QueryRow(`SELECT to_regclass(?) IS NOT NULL`, t).Scan(&present); err != nil {
			return fmt.Errorf("look up target %s: %w", t, err)
		}
		if !present { // a table an older version made and the current schema no longer has
			var n int64
			if err := src.DB.QueryRow(`SELECT COUNT(*) FROM ` + t).Scan(&n); err != nil {
				return err
			}
			if n > 0 && !*force {
				return fmt.Errorf("source table %s has %d rows and no target table; use -force to leave it behind", t, n)
			}
			fmt.Printf("%-28s skipped: not in the current schema (%d rows)\n", t, n)
			continue
		}
		copied = append(copied, t)
		cols, err := stringList(src.DB, `SELECT name FROM pragma_table_info('`+t+`') ORDER BY cid`)
		if err != nil {
			return fmt.Errorf("columns of %s: %w", t, err)
		}
		if _, err := tx.Exec(`DELETE FROM ` + t); err != nil {
			return fmt.Errorf("empty target %s (missing in PostgreSQL schema?): %w", t, err)
		}
		n, err := copyTable(src.DB, tx, t, cols)
		if err != nil {
			return err
		}
		counts[t] = n
		if contains(cols, "id") {
			var identity bool
			if err := tx.QueryRow(`SELECT pg_get_serial_sequence('` + t + `', 'id') IS NOT NULL`).Scan(&identity); err != nil {
				return fmt.Errorf("identity of %s: %w", t, err)
			}
			if identity {
				if _, err := tx.Exec(`SELECT setval(pg_get_serial_sequence('` + t + `', 'id'), COALESCE(MAX(id), 0) + 1, false) FROM ` + t); err != nil {
					return fmt.Errorf("reset id sequence of %s: %w", t, err)
				}
			}
		}
	}
	for _, t := range copied {
		var n int64
		if err := tx.QueryRow(`SELECT COUNT(*) FROM ` + t).Scan(&n); err != nil {
			return err
		}
		if n != counts[t] {
			return fmt.Errorf("table %s: copied %d rows, target counts %d", t, counts[t], n)
		}
		fmt.Printf("%-28s %8d rows\n", t, n)
	}
	if err := tx.Commit(); err != nil {
		return fmt.Errorf("commit: %w", err)
	}
	fmt.Printf("migrate-db complete: %d tables\n", len(copied))
	return nil
}

func copyTable(src *sql.DB, tx *sql.Tx, table string, cols []string) (int64, error) {
	list := strings.Join(cols, ", ")
	rows, err := src.Query(`SELECT ` + list + ` FROM ` + table)
	if err != nil {
		return 0, fmt.Errorf("read %s: %w", table, err)
	}
	defer rows.Close()
	ins, err := tx.Prepare(`INSERT INTO ` + table + ` (` + list + `) VALUES (` +
		strings.TrimSuffix(strings.Repeat("?, ", len(cols)), ", ") + `)`)
	if err != nil {
		return 0, fmt.Errorf("prepare insert into %s: %w", table, err)
	}
	defer ins.Close()
	vals := make([]any, len(cols))
	ptrs := make([]any, len(cols))
	for i := range vals {
		ptrs[i] = &vals[i]
	}
	var n int64
	for rows.Next() {
		if err := rows.Scan(ptrs...); err != nil {
			return n, fmt.Errorf("scan %s: %w", table, err)
		}
		for i, v := range vals {
			if b, ok := v.([]byte); ok { // SQLite returns TEXT as bytes through any
				vals[i] = string(b)
			}
		}
		if _, err := ins.Exec(vals...); err != nil {
			return n, fmt.Errorf("insert into %s, row %d: %w", table, n+1, err)
		}
		n++
	}
	return n, rows.Err()
}

func stringList(db *sql.DB, q string) ([]string, error) {
	rows, err := db.Query(q)
	if err != nil {
		return nil, err
	}
	defer rows.Close()
	var out []string
	for rows.Next() {
		var s string
		if err := rows.Scan(&s); err != nil {
			return nil, err
		}
		out = append(out, s)
	}
	return out, rows.Err()
}

func contains(list []string, s string) bool {
	for _, x := range list {
		if x == s {
			return true
		}
	}
	return false
}
