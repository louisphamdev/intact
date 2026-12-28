//! GitHub Copilot: the token exchange, and the one request rule that a filter cannot express.

use std::collections::HashMap;
use std::sync::LazyLock;

use regex::Regex;

use super::Api;
use super::catalog::body_model;
use super::ctx::Ctx;
use intact_core::gojson::{self, text};
use intact_core::net::Call;
use intact_core::util::Mutex;
use intact_parts::provider::{self, Provider};

/// The Copilot token of each connection until it is close to expiry, so the exchange runs about once every half
/// hour, not per request.
#[derive(Default)]
pub struct CopilotCache(Mutex<HashMap<String, (String, i64)>>);

const TOKEN_URL: &str = "https://api.github.com/copilot_internal/v2/token";

impl Api {
    /// The bearer to send for a provider whose stored credential must be exchanged first, or the credential
    /// itself when it needs none.
    pub async fn exchanged(&self, ctx: &Ctx, p: &Provider, connection: &str, secret: String) -> Result<String, String> {
        if p.exchange != "copilot" {
            return Ok(secret);
        }
        let cached = self.copilot.0.lock().get(connection).cloned();
        if let Some((token, expires)) = cached
            && expires - jiff::Timestamp::now().as_second() > 5 * 60
        {
            return Ok(token);
        }
        // A test run names a fake exchange.
        let url = self.base_override.get("copilot-token").map_or(TOKEN_URL, String::as_str);
        let call = Call::get(url)
            .header("Authorization", &format!("token {secret}"))
            .header("User-Agent", &format!("GitHubCopilotChat/{}", provider::COPILOT_CHAT_VERSION))
            .header("Editor-Version", &format!("vscode/{}", provider::COPILOT_VSCODE_VERSION))
            .header("Editor-Plugin-Version", &format!("copilot-chat/{}", provider::COPILOT_CHAT_VERSION))
            .header("X-Github-Api-Version", provider::COPILOT_API_VERSION)
            .header("Accept", "application/json")
            .attempts(2);
        let (status, body) = ctx
            .run(async {
                let mut answer = call.send().await?;
                Ok((answer.status, answer.read_some(64 << 10).await.0))
            })
            .await?;
        if status != 200 {
            return Err(format!("copilot token exchange: status {status}"));
        }
        let answer = gojson::parse(&body).unwrap_or_default();
        let token = text(&answer["token"]).to_owned();
        if token.is_empty() {
            return Err("copilot token exchange: no token in answer".into());
        }
        self.copilot.0.lock().insert(connection.to_owned(), (token.clone(), answer["expires_at"].as_i64().unwrap_or(0)));
        Ok(token)
    }

    /// Forgets the exchanged token of a connection after the upstream refused it.
    pub fn drop_exchanged(&self, connection: &str) {
        self.copilot.0.lock().remove(connection);
    }
}

/// Copilot takes max_completion_tokens for these models and rejects max_tokens. `None` when nothing changes.
pub fn adjust_for_provider(p: &Provider, body: &[u8]) -> Option<Vec<u8>> {
    static LIMITED: LazyLock<Regex> = LazyLock::new(|| Regex::new("(?i)gpt-5|o[134]-").expect("a constant"));
    if p.exchange != "copilot" || !LIMITED.is_match(&body_model(body).unwrap_or_default()) {
        return None;
    }
    let value = gojson::top_level_value(body, "max_tokens")?;
    if gojson::top_level_value(body, "max_completion_tokens").is_some() {
        return None;
    }
    let name = br#""max_tokens""#;
    let at = body[..value.start].windows(name.len()).rposition(|w| w == name)?;
    Some(gojson::splice(body, at..at + name.len(), br#""max_completion_tokens""#))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_model_takes_its_own_name_for_the_limit() {
        let copilot = Provider { exchange: "copilot".into(), ..Default::default() };
        let adjusted = |p: &Provider, body: &str| adjust_for_provider(p, body.as_bytes()).map(|b| String::from_utf8(b).unwrap());
        assert_eq!(
            adjusted(&copilot, r#"{"model":"gpt-5","x":"\"max_tokens\"", "max_tokens" : 5}"#).as_deref(),
            Some(r#"{"model":"gpt-5","x":"\"max_tokens\"", "max_completion_tokens" : 5}"#)
        );
        for body in [
            r#"{"model":"gpt-4o","max_tokens":5}"#,
            r#"{"model":"o3-mini","max_tokens":5,"max_completion_tokens":6}"#,
            r#"{"model":"gpt-5","messages":[{"max_tokens":5}]}"#,
        ] {
            assert_eq!(adjusted(&copilot, body), None);
        }
        assert_eq!(adjusted(&Provider::default(), r#"{"model":"gpt-5","max_tokens":5}"#), None);
    }
}
