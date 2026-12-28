use intact_core::util::{Mutex, random_bytes, random_hex};

use super::session::{same, sign, sign_session, valid_session};
use super::totp::{base32_encode, match_step_at, totp_at, validate_secret};

/// The single operator's credentials. It is built from the environment so no secret is compiled in or committed.
/// The person logs in with a TOTP code alone; a machine uses the bearer token.
pub struct Config {
    /// Base32.
    pub totp_secret: String,
    pub api_token: String,
    session_key: Vec<u8>,
    ttl_seconds: i64,
    /// The newest TOTP step that was accepted.
    last_step: Mutex<i64>,
}

fn now_unix() -> i64 {
    jiff::Timestamp::now().as_second()
}

fn key_or_random(key: Vec<u8>) -> Vec<u8> {
    if key.is_empty() { random_bytes::<32>().to_vec() } else { key }
}

impl Config {
    /// A Config from explicit values, for callers that hold them. An empty key is replaced by a random one.
    pub fn new(totp_secret: &str, api_token: &str, session_key: &[u8], ttl_seconds: i64) -> Self {
        Self {
            totp_secret: totp_secret.to_owned(),
            api_token: api_token.to_owned(),
            session_key: key_or_random(session_key.to_vec()),
            ttl_seconds,
            last_step: Mutex::new(0),
        }
    }

    /// Verifies a TOTP code, the only browser login factor. A code is single use: its step must be newer than the
    /// last accepted one, so a code read over a shoulder cannot open a second session inside its window.
    pub fn check_code(&self, code: &str) -> bool {
        self.check_code_at(code, now_unix())
    }

    /// `check_code` at a given Unix time.
    pub fn check_code_at(&self, code: &str, now: i64) -> bool {
        let Some(step) = match_step_at(&self.totp_secret, code, now) else { return false };
        let mut last = self.last_step.lock();
        if step <= *last {
            return false;
        }
        *last = step;
        true
    }

    /// Verifies an "Authorization: Bearer <token>" header for machines.
    pub fn check_api_token(&self, header: &str) -> bool {
        header.strip_prefix("Bearer ").is_some_and(|got| !got.is_empty() && same(got, &self.api_token))
    }

    /// A signed cookie value valid for the configured TTL.
    pub fn issue_session(&self) -> String {
        self.issue_session_at(now_unix())
    }

    pub fn issue_session_at(&self, now: i64) -> String {
        sign_session(&self.session_key, now.wrapping_add(self.ttl_seconds))
    }

    /// Whether a cookie value is authentic and unexpired.
    pub fn valid_session(&self, token: &str) -> bool {
        self.valid_session_at(token, now_unix())
    }

    pub fn valid_session_at(&self, token: &str, now: i64) -> bool {
        valid_session(&self.session_key, token, now)
    }

    /// The session lifetime, for the cookie Max-Age.
    pub fn ttl_seconds(&self) -> i64 {
        self.ttl_seconds
    }

    /// A value for the device cookie: a random id and an HMAC over it. It grants no access. The login guard reads
    /// it to charge a wrong code to this browser's own budget instead of the public one.
    pub fn issue_device(&self) -> String {
        let id = random_hex::<16>();
        let signature = sign(&self.session_key, &id);
        format!("{id}.{signature}")
    }

    /// The id inside a device cookie. `None` when the value carries no authentic signature, so a forged cookie
    /// names no device.
    pub fn device_id(&self, value: &str) -> Option<String> {
        let (id, signature) = value.split_once('.')?;
        (!id.is_empty() && same(signature, &sign(&self.session_key, id))).then(|| id.to_owned())
    }
}

fn env(name: &str) -> String {
    std::env::var_os(name).map(|v| v.to_string_lossy().into_owned()).unwrap_or_default()
}

/// A Config from environment variables. `None` when INTACT_TOTP_SECRET is unset, which leaves the server open
/// (loopback use). A secret that does not decode is an error: it would refuse every code, so the caller must stop
/// instead of starting a dead gate. A missing session key is generated, so a restart invalidates old cookies.
pub fn from_env() -> Result<Option<Config>, String> {
    let secret = env("INTACT_TOTP_SECRET");
    if secret.is_empty() {
        return Ok(None);
    }
    from_secret(&secret).map(Some)
}

/// A Config for a TOTP secret; the other values come from the environment as in `from_env`.
pub fn from_secret(secret: &str) -> Result<Config, String> {
    validate_secret(secret).map_err(|e| format!("INTACT_TOTP_SECRET: {e}"))?;
    let ttl = env("INTACT_SESSION_TTL").parse::<i64>().ok().filter(|v| *v > 0).unwrap_or(12 * 3600);
    let key = std::env::var_os("INTACT_SESSION_KEY").map(|v| v.into_encoded_bytes()).unwrap_or_default();
    Ok(Config::new(secret, &env("INTACT_API_TOKEN"), &key, ttl))
}

/// A new base32 TOTP secret for enrollment.
pub fn generate_totp_secret() -> String {
    base32_encode(&random_bytes::<20>())
}

/// The current code for a secret, for enrollment checks. "" for a secret that does not decode.
pub fn totp_now(secret: &str) -> String {
    totp_code_at(secret, now_unix())
}

/// `totp_now` at a given Unix time.
pub fn totp_code_at(secret: &str, unix: i64) -> String {
    totp_at(secret, unix).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: &str = "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ";

    fn config() -> Config {
        Config::new(SECRET, "machine-token-abc", b"k", 3600)
    }

    #[test]
    fn a_code_opens_one_session_and_no_older_one_follows() {
        let c = config();
        assert!(c.check_code_at(&totp_code_at(SECRET, 1030), 1000), "the code of the next window");
        assert!(!c.check_code_at(&totp_code_at(SECRET, 1030), 1000), "the same code twice");
        assert!(!c.check_code_at(&totp_code_at(SECRET, 1000), 1000), "a code of an older step");
        assert!(c.check_code_at(&totp_code_at(SECRET, 1060), 1060));
    }

    #[test]
    fn only_authentic_values_pass() {
        let c = config();
        assert!(c.check_api_token("Bearer machine-token-abc"));
        for bad in ["Bearer nope", "machine-token-abc", "", "Bearer "] {
            assert!(!c.check_api_token(bad), "{bad}");
        }
        assert!(!Config::new(SECRET, "", b"k", 1).check_api_token("Bearer "));
        assert!(c.valid_session(&c.issue_session()));
        let value = c.issue_device();
        let id = c.device_id(&value).unwrap();
        assert_ne!(c.device_id(&c.issue_device()), Some(id.clone()));
        for bad in ["", "no-dot", &id, &format!("{id}."), &format!("{id}.00"), &format!("{value}x"), &format!("x{value}")] {
            assert_eq!(c.device_id(bad), None, "{bad}");
        }
        assert_eq!(Config::new(SECRET, "", b"another-key", 1).device_id(&value), None);
        assert_eq!(generate_totp_secret().len(), 32);
    }
}
