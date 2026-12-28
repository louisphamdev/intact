use std::time::Duration;

use hyper::Method;
use intact_core::gojson;
use intact_core::net::Call;
use serde_json::{Map, Value};

use crate::query_escape;

/// A new token of a token endpoint.
#[derive(Debug, PartialEq)]
pub struct Refreshed {
    pub access_token: String,
    /// Empty when the provider keeps the old one.
    pub refresh_token: String,
    pub expires_at: jiff::Timestamp,
}

/// Exchanges a refresh token for a new access token. client_secret is sent only when it is not empty (Google needs
/// it; the public PKCE clients do not). json_body must match the encoding the provider's sign-in exchange uses, or
/// the provider answers 400.
pub async fn refresh(
    token_url: &str,
    client_id: &str,
    client_secret: &str,
    refresh_token: &str,
    json_body: bool,
) -> Result<Refreshed, String> {
    // In the order of the names, as both Go encodings write them.
    let mut fields = vec![("client_id", client_id), ("grant_type", "refresh_token"), ("refresh_token", refresh_token)];
    if !client_secret.is_empty() {
        fields.insert(1, ("client_secret", client_secret));
    }
    let (content_type, body) = if json_body {
        let all: Map<String, Value> = fields.iter().map(|(k, v)| ((*k).to_owned(), Value::from(*v))).collect();
        ("application/json", gojson::marshal(&all))
    } else {
        let pairs: Vec<String> = fields.iter().map(|(k, v)| format!("{k}={}", query_escape(v))).collect();
        ("application/x-www-form-urlencoded", pairs.join("&").into_bytes())
    };
    let call = Call::new(Method::POST, token_url)
        .header("Content-Type", content_type)
        .header("Accept", "application/json")
        .body(body)
        .within(Duration::from_secs(30));
    let mut answer = call.send().await?;
    let (body, _) = answer.read_some(1 << 20).await;
    if !answer.ok() {
        return Err(format!("token endpoint returned {}: {}", answer.status, String::from_utf8_lossy(&body)));
    }
    token(&body, jiff::Timestamp::now())
}

/// Reads the answer of a token endpoint.
pub fn token(body: &[u8], now: jiff::Timestamp) -> Result<Refreshed, String> {
    let bad = |why: &str| format!("decode token response: {why}");
    let out = match gojson::parse_exact(body).map_err(|e| bad(&e))? {
        Value::Object(out) => out,
        Value::Null => Map::new(),
        _ => return Err(bad("json: cannot unmarshal into a token")),
    };
    let text = |key: &str| match out.get(key) {
        None | Some(Value::Null) => Ok(String::new()),
        Some(Value::String(s)) => Ok(s.clone()),
        Some(_) => Err(bad(&format!("json: cannot unmarshal the field {key} into a string"))),
    };
    let (access_token, refresh_token) = (text("access_token")?, text("refresh_token")?);
    let ttl = match out.get("expires_in") {
        None | Some(Value::Null) => 0,
        Some(v) => v.as_i64().ok_or_else(|| bad("json: cannot unmarshal the field expires_in into an int64"))?,
    };
    if access_token.is_empty() {
        return Err("token endpoint returned no access_token".to_owned());
    }
    let ttl = if ttl <= 0 { 3600 } else { ttl };
    let expires_at = now.checked_add(jiff::SignedDuration::from_secs(ttl)).unwrap_or(jiff::Timestamp::MAX);
    Ok(Refreshed { access_token, refresh_token, expires_at })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_server::serve;

    #[tokio::test(flavor = "current_thread")]
    async fn the_grant_is_sent_and_the_token_is_read() {
        let server = serve(|_| (200, vec![], r#"{"access_token":"new","refresh_token":"rotated","expires_in":60}"#.into())).await;
        let got = refresh(&server.url, "cid", "c secret~*", "rt-1", false).await.unwrap();
        assert_eq!((got.access_token.as_str(), got.refresh_token.as_str()), ("new", "rotated"));
        assert!((58..=60).contains(&(got.expires_at - jiff::Timestamp::now()).as_secs()));
        let sent = server.requests().remove(0);
        assert_eq!(sent.body, b"client_id=cid&client_secret=c+secret~%2A&grant_type=refresh_token&refresh_token=rt-1");
        refresh(&server.url, "cid", "", "rt", true).await.unwrap();
        assert_eq!(server.requests().remove(0).body, br#"{"client_id":"cid","grant_type":"refresh_token","refresh_token":"rt"}"#);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_refusal_is_an_error_with_its_body() {
        let server = serve(|_| (401, vec![], r#"{"error":"invalid_grant"}"#.into())).await;
        let error = refresh(&server.url, "cid", "", "rt", false).await.unwrap_err();
        assert_eq!(error, r#"token endpoint returned 401: {"error":"invalid_grant"}"#);
    }
}
