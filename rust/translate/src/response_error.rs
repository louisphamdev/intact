//! Upstream errors in the caller's shape.

use std::sync::LazyLock;

use intact_core::gojson::{self, text};
use regex::Regex;
use serde_json::{Value, json};

use crate::common::{ANTHROPIC, RESPONSES, decode};

/// Names the Messages error type for an upstream type and an HTTP status. The status decides when the type is not
/// one that Anthropic knows.
pub fn anthropic_error_type(status: u16, typ: &str) -> &'static str {
    match typ {
        "invalid_request_error" => "invalid_request_error",
        "authentication_error" | "invalid_api_key" => "authentication_error",
        "permission_error" => "permission_error",
        "not_found_error" => "not_found_error",
        "request_too_large" => "request_too_large",
        "rate_limit_error" | "rate_limit_exceeded" | "requests" | "tokens" => "rate_limit_error",
        "api_error" | "server_error" => "api_error",
        "timeout_error" => "timeout_error",
        "overloaded_error" => "overloaded_error",
        "billing_error" | "insufficient_quota" => "billing_error",
        _ => match status {
            401 => "authentication_error",
            402 => "billing_error",
            403 => "permission_error",
            404 => "not_found_error",
            413 => "request_too_large",
            429 => "rate_limit_error",
            504 => "timeout_error",
            529 | 503 => "overloaded_error",
            400..500 => "invalid_request_error",
            _ => "api_error",
        },
    }
}

/// Converts an upstream error body to the caller's shape. A body that is not a known error is the message itself.
pub fn error(status: u16, body: &[u8], to: &str) -> Vec<u8> {
    let parsed = decode(body).unwrap_or_default();
    let err = &parsed["error"];
    let message = match err {
        Value::Object(_) => text(&err["message"]),
        Value::String(message) => message,
        // vLLM and Mistral put the message at the top level.
        Value::Null => text(&parsed["message"]),
        _ => "",
    };
    let msg = match err {
        Value::String(message) => message.clone(),
        _ if message.is_empty() => String::from_utf8_lossy(body).into_owned(),
        _ => message.to_owned(),
    };
    let (typ, mut code) = (text(&err["type"]), text(&err["code"]));
    let overflow = is_context_overflow(status, &format!("{msg} {code}"));
    if to == ANTHROPIC {
        let (typ, msg) = if overflow { ("invalid_request_error", prompt_too_long(&msg)) } else { (anthropic_error_type(status, typ), msg) };
        return gojson::marshal(&json!({"type": "error", "error": {"type": typ, "message": msg}}));
    }
    // A code that only repeats the type (DeepSeek) names nothing. An upstream's own code is kept.
    if overflow && to == RESPONSES && (code.is_empty() || code == typ) {
        code = "context_length_exceeded";
    }
    let typ = match typ {
        "" if status >= 500 => "server_error",
        "" => "invalid_request_error",
        _ => typ,
    };
    let code = Some(code).filter(|code| !code.is_empty());
    gojson::marshal(&json!({"error": {"message": msg, "type": typ, "param": null, "code": code}}))
}

macro_rules! regex {
    ($name:ident, $text:literal) => {
        static $name: LazyLock<Regex> = LazyLock::new(|| Regex::new($text).expect("a valid expression"));
    };
}

// The wordings of an overflow. A 429 about tokens per minute is a rate limit and never gets here.
regex!(
    CONTEXT_OVERFLOW,
    "(?i)maximum context length|context[_ ]length[_ ]exceeded|prompt is too long|exceeds? the (?:model'?s? )?context window|\
     exceeded model token limit|exceeds the maximum number of tokens allowed"
);
// A quoted span that opens after a separator, where an upstream echoes the caller's own words. The apostrophe in
// "model's" opens none.
regex!(QUOTED, r#"(?:^|[\t\n\f\r :=(\[{,])(?:'[^']*'|"[^"]*")"#);
// An upstream error that a proxy (LiteLLM) wrote inside its own message. The message in it, at any key position, is
// the upstream's wording, and is read again without its quoted spans.
regex!(
    NESTED_ERROR,
    r#"['"]error['"][\t\n\f\r ]*:[\t\n\f\r ]*\{[^{}]*?['"]message['"][\t\n\f\r ]*:[\t\n\f\r ]*(?:"((?:[^"\\]|\\.)*)"|'((?:[^'\\]|\\.)*)')"#
);
regex!(
    OVERFLOW_MAX,
    "(?i)(?:maximum context length|context window|token limit|maximum number of tokens allowed)[^0-9]{0,20}?([0-9][0-9,]*)"
);
regex!(
    OVERFLOW_ASKED,
    "(?i)(?:requested|resulted in|input token count|prompt (?:is|has|contains)|input (?:is|has))[^0-9]{0,12}?([0-9][0-9,]*)"
);
// The prompt's own size, where "requested" also counts the budget of the answer.
regex!(
    OVERFLOW_PROMPT,
    "(?i)messages resulted in[^0-9]{0,12}?([0-9][0-9,]*)|([0-9][0-9,]*) (?:tokens )?in (?:the|your) (?:messages|prompt)"
);

fn is_context_overflow(status: u16, text: &str) -> bool {
    if status != 400 {
        return false;
    }
    let mut scan = QUOTED.replace_all(text, " ").into_owned();
    for nested in NESTED_ERROR.captures_iter(text) {
        scan.push(' ');
        scan.push_str(&QUOTED.replace_all(either(&nested), " "));
    }
    CONTEXT_OVERFLOW.is_match(&scan)
}

/// The one of two alternative groups that matched.
fn either<'a>(found: &regex::Captures<'a>) -> &'a str {
    found.get(1).or(found.get(2)).map_or("", |group| group.as_str())
}

/// Words an overflow as Anthropic does. Claude Code compacts on "prompt is too long: N tokens > M maximum", so the
/// numbers lead when the upstream names them.
fn prompt_too_long(msg: &str) -> String {
    if msg.to_lowercase().starts_with("prompt is too long") {
        return msg.to_owned();
    }
    let number = |re: &Regex| re.captures(msg).map(|found| either(&found).replace(',', ""));
    let (max, mut asked) = (number(&OVERFLOW_MAX), number(&OVERFLOW_ASKED));
    // The size of the prompt replaces the total only when it alone is over the maximum.
    let count = |number: &String| number.parse::<i64>().unwrap_or(-1);
    if let (Some(max), Some(prompt)) = (&max, number(&OVERFLOW_PROMPT))
        && count(&prompt) > count(max)
    {
        asked = Some(prompt);
    }
    match (max, asked) {
        (Some(max), Some(asked)) => format!("prompt is too long: {asked} tokens > {max} maximum ({msg})"),
        _ => format!("prompt is too long: {msg}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::OPENAI;

    const MAX: &str = "This model's maximum context length is";

    fn converted(status: u16, body: &Value, to: &str) -> Value {
        gojson::parse(&error(status, &gojson::marshal(body), to)).unwrap()["error"].clone()
    }

    #[test]
    fn an_overflow_is_worded_for_each_client() {
        let nested = format!("{MAX} 8192 tokens. However, you requested 9000 tokens (8000 in the messages, 1000 in the completion).");
        for (message, want) in [
            (
                format!("{MAX} 131072 tokens. However, you requested 140000 tokens (132000 in the messages, 8000 in the completion)."),
                "132000 tokens > 131072 maximum",
            ),
            // The size of the prompt leads only when it is over the maximum. Here the budget of the answer is too much.
            (
                format!("{MAX} 65536 tokens. However, you requested 70543 tokens (62351 in the messages, 8192 in the completion)."),
                "70543 tokens > 65536 maximum",
            ),
            (
                format!("{MAX} 128000 tokens. However, your messages resulted in 130512 tokens (including 1024 in the functions)."),
                "130512 tokens > 128000 maximum",
            ),
            (format!("{MAX} 131,072 tokens. However, you requested 140,000 tokens."), "140000 tokens > 131072 maximum"),
            (
                "Invalid request: Your request exceeded model token limit: 262144 (requested: 300000)".into(),
                "300000 tokens > 262144 maximum",
            ),
            (
                "The input token count (1200000) exceeds the maximum number of tokens allowed (1048576).".into(),
                "1200000 tokens > 1048576 maximum",
            ),
            ("prompt is too long: 205000 tokens > 200000 maximum".into(), "205000 tokens > 200000 maximum"),
            ("Your input exceeds the context window of this model.".into(), "Your input exceeds the context window of this model."),
            // A proxy (LiteLLM) writes the upstream's error inside its own message, with the keys in any order.
            (
                format!("OpenAIException - {{'error': {{'message': \"{nested}\", 'type': 'invalid_request_error'}}}}"),
                "9000 tokens > 8192 maximum",
            ),
            (format!("AzureException - {{'error': {{'code': 'x', 'message': \"{nested}\"}}}}"), "9000 tokens > 8192 maximum"),
            ("OpenAIException - {'error': {'message': 'Your input exceeds the context window of this model.'}}".into(), "OpenAIException"),
            (
                r#"AnthropicException - {"error":{"type":"x","message":"prompt is too long: 210000 tokens > 200000 maximum"}}"#.into(),
                "AnthropicException",
            ),
        ] {
            let body = json!({"error": {"message": message, "type": "invalid_request_error"}});
            let anthropic = converted(400, &body, ANTHROPIC);
            assert_eq!(anthropic["type"], "invalid_request_error");
            assert!(text(&anthropic["message"]).starts_with(&format!("prompt is too long: {want}")), "{anthropic}");
            assert_eq!(
                converted(400, &body, RESPONSES),
                json!({"message": message, "type": "invalid_request_error", "param": null, "code": "context_length_exceeded"})
            );
            assert_eq!(converted(400, &body, OPENAI)["code"], Value::Null);
        }
    }

    #[test]
    fn a_rate_limit_or_an_echo_of_the_caller_is_no_overflow() {
        for (status, message) in [
            (429, format!("Rate limit reached: limit 30000, requested 140000. {MAX} 131072 tokens.")),
            (500, "maximum context length exceeded while batching".into()),
            (400, "max_tokens is too large: 9000000. This model supports at most 64000 completion tokens.".into()),
            (400, "Invalid value for 'tool_choice': 'what is the maximum context length of this model?' is not a tool.".into()),
            (400, r#"Unknown tool "prompt is too long" in tool_choice."#.into()),
            (400, r##"Invalid value for 'messages[2]': '{"q": "it's", "message": "# check maximum context length"}'"##.into()),
            (
                400,
                r#"OpenAIException - {'error': {'message': "Invalid value: 'what is the maximum context length?' is not a tool."}}"#.into(),
            ),
        ] {
            let body = json!({"error": {"message": message, "type": "x"}});
            assert_eq!(converted(status, &body, ANTHROPIC)["message"], message);
            assert_eq!(converted(status, &body, RESPONSES)["code"], Value::Null, "{message}");
        }
        let own = json!({"error": {"message": "It exceeds the context window.", "type": "x", "code": "string_above_max_length"}});
        assert_eq!(converted(400, &own, RESPONSES)["code"], "string_above_max_length");
    }

    #[test]
    fn any_body_becomes_an_error() {
        for (status, body, typ, message) in [
            (429, r#"{"error":{"type":"requests","message":"slow"}}"#, "rate_limit_error", "slow"),
            (404, r#"{"error":"gone"}"#, "not_found_error", "gone"),
            (529, "oops", "overloaded_error", "oops"),
            (400, r#"{"object":"error","message":"top"}"#, "invalid_request_error", "top"),
            (500, r#"{"error":{}}"#, "api_error", r#"{"error":{}}"#),
        ] {
            let got = String::from_utf8(error(status, body.as_bytes(), ANTHROPIC)).unwrap();
            assert_eq!(got, gojson::marshal_string(&json!({"type": "error", "error": {"type": typ, "message": message}})));
        }
        assert_eq!(
            error(502, b"\xff", OPENAI),
            "{\"error\":{\"code\":null,\"message\":\"\u{fffd}\",\"param\":null,\"type\":\"server_error\"}}".as_bytes()
        );
    }
}
