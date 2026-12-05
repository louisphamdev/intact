//go:build !pgtest

package store

// testRedirect is the identity outside `go test -tags pgtest` (see testredirect_pg.go).
func testRedirect(path string) string { return path }
