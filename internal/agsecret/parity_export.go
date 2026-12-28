//go:build parity || parity_parts

package agsecret

// These open the version rules to cmd/parity.

func ParityNewestPackage(index []byte) string { return newestPackage(index) }

func ParityNewer(a, b string) bool { return newer(a, b) }
