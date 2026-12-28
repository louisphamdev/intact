//go:build parity || parity_parts

package provider

// ParityHTTPURL opens httpURL to cmd/parity.
func ParityHTTPURL(s string) bool { return httpURL(s) }
