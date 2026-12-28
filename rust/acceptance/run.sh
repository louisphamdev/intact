#!/bin/bash
# Runs the Go tests of internal/httpapi against the Rust server.
#
#   rust/acceptance/run.sh <intact binary> [regexp of test names]
#
# An overlay makes the Go constructor of the server return a proxy to the binary, on the database of the test, so no Go
# source changes. A test that calls Go functions of the server directly still runs Go code: the report counts only the
# tests whose requests reached the binary. The tests of go-only.txt do not run. Results: $OUT (default: a new directory), events.json and tests.txt.
set -euo pipefail
root=$(cd "$(dirname "$0")/../.." && pwd)
bin=$(realpath "$1")
filter=${2:-.}
out=${OUT:-$(mktemp -d)}
work=$(mktemp -d)
mkdir -p "$out"
out=$(realpath "$out")
cleanup() {
    # A server that ended already is no failure.
    [ ! -f "$work/pids" ] || xargs -r kill -9 <"$work/pids" 2>/dev/null || true
    rm -rf "$work"
}
trap cleanup EXIT

# Fixed names, so that Go's build cache works from run to run.
gen=${TMPDIR:-/tmp}/intact-acceptance-$(id -u)
mkdir -p "$gen"
sed 's|return a, a.guardRequest(collapseV1(mux))|return a, viaRust(s, baseOverride, authCfg)|' "$root/internal/httpapi/server.go" >"$gen/server.go"
grep -q viaRust "$gen/server.go" || { echo "newServer changed: repair run.sh" >&2; exit 1; }
# A session key travels in an environment variable, so a generated one is text.
sed 's|sessionKey = randomBytes(32)|sessionKey = []byte(hex.EncodeToString(randomBytes(32)))|' "$root/internal/auth/config.go" >"$gen/config.go"
cat >>"$gen/config.go" <<'GO'

func (c *Config) TestParts() (key []byte, ttl int64) { return c.sessionKey, c.ttlSeconds }
GO
cat "$root/internal/store/testredirect.go" >"$gen/testredirect.go"
cat >>"$gen/testredirect.go" <<'GO'

// TestPath is what another process opens to reach the same database.
func (s *Store) TestPath() string {
	var seq int
	var name, file string
	_ = s.DB.QueryRow("PRAGMA database_list").Scan(&seq, &name, &file)
	return file
}
GO
tags=rustbin
redirect=testredirect.go
if [ -n "${INTACT_TEST_PG_DSN:-}" ]; then
    tags=rustbin,pgtest
    redirect=testredirect_pg.go
    cat "$root/internal/store/testredirect_pg.go" >"$gen/testredirect.go"
    cat >>"$gen/testredirect.go" <<'GO'

// TestPath is what another process opens to reach the same schema.
func (s *Store) TestPath() string {
	var schema string
	_ = s.DB.QueryRow("SHOW search_path").Scan(&schema)
	base, sep := os.Getenv("INTACT_TEST_PG_DSN"), "?"
	if strings.Contains(base, "?") {
		sep = "&"
	}
	return base + sep + "search_path=" + schema
}
GO
fi
cat >"$gen/overlay.json" <<JSON
{"Replace": {
  "$root/internal/httpapi/server.go": "$gen/server.go",
  "$root/internal/httpapi/rustbin.go": "$root/rust/acceptance/rustbin.go",
  "$root/internal/auth/config.go": "$gen/config.go",
  "$root/internal/store/$redirect": "$gen/testredirect.go"
}}
JSON

cd "$root"
go test -c -o "$work/tests" -tags "$tags" -overlay "$gen/overlay.json" ./internal/httpapi
cd internal/httpapi
skip='^Test[^ ]+'
[ -z "${INTACT_TEST_PG_DSN:-}" ] || skip='^(postgres )?Test[^ ]+'
grep -oE "$skip" "$root/rust/acceptance/go-only.txt" | sed 's/^postgres //' | sort >"$work/skip" || true
"$work/tests" -test.list "$filter" | grep '^Test' | sort | comm -23 - "$work/skip" >"$work/left"
: >"$out/events.json"
# A test that panics ends the whole run, so the tests that it left out get a run of their own.
while [ -s "$work/left" ]; do
    INTACT_RUST_BIN=$bin INTACT_RUST_PIDS=$work/pids go tool test2json -t "$work/tests" -test.v=test2json \
        -test.timeout "${TIMEOUT:-20m}" -test.run "^($(paste -sd'|' "$work/left"))\$" >>"$out/events.json" || true
    python3 "$root/rust/acceptance/report.py" --ended "$out" | sort >"$work/ended"
    comm -23 "$work/left" "$work/ended" >"$work/next"
    cmp -s "$work/left" "$work/next" && break
    mv "$work/next" "$work/left"
done
python3 "$root/rust/acceptance/report.py" "$out"
