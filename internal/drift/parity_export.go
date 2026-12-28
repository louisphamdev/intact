//go:build parity || parity_contract

package drift

import "github.com/louisphamdev/intact/internal/store"

// ParityLegacyPath lets cmd/parity call what the package keeps to itself.
var ParityLegacyPath = legacyPath

// ParityObserver is an observer that works only in Drain.
func ParityObserver(s *store.Store) *Observer { return newObserver(s, false) }
