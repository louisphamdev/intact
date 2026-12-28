//! Finds the handler of a request with the rules of Go's ServeMux.

use hyper::Method;

/// What a path leads to.
#[derive(Debug, PartialEq)]
pub enum Found<R> {
    Route(R, Vec<(&'static str, String)>),
    /// The same path, written in its clean form.
    Redirect(String),
    /// The path exists with these methods only.
    Methods(String),
    Nothing,
}

/// A pattern is "METHOD /path" or "/path" for every method. `{name}` is one segment, `{name...}` is the rest,
/// and `{$}` is the end of the path. GET serves HEAD too.
pub fn find<'t, R>(routes: &'t [R], pattern: impl Fn(&R) -> &'static str, method: &Method, raw_path: &str) -> Found<&'t R> {
    let path = clean(raw_path);
    let method = if *method == Method::HEAD { "GET" } else { method.as_str() };
    let best = |path: &str| {
        let matching = routes.iter().filter_map(|r| {
            let (wanted, pattern) = split(pattern(r));
            if !wanted.is_empty() && wanted != method {
                return None;
            }
            let (rank, vars) = matches(pattern, path)?;
            Some(((wanted.is_empty(), rank), r, vars))
        });
        matching.min_by(|a, b| a.0.cmp(&b.0))
    };
    let found = best(&path);
    if found.is_none() && !path.ends_with('/') && best(&format!("{path}/")).is_some() {
        return Found::Redirect(format!("{path}/"));
    }
    if path != raw_path {
        return Found::Redirect(path);
    }
    if let Some((_, route, vars)) = found {
        return Found::Route(route, vars);
    }
    let mut methods: Vec<&str> =
        routes.iter().map(|r| split(pattern(r))).filter(|(_, p)| matches(p, &path).is_some()).map(|(m, _)| m).collect();
    if methods.contains(&"GET") {
        methods.push("HEAD");
    }
    methods.sort_unstable();
    methods.dedup();
    if methods.is_empty() { Found::Nothing } else { Found::Methods(methods.join(", ")) }
}

fn split(pattern: &'static str) -> (&'static str, &'static str) {
    pattern.split_once(' ').unwrap_or(("", pattern))
}

type Vars = Vec<(&'static str, String)>;

/// The values of the wildcards, and a rank: a literal segment wins over `{name}`, and that over `{name...}`.
fn matches(pattern: &'static str, path: &str) -> Option<(Vec<u8>, Vars)> {
    let (mut rank, mut vars) = (Vec::new(), Vec::new());
    let mut rest = path;
    for segment in pattern[1..].split('/') {
        rest = rest.strip_prefix('/')?;
        if let Some(name) = segment.strip_prefix('{').and_then(|s| s.strip_suffix("...}")) {
            rank.push(2);
            vars.push((name, decode(rest)));
            return Some((rank, vars));
        }
        let end = rest.find('/').unwrap_or(rest.len());
        let value = decode(&rest[..end]);
        rest = &rest[end..];
        match segment.strip_prefix('{').and_then(|s| s.strip_suffix('}')) {
            Some("$") if value.is_empty() => rank.push(0),
            Some("$") => return None,
            Some(_) if value.is_empty() => return None,
            Some(name) => {
                rank.push(1);
                vars.push((name, value));
            }
            None if segment == value => rank.push(0),
            None => return None,
        }
    }
    rest.is_empty().then_some((rank, vars))
}

/// The text without its percent escapes. Bytes that are no UTF-8 become U+FFFD.
pub fn decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let escaped = bytes[i..]
            .strip_prefix(b"%")
            .and_then(|rest| std::str::from_utf8(rest.get(..2)?).ok())
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        out.push(escaped.unwrap_or(bytes[i]));
        i += if escaped.is_some() { 3 } else { 1 };
    }
    String::from_utf8(out).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

/// Go's `cleanPath`: no empty segment and no `.` or `..`, and the last slash stays.
fn clean(path: &str) -> String {
    let mut kept: Vec<&str> = Vec::new();
    for segment in path.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                kept.pop();
            }
            _ => kept.push(segment),
        }
    }
    let slash = if path.ends_with('/') && !kept.is_empty() { "/" } else { "" };
    format!("/{}{slash}", kept.join("/"))
}

/// Removes the repeats of a leading /v1 segment. The base URL that intact shows ends in /v1, and Anthropic
/// clients add /v1 themselves.
pub fn collapse_v1(mut path: &str) -> &str {
    while path.starts_with("/v1/v1/") || path == "/v1/v1" {
        path = &path["/v1".len()..];
    }
    path
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_path_finds_its_handler_as_in_go() {
        let routes = [
            "GET /v1/models",
            "GET /v1/models/{model...}",
            "/v1/{path...}",
            "POST /oauth/github/poll",
            "POST /oauth/{provider}/poll",
            "GET /keys/{id}/usage",
            "GET /keys",
            "POST /keys",
            "GET /{$}",
        ];
        let route =
            |i: usize, vars: &[(&'static str, &str)]| Found::Route(&routes[i], vars.iter().map(|(k, v)| (*k, (*v).to_owned())).collect());
        for (method, path, want) in [
            (Method::GET, "/v1/models", route(0, &[])),
            (Method::HEAD, "/v1/models", route(0, &[])),
            (Method::POST, "/v1/models", route(2, &[("path", "models")])),
            (Method::GET, "/v1/models/a%2Fb/c", route(1, &[("model", "a/b/c")])),
            (Method::GET, "/v1/chat/completions", route(2, &[("path", "chat/completions")])),
            (Method::GET, "/v1/", route(2, &[("path", "")])),
            (Method::GET, "/v1", Found::Redirect("/v1/".into())),
            (Method::POST, "/v1//chat/../x", Found::Redirect("/v1/x".into())),
            (Method::POST, "/oauth/github/poll", route(3, &[])),
            (Method::POST, "/oauth/kiro/poll", route(4, &[("provider", "kiro")])),
            (Method::GET, "/keys/a%20b/usage", route(5, &[("id", "a b")])),
            (Method::GET, "/keys//usage", Found::Redirect("/keys/usage".into())),
            (Method::DELETE, "/keys", Found::Methods("GET, HEAD, POST".into())),
            (Method::GET, "/", route(8, &[])),
            (Method::GET, "/nothing", Found::Nothing),
            (Method::GET, "/keys/", Found::Nothing),
        ] {
            assert_eq!(find(&routes, |r| r, &method, path), want, "{method} {path}");
        }
        assert_eq!(collapse_v1("/v1/v1/v1/messages"), "/v1/messages");
        assert_eq!(collapse_v1("/v1/v1x"), "/v1/v1x");
    }
}
