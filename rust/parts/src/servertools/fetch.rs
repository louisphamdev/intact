use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::LazyLock;
use std::time::Duration;

use hyper::header::LOCATION;
use intact_core::net::{Call, Client};
use regex::Regex;

use super::html::unescape;
use crate::provider::go_url;

/// The limits a request sets on the web fetch tool.
#[derive(Clone, Debug, Default)]
pub struct FetchConfig {
    /// 0 is no limit.
    pub max_uses: i64,
    pub allowed: Vec<String>,
    pub blocked: Vec<String>,
    /// 0 is the default.
    pub max_tokens: i64,
}

/// A page the tool retrieved.
#[derive(Clone, Debug)]
pub struct Fetched {
    pub url: String,
    pub title: String,
    pub text: String,
    pub at: jiff::Timestamp,
}

/// The error code Anthropic's web fetch tool reports.
pub type FetchError = &'static str;

const DEFAULT_FETCH_TOKENS: i64 = 100_000;
const MAX_FETCH_URL: usize = 250;
const MAX_FETCH_BODY: usize = 4 << 20;
const MAX_REDIRECTS: usize = 5;

/// Retrieves a page for the web fetch tool. The URL is chosen by the model, so it may name only a public address:
/// one that resolves to this machine or to a private network is refused, at the connection and again at each
/// redirect.
pub async fn fetch(raw: &str, config: &FetchConfig) -> Result<Fetched, FetchError> {
    check_url(raw, config)?;
    tokio::time::timeout(Duration::from_secs(25), get(raw, config)).await.unwrap_or(Err("url_not_accessible"))
}

async fn get(raw: &str, config: &FetchConfig) -> Result<Fetched, FetchError> {
    // A client of its own, so that no connection made without the check is used again.
    let client = Client::new(Some(public_only)).map_err(|_| "url_not_accessible")?;
    let mut target = url::Url::parse(raw).map_err(|_| "invalid_tool_input")?;
    let mut shown = as_go_writes(raw);
    let mut referer: Option<String> = None;
    let mut answer = None;
    for hop in 0..=MAX_REDIRECTS {
        let mut call = Call::get(target.as_str())
            .header("User-Agent", "Mozilla/5.0 (compatible; intact-web-fetch)")
            .header("Accept", "text/html,text/plain,application/xhtml+xml,application/json;q=0.9,*/*;q=0.5")
            .no_redirects();
        if let Some(referer) = &referer {
            call = call.header("Referer", referer);
        }
        let found =
            client.send(call).await.map_err(|e| if e.contains("is not public") { "url_not_allowed" } else { "url_not_accessible" })?;
        let location = found.headers.get(LOCATION).map(|l| String::from_utf8_lossy(l.as_bytes()).into_owned());
        let Some(location) = location.filter(|l| !l.is_empty() && matches!(found.status, 301..=303 | 307 | 308)) else {
            answer = Some(found);
            break;
        };
        let next = target.join(&location).map_err(|_| "url_not_accessible")?;
        if hop + 1 >= MAX_REDIRECTS {
            return Err("url_not_accessible");
        }
        check_url(next.as_str(), config)?;
        if target.scheme() != "https" || next.scheme() == "https" {
            let mut from = target.clone();
            let _ = (from.set_username(""), from.set_password(None));
            from.set_fragment(None);
            referer = Some(from.to_string());
        }
        shown = next.to_string();
        target = next;
    }
    let mut answer = answer.ok_or("url_not_accessible")?;
    if answer.status == 429 {
        return Err("too_many_requests");
    }
    if answer.status >= 400 {
        return Err("url_not_accessible");
    }
    let media = media_type(&answer.header("Content-Type"));
    if !textual(&media) {
        return Err("unsupported_content_type");
    }
    let body = answer.read(MAX_FETCH_BODY).await.map_err(|_| "url_not_accessible")?;
    let mut text = String::from_utf8_lossy(&body).into_owned();
    let mut title = String::new();
    if matches!(media.as_str(), "text/html" | "application/xhtml+xml" | "") {
        (text, title) = html_to_text(&text);
    }
    let limit = if config.max_tokens <= 0 { DEFAULT_FETCH_TOKENS } else { config.max_tokens };
    let characters = usize::try_from(limit.saturating_mul(4)).unwrap_or(usize::MAX);
    if let Some((end, _)) = text.char_indices().nth(characters) {
        text.truncate(end);
    }
    Ok(Fetched { url: shown, title, text, at: jiff::Timestamp::now() })
}

/// The URL as `URL.String()` gives it: the scheme in lower case, and what a path cannot hold escaped.
fn as_go_writes(raw: &str) -> String {
    let (scheme, rest) = raw.split_once(':').unwrap_or(("", raw));
    let mut out = format!("{}:", scheme.to_ascii_lowercase());
    let mut query = false;
    for c in rest.chars() {
        query = c != '#' && (query || c == '?');
        if !query && (!c.is_ascii() || " \"<>\\^`{|}".contains(c)) {
            for b in c.encode_utf8(&mut [0; 4]).bytes() {
                out.push_str(&format!("%{b:02X}"));
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// The media type of a Content-Type header, or "" when it names none.
pub fn media_type(header: &str) -> String {
    let media = header.split(';').next().unwrap_or("").trim().to_lowercase();
    let token = |t: &str| !t.is_empty() && t.bytes().all(|c| c.is_ascii_graphic() && !b"()<>@,;:\\\"/[]?=".contains(&c));
    let valid = match media.split_once('/') {
        Some((main, sub)) => token(main) && token(sub),
        None => token(&media),
    };
    if valid { media } else { String::new() }
}

pub fn textual(media: &str) -> bool {
    media.is_empty()
        || media.starts_with("text/")
        || matches!(media, "application/json" | "application/xml" | "application/xhtml+xml" | "application/javascript")
        || media.ends_with("+json")
        || media.ends_with("+xml")
}

/// The rules that hold before any connection: length, scheme, credentials in the URL, and the request's domain
/// lists.
pub fn check_url(raw: &str, config: &FetchConfig) -> Result<(), FetchError> {
    if raw.len() > MAX_FETCH_URL {
        return Err("url_too_long");
    }
    let parsed = go_url::parse(raw).ok_or("invalid_tool_input")?;
    let host = parsed.hostname().to_lowercase();
    if host.is_empty() {
        return Err("invalid_tool_input");
    }
    if parsed.user {
        return Err("url_not_allowed");
    }
    if !config.allowed.is_empty() && !in_domains(&host, &config.allowed) || in_domains(&host, &config.blocked) {
        return Err("url_not_allowed");
    }
    // The call reads the URL by other rules. The lists must hold for the host that it connects to.
    let connected = url::Url::parse(raw).ok().and_then(|u| u.host_str().map(|h| h.trim_matches(['[', ']']).to_owned()));
    let connected = connected.ok_or("invalid_tool_input")?;
    let same = connected == host || connected.parse::<IpAddr>().is_ok_and(|ip| host.parse() == Ok(ip));
    if !same && (host.is_ascii() || in_domains(&connected, &config.blocked)) {
        return Err("invalid_tool_input");
    }
    Ok(())
}

/// Whether host is one of the domains or a subdomain of one.
fn in_domains(host: &str, domains: &[String]) -> bool {
    domains.iter().any(|domain| {
        let domain = domain.trim().to_lowercase();
        let domain = domain.split('/').next().unwrap_or("");
        !domain.is_empty() && (host == domain || host.strip_suffix(domain).is_some_and(|rest| rest.ends_with('.')))
    })
}

#[cfg(test)]
thread_local! {
    /// A test that calls a server on this machine sets it.
    pub(crate) static ALLOW_LOCAL: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// The check of each address that a client connects to whose URL comes from a request: the web fetch tool and the
/// MCP connector. It sees what a name resolved to, so a name that points inside is refused too.
pub(super) fn public_only(address: SocketAddr) -> bool {
    #[cfg(test)]
    if ALLOW_LOCAL.get() {
        return true;
    }
    public_ip(address.ip())
}

pub fn public_ip(ip: IpAddr) -> bool {
    let shared = |ip: Ipv4Addr| ip.octets()[0] == 100 && ip.octets()[1] & 0xc0 == 64;
    match ip.to_canonical() {
        IpAddr::V4(ip) => {
            !(ip.is_loopback()
                || ip.is_private()
                || ip.is_unspecified()
                || ip.is_multicast()
                || ip.is_link_local()
                || shared(ip)
                || ip.octets()[0] == 0
                || ip.octets()[0] >= 240)
        }
        IpAddr::V6(ip) => {
            // A gateway forwards these to the IPv4 address that they carry: NAT64 at the end, 6to4 behind its prefix.
            let carried = match ip.segments() {
                [0x64, 0xff9b, 0, 0, 0, 0, high, low] | [0x2002, high, low, ..] => {
                    Some(Ipv4Addr::from(u32::from(high) << 16 | u32::from(low)))
                }
                _ => None,
            };
            !(ip.is_loopback() || ip.is_unique_local() || ip.is_unspecified() || ip.is_multicast() || ip.is_unicast_link_local())
                && carried.is_none_or(|ip| public_ip(ip.into()))
        }
    }
}

fn expression(pattern: &str) -> Regex {
    Regex::new(pattern).expect("a valid expression")
}

/// A page reduced to the text a reader sees, and its title. It is not an HTML parser: scripts, styles and tags go,
/// block tags become line breaks.
pub fn html_to_text(page: &str) -> (String, String) {
    static EXPRESSIONS: LazyLock<[Regex; 6]> = LazyLock::new(|| {
        [
            concat!(
                r"(?is)<(script|style|noscript|template|svg|head)(?-u:\b).*?",
                r"</(script|style|noscript|template|svg|head)[\t\n\x0c\r ]*>|<!--.*?-->",
            ),
            r"(?is)<title[^>]*>(.*?)</title>",
            r"(?i)</?(p|div|br|li|ul|ol|tr|table|section|article|header|footer|h[1-6]|pre|blockquote)(?-u:\b)[^>]*>",
            r"(?s)<[^>]*>",
            r"[ \t\r\x0c\x0b]+",
            r"\n[\t\n\x0c\r ]*\n+",
        ]
        .map(expression)
    });
    let [drop, title_tag, block, tag, spaces, newlines] = &*EXPRESSIONS;
    let title = title_tag.captures(page).map_or_else(String::new, |m| unescape(&tag.replace_all(&m[1], "")).trim().to_owned());
    let page = drop.replace_all(page, " ");
    let page = block.replace_all(&page, "\n");
    let page = unescape(&tag.replace_all(&page, ""));
    let page = spaces.replace_all(&page, " ");
    let lines: Vec<&str> = page.split('\n').map(str::trim).collect();
    let text = newlines.replace_all(&lines.join("\n"), "\n\n").trim().to_owned();
    (text, title)
}

impl Fetched {
    pub(super) fn model_text(&self) -> String {
        let title = if self.title.is_empty() { String::new() } else { format!("Title: {}\n", self.title) };
        format!("{title}URL: {}\n\n{}", self.url, self.text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_server::serve;

    #[test]
    fn only_public_addresses_and_listed_domains_pass() {
        for (ip, public) in [
            ("8.8.8.8", true),
            ("1.1.1.1", true),
            ("2606:4700::1111", true),
            ("127.0.0.1", false),
            ("::1", false),
            ("10.0.0.5", false),
            ("192.168.1.1", false),
            ("172.16.0.1", false),
            ("169.254.169.254", false),
            ("100.64.0.1", false),
            ("0.0.0.0", false),
            ("224.0.0.1", false),
            ("fe80::1", false),
            ("fd00::1", false),
            ("::ffff:127.0.0.1", false),
            ("64:ff9b::8.8.8.8", true),
            ("64:ff9b::10.0.0.5", false),
            ("64:ff9b::7f00:1", false),
            ("2002:808:808::1", true),
            ("2002:a00:5::1", false),
        ] {
            assert_eq!(public_ip(ip.parse().unwrap()), public, "{ip}");
        }
        let config = FetchConfig { allowed: vec!["example.com".into()], blocked: vec!["bad.example.com".into()], ..Default::default() };
        let long = format!("https://example.com/{}", "a".repeat(250));
        for (url, want) in [
            ("https://example.com/a", Ok(())),
            ("https://docs.example.com:8443/a", Ok(())),
            ("https://evil.com/a", Err("url_not_allowed")),
            ("https://bad.example.com/a", Err("url_not_allowed")),
            ("https://u:p@example.com/a", Err("url_not_allowed")),
            (r"https://example.com\@evil.com/a", Err("invalid_tool_input")),
            ("ftp://example.com/a", Err("invalid_tool_input")),
            ("http:example.com", Err("invalid_tool_input")),
            ("not a url", Err("invalid_tool_input")),
            (&long, Err("url_too_long")),
        ] {
            assert_eq!(check_url(url, &config), want, "{url}");
        }
        assert_eq!(check_url("http://127.1/", &FetchConfig::default()), Err("invalid_tool_input"));
    }

    #[test]
    fn a_page_becomes_its_text() {
        let (text, title) = html_to_text(
            "<html><head><title> A &amp; B </title><style>p{}</style></head>\n<body><script>var x=1;</script><h1>Head</h1>\
             <p>One &lt;two&gt; &notit; &#x80;</p><!-- hidden --><p>Three<br>four</p></body></html>",
        );
        assert_eq!(title, "A & B");
        assert_eq!(text, "Head\n\nOne <two> ¬it; €\n\nThree\nfour");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_page_is_fetched_within_the_rules() {
        let server = serve(|request| match request.path.as_str() {
            "/page" => (
                200,
                vec![("Content-Type", "text/html; charset=utf-8".into())],
                format!("<head><title>T</title></head><p>hello</p>{}", "x".repeat(100)),
            ),
            "/json" => (200, vec![("Content-Type", "application/json".into())], r#"{"a":1}"#.into()),
            "/pdf" => (200, vec![("Content-Type", "application/pdf".into())], String::new()),
            "/moved" => (302, vec![("Location", "/json".into())], String::new()),
            "/loop" => (302, vec![("Location", "/loop".into())], String::new()),
            _ => (404, vec![], String::new()),
        })
        .await;
        let at = |path: &str| format!("{}{path}", server.url);
        let plain = FetchConfig::default();
        assert_eq!(fetch(&at("/page"), &plain).await.unwrap_err(), "url_not_allowed", "a model fetched an address on this machine");
        ALLOW_LOCAL.set(true);
        let page = fetch(&at("/page"), &plain).await.unwrap();
        assert!(page.title == "T" && page.text.starts_with("hello"), "{page:?}");
        assert_eq!(fetch(&at("/page"), &FetchConfig { max_tokens: 2, ..Default::default() }).await.unwrap().text.chars().count(), 8);
        let moved = fetch(&at("/moved"), &plain).await.unwrap();
        assert_eq!((moved.url.as_str(), moved.text.as_str()), (at("/json").as_str(), r#"{"a":1}"#));
        for (path, code) in [("/pdf", "unsupported_content_type"), ("/gone", "url_not_accessible"), ("/loop", "url_not_accessible")] {
            assert_eq!(fetch(&at(path), &plain).await.unwrap_err(), code, "{path}");
        }
        ALLOW_LOCAL.set(false);
    }
}
