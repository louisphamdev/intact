//! The part of Go's `url.Parse` that tells whether a text is an http(s) URL with a host. The `url` crate reads
//! more texts as such (`http:host`, `http:///host`), so a def that Go refuses would pass.

/// `url.Parse` succeeds, the scheme is http or https, and the host is not empty.
pub fn http_url(text: &str) -> bool {
    parse(text).is_some_and(|url| !url.host.is_empty())
}

pub(crate) struct GoUrl {
    /// Whether it names a user.
    pub user: bool,
    /// The host and the port, as written.
    host: String,
}

impl GoUrl {
    /// `URL.Hostname()`: the host without its port, brackets and `%XX`.
    pub fn hostname(&self) -> String {
        let host = match self.host.rfind(':') {
            Some(colon) if port(&self.host[colon..]) => &self.host[..colon],
            _ => &self.host,
        };
        let host = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')).unwrap_or(host);
        let bytes = host.as_bytes();
        let mut out = Vec::with_capacity(bytes.len());
        let mut i = 0;
        while i < bytes.len() {
            let escaped = (bytes[i] == b'%').then(|| host.get(i + 1..i + 3).and_then(|h| u8::from_str_radix(h, 16).ok())).flatten();
            out.push(escaped.unwrap_or(bytes[i]));
            i += if escaped.is_some() { 3 } else { 1 };
        }
        String::from_utf8_lossy(&out).into_owned()
    }
}

/// `url.Parse` of an http or https URL; `None` when Go refuses it or the scheme is another one. A URL without
/// `//` has an empty host.
pub(crate) fn parse(text: &str) -> Option<GoUrl> {
    let (url, fragment) = text.split_once('#').unwrap_or((text, ""));
    if url.bytes().any(|b| b < b' ' || b == 0x7f) {
        return None;
    }
    let (scheme, rest) = url.split_once(':')?;
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return None;
    }
    let rest = match rest.strip_suffix('?') {
        Some(cut) if !cut.contains('?') => cut,
        _ => rest.split_once('?').map_or(rest, |(path, _)| path),
    };
    let mut url = GoUrl { user: false, host: String::new() };
    let Some(authority) = rest.strip_prefix("//") else {
        return (!rest.starts_with('/') || escapes(rest) && escapes(fragment)).then_some(url);
    };
    let (authority, path) = authority.split_at(authority.find('/').unwrap_or(authority.len()));
    let host = match authority.rsplit_once('@') {
        None => authority,
        Some((user, host)) => {
            let allowed = |c: char| c.is_ascii_alphanumeric() || "-._:~!$&'()*+,;=%@".contains(c);
            if !user.chars().all(allowed) || !escapes(user) {
                return None;
            }
            url.user = true;
            host
        }
    };
    if !parse_host(host) || !escapes(path) || !escapes(fragment) {
        return None;
    }
    url.host = host.to_owned();
    Some(url)
}

/// Each `%` starts two hex digits.
fn escapes(text: &str) -> bool {
    let b = text.as_bytes();
    (0..b.len()).all(|i| b[i] != b'%' || b.get(i + 1..i + 3).is_some_and(|h| h.iter().all(u8::is_ascii_hexdigit)))
}

/// A host may hold these, and `%XX` only for a byte that is not ASCII, or `%25`.
fn host_text(text: &str) -> bool {
    let b = text.as_bytes();
    escapes(text)
        && (0..b.len()).all(|i| match b[i] {
            b'%' => matches!(b[i + 1], b'8'..=b'9' | b'a'..=b'f' | b'A'..=b'F') || &b[i + 1..i + 3] == b"25",
            c => c >= 0x80 || c.is_ascii_alphanumeric() || b"!\"$&'()*+,-.:;<=>[]_~".contains(&c),
        })
}

fn port(text: &str) -> bool {
    text.is_empty() || text.strip_prefix(':').is_some_and(|digits| digits.bytes().all(|c| c.is_ascii_digit()))
}

/// Whether the host is valid.
fn parse_host(host: &str) -> bool {
    match host.rfind('[') {
        Some(0) => {
            let Some(close) = host.rfind(']') else { return false };
            let (inner, after) = (&host[1..close], &host[close + 1..]);
            if !port(after) {
                return false;
            }
            let address = match inner.find("%25") {
                Some(zone) => {
                    let (address, zone) = inner.split_at(zone);
                    // A zone may also escape a space and every byte that a host holds as it is.
                    if !host_text(address) || !escapes(zone) || zone.len() == 3 {
                        return false;
                    }
                    address
                }
                None => inner,
            };
            address.parse::<std::net::Ipv6Addr>().is_ok()
        }
        Some(_) => false,
        None => {
            // Go accepts more than one colon here for a module of go 1.25 (GODEBUG urlstrictcolons=0).
            if let Some(colon) = host.rfind(':')
                && !port(&host[colon..])
            {
                return false;
            }
            host_text(host)
        }
    }
}
