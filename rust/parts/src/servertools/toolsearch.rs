use std::collections::HashMap;
use std::sync::LazyLock;

use regex::bytes::{Regex, RegexBuilder};
use serde_json::Value;

use crate::filter::pattern::translate;

/// One deferred tool as the search sees it: the text of its name, description, argument names and argument
/// descriptions.
pub struct Searchable {
    pub name: String,
    pub text: String,
}

pub fn searchable_of(definition: &Value) -> Searchable {
    let str = |v: &Value| v.as_str().unwrap_or("").to_owned();
    let name = str(&definition["name"]);
    let mut text = format!("{name} {}", str(&definition["description"]));
    if let Some(properties) = definition["input_schema"]["properties"].as_object() {
        for (key, property) in properties {
            text.push(' ');
            text.push_str(key);
            text.push(' ');
            text.push_str(property["description"].as_str().unwrap_or(""));
        }
    }
    Searchable { name, text }
}

/// An error Anthropic's tool search reports in the result. Its code is "invalid_tool_input".
pub type SearchError = String;

const MAX_REGEX: usize = 200;
const MAX_QUERY: usize = 500;
pub const DEFAULT_HITS: i64 = 5;

/// The tools whose text matches a pattern, in the order given. Anthropic runs Python's re.search,
/// case-insensitive; RE2 takes the same patterns but for look-around and back-references, which it reports.
pub fn regex_search(items: &[Searchable], pattern: &str, limit: usize) -> Result<Vec<String>, SearchError> {
    if pattern.len() > MAX_REGEX {
        return Err(format!("pattern is longer than {MAX_REGEX} characters"));
    }
    let bad = |why: String| format!("Invalid regular expression pattern: error parsing regexp: {why}");
    let re = translate(pattern).map_err(bad)?;
    let re: Regex = RegexBuilder::new(&re).case_insensitive(true).build().map_err(|e| bad(e.to_string()))?;
    Ok(items.iter().filter(|i| re.is_match(i.text.as_bytes())).map(|i| i.name.clone()).take(limit).collect())
}

/// The runs of letters and digits, in lower case.
fn tokens(text: &str) -> Vec<String> {
    static WORD: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"[\p{L}\p{Nd}]+").expect("a valid expression"));
    let lower: String = text.chars().map(|c| c.to_lowercase().next().unwrap_or(c)).collect();
    WORD.find_iter(&lower).map(|m| m.as_str().to_owned()).collect()
}

/// Ranks the tools against a natural language query (BM25).
pub fn bm25_search(items: &[Searchable], query: &str, limit: usize) -> Result<Vec<String>, SearchError> {
    if query.len() > MAX_QUERY {
        return Err(format!("query is longer than {MAX_QUERY} characters"));
    }
    let terms = tokens(query);
    if terms.is_empty() || items.is_empty() {
        return Ok(Vec::new());
    }
    // The name counts twice.
    let docs: Vec<Vec<String>> = items.iter().map(|i| [tokens(&i.name), tokens(&i.text)].concat()).collect();
    let counts: Vec<HashMap<&str, f64>> = docs
        .iter()
        .map(|d| {
            let mut tf = HashMap::new();
            for t in d {
                *tf.entry(t.as_str()).or_insert(0.0) += 1.0;
            }
            tf
        })
        .collect();
    let mut df: HashMap<&str, f64> = HashMap::new();
    for tf in &counts {
        for &t in tf.keys() {
            *df.entry(t).or_insert(0.0) += 1.0;
        }
    }
    let n_docs = docs.len() as f64;
    let average = docs.iter().map(Vec::len).sum::<usize>() as f64 / n_docs;
    const K1: f64 = 1.2;
    const B: f64 = 0.75;
    let mut ranked: Vec<(f64, &str)> = Vec::new();
    for ((item, doc), tf) in items.iter().zip(&docs).zip(&counts) {
        let mut score = 0.0;
        for q in &terms {
            let Some(&n) = tf.get(q.as_str()) else { continue };
            let found = df[q.as_str()];
            let idf = (1.0 + (n_docs - found + 0.5) / (found + 0.5)).ln();
            score += idf * n * 2.2 / (n + K1 * (0.25 + B * doc.len() as f64 / average));
        }
        if score > 0.0 {
            ranked.push((score, &item.name));
        }
    }
    ranked.sort_by(|a, b| b.0.total_cmp(&a.0));
    Ok(ranked.iter().take(limit).map(|r| r.1.to_owned()).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn tools_are_found_by_pattern_and_by_words() {
        let items: Vec<Searchable> = [
            json!({"name": "get_weather", "description": "Get the weather at a location",
                "input_schema": {"properties": {"location": {"description": "city name"}}}}),
            json!({"name": "search_files", "description": "Search files in the workspace"}),
            json!({"name": "send_email", "description": "Send an email to a person"}),
        ]
        .iter()
        .map(searchable_of)
        .collect();
        for (pattern, limit, want) in [("WEATHER", 5, 1), ("get_.*|send_", 5, 2), ("city", 5, 1), (".", 1, 1)] {
            assert_eq!(regex_search(&items, pattern, limit).unwrap().len(), want, "{pattern}");
        }
        assert!(regex_search(&items, "(unclosed", 5).is_err() && regex_search(&items, &"a".repeat(201), 5).is_err());
        assert_eq!(bm25_search(&items, "I want to email someone", 5).unwrap()[0], "send_email");
        assert!(bm25_search(&items, "zzz nothing", 5).unwrap().is_empty());
    }
}
