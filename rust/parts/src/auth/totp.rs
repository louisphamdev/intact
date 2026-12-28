use aws_lc_rs::hmac;

use super::session::same;

/// Seconds per TOTP window (RFC 6238 default).
pub(super) const TOTP_STEP: i64 = 30;

const ALPHABET: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";

pub(super) fn base32_encode(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len().div_ceil(5) * 8);
    for chunk in data.chunks(5) {
        let mut block = [0u8; 8];
        block[3..3 + chunk.len()].copy_from_slice(chunk);
        let bits = u64::from_be_bytes(block);
        let used = (chunk.len() * 8).div_ceil(5);
        for i in 0..8 {
            out.push(if i < used { ALPHABET[(bits >> (35 - 5 * i) & 31) as usize] as char } else { '=' });
        }
    }
    out
}

/// Base32 without padding, as Go decodes it: a last group of 1, 3 or 6 characters gives no byte and no error.
fn base32_decode(text: &str) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(text.len() * 5 / 8);
    let (mut bits, mut count) = (0u64, 0);
    for (at, c) in text.bytes().enumerate() {
        let value = ALPHABET.iter().position(|&a| a == c).ok_or_else(|| format!("illegal base32 data at input byte {at}"))?;
        bits = bits << 5 | value as u64;
        count += 1;
        if count == 8 {
            out.extend_from_slice(&bits.to_be_bytes()[3..]);
            (bits, count) = (0, 0);
        }
    }
    let bytes = match count {
        7 => 4,
        5 => 3,
        4 => 2,
        2 => 1,
        _ => 0,
    };
    if bytes > 0 {
        out.extend_from_slice(&(bits << (40 - 5 * count)).to_be_bytes()[3..3 + bytes]);
    }
    Ok(out)
}

/// An authenticator app shows the secret in groups and without padding, so spaces and missing "=" must both be
/// accepted.
fn decode_secret(secret: &str) -> Result<Vec<u8>, String> {
    // Go maps each character by itself: a character with a longer upper case stays.
    let upper = |c: char| {
        let mut all = c.to_uppercase();
        if all.len() == 1 { all.next().unwrap_or(c) } else { c }
    };
    let text: String = secret.chars().filter(|c| !c.is_whitespace()).map(upper).collect();
    base32_decode(text.trim_end_matches('='))
}

/// Whether a secret can be used. Call it at startup: a secret that does not decode refuses every code, and the
/// operator must learn that when the process starts, not at the first sign-in.
pub fn validate_secret(secret: &str) -> Result<(), String> {
    match decode_secret(secret) {
        Err(err) => Err(format!("decode base32: {err}")),
        Ok(key) if key.is_empty() => Err("the secret is empty".to_owned()),
        Ok(_) => Ok(()),
    }
}

/// The 6-digit TOTP for a base32 secret at a Unix time.
pub(super) fn totp_at(secret: &str, unix: i64) -> Result<String, String> {
    Ok(code_at(&decode_secret(secret).map_err(|e| format!("decode secret: {e}"))?, unix))
}

fn code_at(key: &[u8], unix: i64) -> String {
    let counter = (unix / TOTP_STEP) as u64;
    let tag = hmac::sign(&hmac::Key::new(hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY, key), &counter.to_be_bytes());
    let sum = tag.as_ref();
    let offset = usize::from(sum[sum.len() - 1] & 0x0f);
    let word = u32::from_be_bytes([sum[offset], sum[offset + 1], sum[offset + 2], sum[offset + 3]]);
    format!("{:06}", (word & 0x7fff_ffff) % 1_000_000)
}

/// The time step of a code that matches the secret within one window either side of now, which absorbs clock skew
/// and a code typed near a boundary. The step lets the caller refuse a code that was already used.
pub(super) fn match_step_at(secret: &str, code: &str, now: i64) -> Option<i64> {
    let code = code.trim();
    let key = decode_secret(secret).ok()?;
    [0, -TOTP_STEP, TOTP_STEP]
        .into_iter()
        .map(|skew| now.wrapping_add(skew))
        .find(|&at| same(&code_at(&key, at), code))
        .map(|at| at / TOTP_STEP)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_of_the_rfc_and_of_each_form_of_a_secret() {
        assert_eq!(totp_at("GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ", 59).unwrap(), "287082");
        let want = totp_at("AEBAGBAFAYDQQCIKBMGA2DQPCA======", 59).unwrap();
        for form in ["AEBAGBAFAYDQQCIKBMGA2DQPCA", "aebagbaf aydqqcik bmga2dqpca"] {
            assert_eq!(totp_at(form, 59).unwrap(), want);
        }
        for bad in ["this is not base32!", "1890", "", "A"] {
            assert!(validate_secret(bad).is_err(), "{bad}");
        }
        assert_eq!(base32_encode(b"12345678901234567890"), "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ");
        assert_eq!(match_step_at("GEZDGNBVGY3TQOJQ", &totp_at("GEZDGNBVGY3TQOJQ", 59).unwrap(), 89), Some(1));
    }
}
