use aws_lc_rs::{constant_time, hmac};
use intact_core::util::hex;

/// A cookie value "<expiryUnix>.<hmac>" that a client cannot forge without the key and cannot extend without
/// breaking the signature.
pub(super) fn sign_session(key: &[u8], expiry_unix: i64) -> String {
    let payload = expiry_unix.to_string();
    let signature = sign(key, &payload);
    format!("{payload}.{signature}")
}

/// Whether the token carries a valid signature and has not expired.
pub(super) fn valid_session(key: &[u8], token: &str, now: i64) -> bool {
    let Some((payload, signature)) = token.split_once('.') else { return false };
    same(signature, &sign(key, payload)) && payload.parse::<i64>().is_ok_and(|expiry| now < expiry)
}

/// Equality in a time that depends on the lengths only.
pub(super) fn same(a: &str, b: &str) -> bool {
    constant_time::verify_slices_are_equal(a.as_bytes(), b.as_bytes()).is_ok()
}

pub(super) fn sign(key: &[u8], payload: &str) -> String {
    hex(hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, key), payload.as_bytes()).as_ref())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_session_holds_until_its_expiry_under_its_key() {
        let token = sign_session(b"server-secret-key", 4600);
        assert!(valid_session(b"server-secret-key", &token, 4599));
        assert!(!valid_session(b"server-secret-key", &token, 4600));
        assert!(!valid_session(b"other-key", &token, 1000));
        let signature = token.split_once('.').unwrap().1;
        assert!(!valid_session(b"server-secret-key", &format!("9999999999.{signature}"), 1000));
        assert!(!valid_session(b"server-secret-key", "garbage", 1000));
    }
}
