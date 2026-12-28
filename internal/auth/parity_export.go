//go:build parity || parity_parts

package auth

// These open the unexported parts of the package to cmd/parity, with the time and the key as arguments.

func ParityTOTPAt(secret string, unix int64) (string, error) { return totpAt(secret, unix) }

func ParityMatchStep(secret, code string, now int64) (int64, bool) {
	return matchStepAt(secret, code, now)
}

func ParitySign(key []byte, payload string) string { return sign(key, payload) }

func ParitySignSession(key []byte, expiry int64) string { return signSession(key, expiry) }

func ParityValidSession(key []byte, token string, now int64) bool {
	return validSession(key, token, now)
}

func ParityCheckCodeAt(c *Config, code string, now int64) bool { return c.checkCodeAt(code, now) }
