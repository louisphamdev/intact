use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use hyper::Method;
use intact_core::net::Call;
use intact_core::{gojson, util};
use serde_json::{Map, Value, json};

use crate::{call_error, go_quote, query_escape};

/// One page a search found.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Result {
    pub title: String,
    pub url: String,
    pub snippet: String,
    /// How old the page is, as the search service words it. It may be empty.
    pub age: String,
}

/// What a search gives, or why it failed.
pub type Found = std::result::Result<Vec<Result>, String>;

/// Answers a query with up to count results; a count of 0 is the configured one.
pub trait Searcher: Send + Sync {
    fn search<'a>(&'a self, query: &'a str, count: i64) -> Pin<Box<dyn Future<Output = Found> + Send + 'a>>;
}

/// The search services intact can call. SearXNG is self-hosted and needs no key; each other service needs its own.
pub const PROVIDERS: [&str; 5] = ["searxng", "brave", "tavily", "serper", "exa"];

/// Where a SearXNG on the same host listens when INTACT_SEARCH_URL does not say otherwise.
const SEARXNG_URL: &str = "http://127.0.0.1:8888";

/// Which service to call and how.
#[derive(Clone, Debug, Default)]
pub struct Config {
    pub provider: String,
    pub key: String,
    /// Replaces the service's address, for a test or a proxy.
    pub base_url: String,
    pub count: i64,
    /// Zero is the default of 15 s.
    pub timeout: Duration,
}

/// How many results a search asks for when count is unset or out of range.
pub const DEFAULT_COUNT: i64 = 5;

impl Config {
    /// How many results one search asks for: count when it is between 1 and 20, DEFAULT_COUNT otherwise.
    pub fn effective_count(&self) -> i64 {
        if (1..=20).contains(&self.count) { self.count } else { DEFAULT_COUNT }
    }
}

/// The search settings from the environment: INTACT_SEARCH_PROVIDER (one of PROVIDERS), INTACT_SEARCH_KEY, and
/// optionally INTACT_SEARCH_COUNT and INTACT_SEARCH_URL. `None` when no provider is set: web search is then not
/// configured, and a client that asks for it is told so.
pub fn from_env() -> Option<Config> {
    let env = |name: &str| std::env::var_os(name).map(|v| v.to_string_lossy().into_owned()).unwrap_or_default();
    let provider = env("INTACT_SEARCH_PROVIDER").trim().to_lowercase();
    if provider.is_empty() {
        return None;
    }
    Some(Config {
        provider,
        key: env("INTACT_SEARCH_KEY").trim().to_owned(),
        base_url: env("INTACT_SEARCH_URL").trim_end_matches('/').to_owned(),
        count: env("INTACT_SEARCH_COUNT").parse().unwrap_or(0),
        timeout: Duration::ZERO,
    })
}

/// Builds the searcher a config names.
pub fn new(mut c: Config) -> std::result::Result<Box<dyn Searcher>, String> {
    c.count = c.effective_count();
    if c.timeout.is_zero() {
        c.timeout = Duration::from_secs(15);
    }
    match c.provider.as_str() {
        "searxng" => {}
        "brave" | "tavily" | "serper" | "exa" if c.key.is_empty() => {
            return Err(format!("the {} search needs a key (INTACT_SEARCH_KEY)", c.provider));
        }
        "brave" | "tavily" | "serper" | "exa" => {}
        other => return Err(format!("unknown search provider {}; use one of {}", go_quote(other), PROVIDERS.join(", "))),
    }
    Ok(Box::new(Service(c)))
}

struct Service(Config);

impl Searcher for Service {
    fn search<'a>(&'a self, query: &'a str, count: i64) -> Pin<Box<dyn Future<Output = Found> + Send + 'a>> {
        Box::pin(async move {
            let count = if count <= 0 { self.0.effective_count() } else { count };
            let call = self.call(query, count);
            let (method, url) = (if call.method == Method::GET { "Get" } else { "Post" }, call.url.clone());
            let ask = async {
                let mut answer = call.send().await?;
                let raw = answer.read(4 << 20).await?;
                if answer.status != 200 {
                    let message = String::from_utf8_lossy(&raw);
                    return Err(format!("{} answered {}: {}", self.0.provider, answer.status, util::head(message.trim(), 200)));
                }
                results(&self.0.provider, &raw, count)
            };
            tokio::time::timeout(self.0.timeout, ask).await.unwrap_or_else(|_| Err(call_error(method, &url, intact_core::net::DEADLINE)))
        })
    }
}

impl Service {
    fn call(&self, query: &str, count: i64) -> Call {
        let c = &self.0;
        let base = |default: &str| if c.base_url.is_empty() { default.to_owned() } else { c.base_url.clone() };
        let post = |url: &str, header: &str, value: &str, body: Value| Call::post_json(base(url), &body).header(header, value);
        match c.provider.as_str() {
            // The settings of the SearXNG instance must allow the json format.
            "searxng" => Call::get(format!("{}/search?format=json&q={}", base(SEARXNG_URL), query_escape(query)))
                .header("Accept", "application/json"),
            "brave" => {
                let url = base("https://api.search.brave.com/res/v1/web/search");
                Call::get(format!("{url}?q={}&count={count}", query_escape(query)))
                    .header("X-Subscription-Token", &c.key)
                    .header("Accept", "application/json")
            }
            "tavily" => post(
                "https://api.tavily.com/search",
                "Authorization",
                &format!("Bearer {}", c.key),
                json!({"query": query, "max_results": count}),
            ),
            "serper" => post("https://google.serper.dev/search", "X-API-KEY", &c.key, json!({"q": query, "num": count})),
            _ => post(
                "https://api.exa.ai/search",
                "x-api-key",
                &c.key,
                json!({"query": query, "numResults": count, "contents": {"text": {"maxCharacters": 500}}}),
            ),
        }
        .within(c.timeout)
    }
}

/// Go matches a key to its field whatever its case, keeps the zero value for a null, and lets the last key win.
fn field<'a>(object: &'a Map<String, Value>, name: &str) -> Option<&'a Value> {
    object.iter().rfind(|(k, v)| k.eq_ignore_ascii_case(name) && !v.is_null()).map(|(_, v)| v)
}

fn mistyped<T>(what: &str) -> std::result::Result<T, String> {
    Err(format!("json: cannot unmarshal the answer: {what} has another type"))
}

fn object<'a>(value: Option<&'a Value>, what: &str) -> std::result::Result<Option<&'a Map<String, Value>>, String> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Object(all)) => Ok(Some(all)),
        Some(_) => mistyped(what),
    }
}

fn array<'a>(value: Option<&'a Value>, what: &str) -> std::result::Result<&'a [Value], String> {
    match value {
        None => Ok(&[]),
        Some(Value::Array(all)) => Ok(all),
        Some(_) => mistyped(what),
    }
}

/// Reads the answer of a service that said 200.
pub fn results(provider: &str, raw: &[u8], count: i64) -> Found {
    let out = gojson::parse_exact(raw)?;
    let empty = Map::new();
    let out = object(Some(&out), "the body")?.unwrap_or(&empty);
    // The list, and the names of the title, the URL, the snippet and the age in each of its entries.
    let (list, names) = match provider {
        "searxng" => (field(out, "results"), ["title", "url", "content", "publishedDate"]),
        "brave" => {
            let web = object(field(out, "web"), "web")?;
            (web.and_then(|w| field(w, "results")), ["title", "url", "description", "age"])
        }
        "tavily" => (field(out, "results"), ["title", "url", "content", ""]),
        "serper" => (field(out, "organic"), ["title", "link", "snippet", "date"]),
        _ => (field(out, "results"), ["title", "url", "text", "publishedDate"]),
    };
    let mut all = Vec::new();
    for entry in array(list, "results")? {
        let entry = object(Some(entry), "a result")?.unwrap_or(&empty);
        let text = |name: &str| match field(entry, name) {
            None => Ok(String::new()),
            Some(Value::String(text)) => Ok(text.clone()),
            Some(_) => mistyped(name),
        };
        let [title, url, snippet, age] = names;
        let age = if age.is_empty() { String::new() } else { text(age)? };
        all.push(Result { title: text(title)?, url: text(url)?, snippet: text(snippet)?, age });
    }
    if provider == "searxng" {
        let engines = array(field(out, "unresponsive_engines"), "unresponsive_engines")?;
        if engines.iter().any(|e| !e.is_array() && !e.is_null()) {
            return mistyped("unresponsive_engines");
        }
        if all.is_empty() && !engines.is_empty() {
            let shown: Vec<String> = engines.iter().map(|e| if e.is_null() { "[]".to_owned() } else { print_v(e) }).collect();
            return Err(format!("searxng found nothing; engines that did not answer: [{}]", shown.join(" ")));
        }
        all.truncate(usize::try_from(count).unwrap_or(0));
        for r in &mut all {
            if let Some(at) = r.age.find('T').filter(|&at| at > 0) {
                r.age.truncate(at);
            }
        }
    }
    Ok(all)
}

/// `fmt.Sprintf("%v", v)` of a decoded value.
fn print_v(v: &Value) -> String {
    match v {
        Value::Null => "<nil>".to_owned(),
        Value::String(text) => text.clone(),
        Value::Array(all) => format!("[{}]", all.iter().map(print_v).collect::<Vec<_>>().join(" ")),
        Value::Object(all) => format!("map[{}]", all.iter().map(|(k, v)| format!("{k}:{}", print_v(v))).collect::<Vec<_>>().join(" ")),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_server::serve;

    fn config(provider: &str, base_url: &str) -> Config {
        Config { provider: provider.to_owned(), key: "k".to_owned(), base_url: base_url.to_owned(), ..Config::default() }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn each_service_is_called_with_its_key_and_its_answer_is_read() {
        for (provider, answer, header, value, post) in [
            (
                "brave",
                r#"{"web":{"results":[{"title":"T","url":"https://u","description":"D","age":"1 day"}]}}"#,
                "x-subscription-token",
                "k",
                false,
            ),
            ("tavily", r#"{"results":[{"title":"T","url":"https://u","content":"D"}]}"#, "authorization", "Bearer k", true),
            ("serper", r#"{"organic":[{"title":"T","link":"https://u","snippet":"D","date":"1 day"}]}"#, "x-api-key", "k", true),
            ("exa", r#"{"results":[{"Title":"T","URL":"https://u","Text":"D","publishedDate":"2026-01-01"}]}"#, "x-api-key", "k", true),
            (
                "searxng",
                r#"{"results":[{"title":"T","url":"https://u","content":"D","publishedDate":"2026-11-29T08:00:00"},{},{}]}"#,
                "accept",
                "application/json",
                false,
            ),
        ] {
            let server = serve(move |_| (200, vec![], answer.to_owned())).await;
            let found = new(config(provider, &server.url)).unwrap().search("go 1.27", 1).await.unwrap();
            assert_eq!((found[0].title.as_str(), found[0].url.as_str(), found[0].snippet.as_str()), ("T", "https://u", "D"), "{provider}");
            assert_eq!(found.len(), 1);
            let sent = server.requests().remove(0);
            assert_eq!(sent.header(header), value, "{provider}");
            assert_eq!(sent.method, if post { "POST" } else { "GET" });
            assert!((sent.path + &String::from_utf8_lossy(&sent.body)).contains(if post { "go 1.27" } else { "go+1.27" }));
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_refusal_and_engines_that_are_down_are_errors() {
        let server = serve(|_| (401, vec![], r#"{"error":"bad key"}"#.into())).await;
        let error = new(config("brave", &server.url)).unwrap().search("q", 1).await.unwrap_err();
        assert_eq!(error, r#"brave answered 401: {"error":"bad key"}"#);
        let down = br#"{"results":[],"unresponsive_engines":[["google","CAPTCHA"],["bing","timeout"]]}"#;
        assert_eq!(
            results("searxng", down, 3).unwrap_err(),
            "searxng found nothing; engines that did not answer: [[google CAPTCHA] [bing timeout]]"
        );
        assert_eq!(results("searxng", br#"{"results":[]}"#, 3), Ok(vec![]));
        assert!(new(config("nope", "")).err().unwrap().contains("brave"));
        assert!(new(Config { key: String::new(), ..config("brave", "") }).err().unwrap().contains("key"));
    }
}
