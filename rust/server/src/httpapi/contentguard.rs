//! What a filter rule may never remove. The dashboard, MCP, the drift review and the error review all ask here, so a
//! rule that empties every request cannot enter through a second door. The reviews act on the word of a model, and
//! that model reads the request text of a client.

use intact_parts::filter;

/// The last names of a path that carry the request itself, at any depth: messages, messages.*.content,
/// contents.*.parts.*.text. A deeper path below one of them (messages.*.content.*.cache_control) is fine.
const ESSENTIAL_LEAVES: [&str; 16] = [
    "content",
    "contents",
    "parts",
    "text",
    "role",
    "messages",
    "input",
    "prompt",
    "instructions",
    "system",
    "systemInstruction",
    "generationConfig",
    "model",
    "tools",
    "request",
    "stream",
];

/// What a request needs under a container, where the leaf alone says nothing: a tool without its name or its schema
/// cannot be called, and a tool_use without its name is dropped with its result, which can empty a user turn.
const ESSENTIAL_PATHS: [&str; 10] = [
    "tools.*.name",
    "tools.*.function",
    "tools.*.function.name",
    "tools.*.function.parameters",
    "tools.*.input_schema",
    "tools.*.parameters",
    "messages.*.content.*.type",
    "messages.*.content.*.name",
    "messages.*.content.*.id",
    "messages.*.content.*.tool_use_id",
];

/// A field rule that leaves a request which the provider cannot answer: every item of a container, a name that bears
/// content, or the identity of a tool.
pub fn essential_field(pattern: &str) -> bool {
    let mut path: Vec<&str> = pattern.trim().split('.').collect();
    let last = path[path.len() - 1];
    if last == "*" || ESSENTIAL_LEAVES.contains(&last) {
        return true;
    }
    // Antigravity wraps the Gemini request under "request".
    if path.len() > 1 && path[0] == "request" {
        path.remove(0);
    }
    ESSENTIAL_PATHS.iter().any(|essential| covers_path(&path, essential))
}

/// Whether the path is the essential one or an ancestor of it. "*" on either side matches one segment.
fn covers_path(path: &[&str], essential: &str) -> bool {
    let essential: Vec<&str> = essential.split('.').collect();
    path.len() <= essential.len() && path.iter().zip(&essential).all(|(a, b)| a == b || *a == "*" || *b == "*")
}

/// A system expression that removes the prompt and not one marker line: it does not compile, or it matches an
/// ordinary line.
pub fn catch_all_system(pattern: &str) -> bool {
    let long = "Answer in short sentences and keep the user's format. ".repeat(4);
    match filter::compile(filter::SYSTEM, pattern) {
        Ok(rule) => ["", "x", "You are a helpful assistant.", &long[..200]].iter().any(|line| rule.matches(line)),
        Err(_) => true,
    }
}

/// Why a rule may not be installed. `None` when it is safe.
pub fn unsafe_filter(kind: &str, pattern: &str) -> Option<&'static str> {
    match kind {
        filter::FIELD if essential_field(pattern) => Some("this pattern would strip an essential field from every request; narrow it"),
        filter::SYSTEM if catch_all_system(pattern) => {
            Some("this expression matches ordinary system lines; it would remove the whole system prompt")
        }
        _ => None,
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    // The four tables are the contract of the guard. Every door into the filter table asks the same functions.

    pub const REFUSED_FIELDS: [&str; 38] = [
        // The whole body, or a top-level field that the request needs.
        "*",
        "messages",
        "model",
        "input",
        "contents",
        "prompt",
        "request",
        "instructions",
        "tools",
        "system",
        // A container without its items or keys.
        "request.*",
        "*.*",
        "messages.*",
        "tools.*",
        "contents.*",
        // The content itself, at any depth.
        "request.contents",
        "*.contents",
        "request.contents.*.parts",
        "messages.*.content",
        "messages.*.role",
        "input.*.content",
        "contents.*.parts",
        "contents.*.parts.*.text",
        "request.systemInstruction",
        // The identity of a tool.
        "tools.*.name",
        "tools.*.function",
        "tools.*.function.name",
        "tools.*.function.parameters",
        "tools.*.input_schema",
        "tools.*.parameters",
        "request.tools.*.name",
        // A tool call in the history: a rule on tool_use.name once emptied every tool turn.
        "messages.*.content.*.name",
        "messages.*.content.*.id",
        "messages.*.content.*.input",
        "messages.*.content.*.tool_use_id",
        "messages.*.content.*.type",
        "messages.*.*.*.name",
        " messages ",
    ];
    /// These remove something that a provider refuses and nothing else.
    pub const ACCEPTED_FIELDS: [&str; 11] = [
        "messages.*.cache_control",
        "request.generationConfig.foo",
        "reasoning_effort",
        "max_tokens",
        "messages.*.content.*.cache_control",
        "tools.*.input_schema.properties.*.encrypted",
        "anti_cheat",
        "context_management",
        "thinking",
        "tools.*.function.strict",
        "messages.*.content.*.name.x",
    ];
    /// These match an ordinary system line, so they remove the prompt.
    pub const REFUSED_LINES: [&str; 8] = ["^.{2,}$", "^.*$", "^.{30,}$", r"[\s\S]{2,}", ".*", "^", ".", "("];
    /// These match one marker line.
    pub const ACCEPTED_LINES: [&str; 2] = ["^x-anthropic-billing-header:.*$", r"^\s*<anti-cheat>.*$"];

    #[test]
    fn a_rule_that_empties_a_request_is_unsafe() {
        for (kind, patterns, is_unsafe) in [
            (filter::FIELD, REFUSED_FIELDS.as_slice(), true),
            (filter::FIELD, ACCEPTED_FIELDS.as_slice(), false),
            (filter::SYSTEM, REFUSED_LINES.as_slice(), true),
            (filter::SYSTEM, ACCEPTED_LINES.as_slice(), false),
            // The guard is for the body kinds: these name no field and no line.
            (filter::HEADER, ["messages", "authorization"].as_slice(), false),
        ] {
            for pattern in patterns {
                assert_eq!(unsafe_filter(kind, pattern).is_some(), is_unsafe, "{kind} {pattern:?}");
            }
        }
    }
}
