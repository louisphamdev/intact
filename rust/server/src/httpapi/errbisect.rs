//! A false 429 is the provider that refuses a client fingerprint in the system prompt. A model cannot see which
//! sentence it is; replays can. The search halves the system sentences, then the words of the one that it finds.

use std::collections::HashSet;
use std::sync::{Arc, LazyLock};

use regex::Regex;

use super::Api;
use super::contentguard::catch_all_system;
use super::ctx::Ctx;
use super::errlog::ErrorGroup;
use super::errreview::truncate;
use intact_parts::filter;
use intact_store::{ErrorVerdict, Filter, UpstreamError};

const MAX_REPLAYS: usize = 16;
const MIN_WORDS: usize = 3;

/// The sentences of the system prompt of a request, each one once.
fn system_sentences(body: &str) -> Vec<String> {
    static SENTENCE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[^\n.!?]+[.!?]*").expect("a constant"));
    let texts = filter::system_texts(body.as_bytes());
    let mut seen = HashSet::new();
    let all = texts.iter().flat_map(|text| SENTENCE.find_iter(text)).map(|found| found.as_str().trim());
    all.filter(|s| s.len() >= 4 && seen.insert(*s)).map(str::to_owned).collect()
}

/// The start of the system prompt, for the model of the review: the sentences that a provider refuses sit at its top.
pub fn prompt_sentences(body: &str) -> Vec<String> {
    system_sentences(body).iter().take(40).map(|s| truncate(s, 200)).collect()
}

/// `regexp.QuoteMeta`: a stored rule is in the syntax of Go.
fn quote_meta(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if r"\.+*?()|[]{}^$".contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// A pattern that matches any of the texts, with any run of spaces between the words.
fn text_pattern(texts: &[String]) -> String {
    // A text that was found by halving words can end inside a word: "Codex, a" must not eat the "a" of "an".
    let edge = |c: Option<char>| if c.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_') { r"\b" } else { "" };
    let pattern = |text: &String| {
        let words: Vec<_> = text.split_whitespace().map(quote_meta).collect();
        format!("{}{}{}", edge(text.chars().next()), words.join(r"\s+"), edge(text.chars().last()))
    };
    let all: Vec<_> = texts.iter().map(pattern).collect();
    if let [one] = all.as_slice() { one.clone() } else { format!("(?:{})", all.join("|")) }
}

/// The search in one failing request.
struct Bisect<'a> {
    api: &'a Arc<Api>,
    ctx: &'a Ctx,
    e: &'a UpstreamError,
    request: Arc<str>,
    /// The status of the failure that the search explains.
    status: i64,
    replays: usize,
}

impl Bisect<'_> {
    /// Whether the request is accepted without these texts.
    async fn is_accepted(&mut self, texts: &[String]) -> Result<bool, String> {
        // The pattern can be as long as the whole prompt. That takes seconds, in which this thread serves every request.
        let (request, pattern) = (self.request.clone(), text_pattern(texts));
        let without = tokio::task::spawn_blocking(move || {
            let rule = filter::compile(filter::SYSTEM, &pattern)?;
            Ok::<_, String>(filter::apply(request.as_bytes(), &[rule]))
        });
        let Some(without) = without.await.map_err(|err| err.to_string())?? else { return Ok(false) };
        if self.replays == MAX_REPLAYS {
            return Err("the search needs more replays than it may spend".to_owned());
        }
        self.replays += 1;
        let (status, message) = self.api.replay(self.ctx, self.e, without.into()).await?;
        if status >= 400 && i64::from(status) != self.status {
            return Err(format!("a replay failed differently: {status} {}", truncate(&message, 120)));
        }
        Ok(status < 400)
    }

    /// The smallest system text without which the failing replay is accepted, as the pattern of a system rule. `None`
    /// when the request fails without the whole system prompt too.
    async fn run(&mut self) -> Result<Option<String>, String> {
        let all = system_sentences(&self.request);
        let mut found = all.as_slice();
        if found.is_empty() || !self.is_accepted(found).await? {
            return Ok(None);
        }
        while found.len() > 1 {
            let (first, second) = found.split_at(found.len() / 2);
            found = if self.is_accepted(first).await? {
                first
            } else if self.is_accepted(second).await? {
                second
            } else {
                // The sentences are refused only together: the rule removes them all.
                return Ok(Some(text_pattern(found)));
            };
        }
        let all: Vec<_> = found[0].split_whitespace().collect();
        let mut words = all.as_slice();
        while words.len() > MIN_WORDS {
            let (first, second) = words.split_at(words.len() / 2);
            let mut smaller = None;
            for part in [first, second].into_iter().filter(|part| part.len() >= MIN_WORDS) {
                if self.is_accepted(&[part.join(" ")]).await? {
                    smaller = Some(part);
                    break;
                }
            }
            let Some(part) = smaller else { break };
            words = part;
        }
        Ok(Some(text_pattern(&[words.join(" ")])))
    }
}

impl Api {
    /// Installs the rule that a search found. No model reads the request, so the traffic of a key needs no approval:
    /// the rule removes only text that the provider was seen to refuse. False when the search explains nothing.
    pub async fn settle_fake_429(
        self: &Arc<Self>,
        ctx: &Ctx,
        v: &mut ErrorVerdict,
        g: &ErrorGroup,
        e: &UpstreamError,
        request: &str,
    ) -> bool {
        let mut search = Bisect { api: self, ctx, e, request: request.into(), status: g.status, replays: 0 };
        let Ok(Some(pattern)) = search.run().await else { return false };
        if catch_all_system(&pattern) {
            return false;
        }
        (v.action, v.by, v.verified) = ("blacklist".to_owned(), "intact".to_owned(), true);
        v.cause = "system prompt text the provider refuses".to_owned();
        v.detail = format!("{}: {pattern}", filter::SYSTEM);
        v.reason = format!("the replay is refused with this text and accepted without it ({} replays)", search.replays);
        if self.filter_in_place(&e.provider, filter::SYSTEM, &pattern).await {
            (v.applied, v.note) = (true, "the rule is already in place".to_owned());
            return true;
        }
        let rule = Filter {
            provider: e.provider.clone(),
            kind: filter::SYSTEM.to_owned(),
            pattern,
            note: format!("error review, found by replay: {}", truncate(&e.signature, 80)),
            enabled: true,
            ..Filter::default()
        };
        match self.put_filter(rule).await {
            Ok(_) => v.applied = true,
            Err(err) => v.note = format!("installing the rule failed: {err}"),
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pattern_stops_at_the_edges_of_words() {
        let pattern = |text: &str| text_pattern(&[text.to_owned()]);
        let re = Regex::new(&pattern("You are Codex, a")).unwrap();
        assert!(!re.is_match("You are Codex, an agent") && re.is_match("You are  Codex, a coding agent"));
        for (text, want) in [
            ("based on GPT-5.", r"\bbased\s+on\s+GPT-5\."),
            ("(a+b) [c]", r"\(a\+b\)\s+\[c\]"),
            // Go knows an edge only between ASCII words.
            ("é b", r"é\s+b\b"),
        ] {
            assert_eq!(pattern(text), want);
        }
        assert_eq!(text_pattern(&["a b".to_owned(), "c.".to_owned()]), r"(?:\ba\s+b\b|\bc\.)");
    }

    #[test]
    fn the_sentences_of_the_system_prompt() {
        let body = |system: &str| {
            serde_json::json!({"messages": [{"role": "system", "content": system}, {"role": "user", "content": "Not this one."}]})
                .to_string()
        };
        let prompt = "You are Codex. Be brief!!\n\n# Style\nBe brief!! Go? abc";
        assert_eq!(system_sentences(&body(prompt)), ["You are Codex.", "Be brief!!", "# Style"]);
        let many: String = (0..50).map(|i| format!("Rule {i} {}.\n", "x".repeat(300))).collect();
        let shown = prompt_sentences(&body(&many));
        assert!(shown.len() == 40 && shown[0].len() == 203 && shown[0].ends_with('…'));
        assert!(prompt_sentences("no json").is_empty());
    }
}
