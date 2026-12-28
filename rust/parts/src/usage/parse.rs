use intact_core::gojson;
use serde_json::{Map, Value};

/// The token usage read from one response.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Counts {
    pub model: String,
    pub input_tokens: i64,
    pub output_tokens: i64,
    /// The input tokens read from the provider's cache, a part of input_tokens.
    pub cached_tokens: i64,
    pub found: bool,
}

#[derive(Default)]
struct Usage {
    prompt: i64,
    completion: i64,
    input: i64,
    output: i64,
    // Anthropic reports cached prompt tokens apart from input_tokens. They are still prompt tokens the account
    // paid for, so they count as input.
    cache_read: i64,
    cache_creation: i64,
    /// OpenAI Chat and Responses report the cached part inside the input.
    prompt_cached: i64,
    input_cached: i64,
}

/// `Err` is a value of another type than the field has, which makes Go skip the whole object.
type Read<T> = Result<T, ()>;

fn number(m: &Map<String, Value>, key: &str) -> Read<i64> {
    match m.get(key) {
        None | Some(Value::Null) => Ok(0),
        Some(v) => v.as_i64().ok_or(()),
    }
}

fn text<'a>(m: &'a Map<String, Value>, key: &str) -> Read<&'a str> {
    match m.get(key) {
        None | Some(Value::Null) => Ok(""),
        Some(v) => v.as_str().ok_or(()),
    }
}

fn object<'a>(m: &'a Map<String, Value>, key: &str) -> Read<Option<&'a Map<String, Value>>> {
    match m.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v.as_object().map(Some).ok_or(()),
    }
}

fn cached(m: &Map<String, Value>, key: &str) -> Read<i64> {
    object(m, key)?.map_or(Ok(0), |d| number(d, "cached_tokens"))
}

fn usage(u: &Map<String, Value>) -> Read<Usage> {
    Ok(Usage {
        prompt: number(u, "prompt_tokens")?,
        completion: number(u, "completion_tokens")?,
        input: number(u, "input_tokens")?,
        output: number(u, "output_tokens")?,
        cache_read: number(u, "cache_read_input_tokens")?,
        cache_creation: number(u, "cache_creation_input_tokens")?,
        prompt_cached: cached(u, "prompt_tokens_details")?,
        input_cached: cached(u, "input_tokens_details")?,
    })
}

/// Gemini's vocabulary. Thought tokens are billed as output, and the cached tokens are a part of the prompt.
fn gemini(g: &Map<String, Value>) -> Read<Usage> {
    Ok(Usage {
        prompt: number(g, "promptTokenCount")?,
        completion: number(g, "candidatesTokenCount")?.wrapping_add(number(g, "thoughtsTokenCount")?),
        prompt_cached: number(g, "cachedContentTokenCount")?,
        ..Usage::default()
    })
}

/// The model and the usage of one place that holds them.
fn part(m: &Map<String, Value>) -> Read<(&str, Option<Usage>)> {
    let (model, version) = (text(m, "model")?, text(m, "modelVersion")?);
    let openai = object(m, "usage")?.map(usage).transpose()?;
    let google = object(m, "usageMetadata")?.map(gemini).transpose()?;
    Ok((if model.is_empty() { version } else { model }, openai.or(google)))
}

/// Every place the providers put usage. A streamed Anthropic chunk nests model and usage under "message", a
/// Responses event and a Code Assist chunk under "response"; every other shape puts them at the top level.
fn envelope(e: &Value) -> Read<(String, Option<Usage>)> {
    let e = match e {
        Value::Null => return Ok((String::new(), None)),
        v => v.as_object().ok_or(())?,
    };
    let (top_model, mut used) = part(e)?;
    let mut model = top_model.to_owned();
    for key in ["message", "response"] {
        if let Some(nested) = object(e, key)? {
            let (m, u) = part(nested)?;
            if !m.is_empty() {
                model = m.to_owned();
            }
            used = u.or(used);
        }
    }
    Ok((model, used))
}

/// Extracts token usage from a full response body. For a stream it merges every data chunk: input and output
/// tokens keep the largest value seen, which is correct for OpenAI (the final chunk holds the totals) and for
/// Anthropic (message_start sets input, message_delta raises the cumulative output).
pub fn parse(body: &[u8]) -> Counts {
    let mut c = Counts::default();
    for object in json_objects(body) {
        let Ok((model, used)) = gojson::parse_exact(object).map_err(drop).and_then(|v| envelope(&v)) else { continue };
        if c.model.is_empty() {
            c.model = model;
        }
        let Some(u) = used else { continue };
        let input = u.prompt.wrapping_add(u.input).wrapping_add(u.cache_read).wrapping_add(u.cache_creation);
        let output = u.completion.wrapping_add(u.output);
        c.input_tokens = c.input_tokens.max(input);
        c.output_tokens = c.output_tokens.max(output);
        c.cached_tokens = c.cached_tokens.max(u.cache_read.wrapping_add(u.prompt_cached).wrapping_add(u.input_cached));
        c.found |= input > 0 || output > 0;
    }
    c
}

/// `bytes.TrimSpace`: the spaces of Unicode, also around bytes that are no text.
fn trim_space(b: &[u8]) -> &[u8] {
    let start = b.utf8_chunks().next().map_or(0, |c| c.valid().len() - c.valid().trim_start().len());
    let b = &b[start..];
    let end = b.utf8_chunks().last().filter(|c| c.invalid().is_empty()).map_or(0, |c| c.valid().len() - c.valid().trim_end().len());
    &b[..b.len() - end]
}

/// Each JSON object in the body. A Server-Sent-Events stream carries one object per "data:" line; a plain response
/// is a single object.
fn json_objects(body: &[u8]) -> Vec<&[u8]> {
    // A single JSON object starts with '{'. Deciding SSE by the substring "data:" alone is wrong: a plain response
    // can carry "data:" in its text (a data URI, a code sample), and that must not turn it into a stream.
    if trim_space(body).starts_with(b"{") || !body.windows(5).any(|w| w == b"data:") {
        return vec![body];
    }
    let out: Vec<&[u8]> = body
        .split(|&c| c == b'\n')
        .filter_map(|line| trim_space(line).strip_prefix(b"data:"))
        .map(trim_space)
        .filter(|payload| !payload.is_empty() && *payload != b"[DONE]")
        .collect();
    // If nothing matched the SSE shape, treat the whole body as one object rather than dropping it.
    if out.is_empty() { vec![body] } else { out }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_counts_of_a_stream_are_merged() {
        let body = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"model\":\"m\",\"usage\":{\"input_tokens\":4,\
                    \"cache_read_input_tokens\":900,\"cache_creation_input_tokens\":96,\"output_tokens\":1}}}\n\n\
                    data: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":5}}\n\ndata: [DONE]\n";
        let want = Counts { model: "m".into(), input_tokens: 1000, output_tokens: 5, cached_tokens: 900, found: true };
        assert_eq!(parse(body.as_bytes()), want);
        assert_eq!(parse("\u{a0}{\"usage\":{\"prompt_tokens\":\"1\"}} data:".as_bytes()), Counts::default());
    }
}
