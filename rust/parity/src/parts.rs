//! The packages of `intact_parts`; `cmd/parity/parts.go` holds the Go side and the random inputs.

use std::io::Read;

use intact_core::gojson;
use intact_parts::{agsecret, auth, block_on, filter, oauth, provider, servertools, usage, websearch};
use serde_json::{Map, Value, json};

use super::Function;

pub const FUNCTIONS: &[Function] = &[
    ("provider.Normalize", |a| {
        provider::set_declared([]);
        let mut def = def(&a[0]);
        match def.normalize() {
            Err(err) => json!({"error": err}),
            Ok(()) => json!({"ok": serde_json::to_value(&def).expect("a definition"), "provider": shown(&def.provider())}),
        }
    }),
    ("provider.Provider", |a| shown(&def(&a[0]).provider())),
    ("provider.httpURL", |a| provider::http_url(text(&a[0])).into()),
    ("provider.Lookup", |a| {
        provider::set_declared(list(&a[0]).iter().map(def));
        let (id, ua) = (text(&a[1]), text(&a[2]));
        let found = provider::lookup(id);
        let ok = found.is_some();
        let p = found.unwrap_or_default();
        let out = json!({"ok": ok, "provider": shown(&p), "bifrost": p.bifrost(ua), "builtin": provider::builtin(id),
            "base": provider::base(id), "ids": provider::ids(), "bifrostIds": provider::bifrost_provider_ids(),
            "account": p.with_account(ua)});
        provider::set_declared([]);
        out
    }),
    ("provider.GenericAPI", |a| shown(&provider::generic_api(text(&a[0]), text(&a[1]), text(&a[2])))),
    ("filter.Compile", |a| match filter::compile(text(&a[0]), text(&a[1])) {
        Err(err) => rule_error(&err),
        Ok(rule) => json!({"pattern": rule.pattern, "headers": filter::headers(std::slice::from_ref(&rule)).len()}),
    }),
    ("filter.System", |a| match filter::compile(filter::SYSTEM, text(&a[0])) {
        Err(err) => rule_error(&err),
        Ok(rule) => applied(text(&a[1]), &[rule]),
    }),
    ("filter.Apply", |a| {
        let rules: Result<Vec<_>, _> = list(&a[0]).iter().map(|r| filter::compile(text(&r[0]), text(&r[1]))).collect();
        match rules {
            Err(err) => rule_error(&err),
            Ok(rules) => applied(text(&a[1]), &rules),
        }
    }),
    ("filter.SystemTexts", |a| filter::system_texts(text(&a[0]).as_bytes()).into()),
    ("usage.Parse", |a| {
        let c = usage::parse(text(&a[0]).as_bytes());
        json!([c.model, c.input_tokens, c.output_tokens, c.cached_tokens, c.found])
    }),
    ("auth.ValidateSecret", |a| {
        let code = auth::totp_code_at(text(&a[0]), int(&a[1]));
        match auth::validate_secret(text(&a[0])) {
            Err(err) => json!({"error": err, "code": code}),
            Ok(()) => json!({"code": code}),
        }
    }),
    ("auth.MatchStep", |a| auth::Config::new(text(&a[0]), "", b"k", 1).check_code_at(text(&a[1]), int(&a[2])).into()),
    ("auth.CheckCode", |a| {
        let config = auth::Config::new(text(&a[0]), "", b"k", 1);
        list(&a[1]).iter().map(|t| Value::from(config.check_code_at(text(&t[0]), int(&t[1])))).collect()
    }),
    ("auth.Session", |a| {
        let (key, token, now, ttl) = (text(&a[0]).as_bytes(), text(&a[1]), int(&a[2]), int(&a[3]));
        let config = auth::Config::new("", "", key, ttl);
        let id = config.device_id(token);
        json!({"signed": config.issue_session_at(now - ttl), "valid": config.valid_session_at(token, now),
            "device": [id.as_deref().unwrap_or(""), id.is_some()]})
    }),
    ("auth.CheckAPIToken", |a| auth::Config::new("", text(&a[0]), b"k", 1).check_api_token(text(&a[1])).into()),
    ("oauth.Refresh", |a| {
        // The default time is the Unix epoch, so the expiry reads as the lifetime.
        match oauth::token(text(&a[0]).as_bytes(), Default::default()) {
            Ok(t) => json!([t.access_token, t.refresh_token, t.expires_at.as_second()]),
            Err(err) if err.starts_with("decode token response:") => json!({"error": "decode token response:"}),
            Err(err) => json!({"error": err}),
        }
    }),
    ("websearch.Hosted", |a| {
        let body = text(&a[0]).as_bytes();
        json!([websearch::hosted(body), websearch::query(body)])
    }),
    ("websearch.IsHostedTool", |a| websearch::is_hosted_tool(&a[0]).into()),
    ("websearch.Rewrite", |a| {
        let results: Vec<websearch::Result> = list(&a[2])
            .iter()
            .map(|r| {
                let field = |name: &str| text(&r[name]).to_owned();
                websearch::Result { title: field("Title"), url: field("URL"), snippet: field("Snippet"), age: field("Age") }
            })
            .collect();
        match websearch::rewrite(text(&a[0]).as_bytes(), text(&a[1]), &results, text(&a[3])) {
            Ok(out) => string(out),
            Err(_) => "error".into(),
        }
    }),
    ("websearch.Search", |a| {
        let config = websearch::Config { provider: text(&a[0]).to_owned(), count: int(&a[2]), ..Default::default() };
        match websearch::results(&config.provider, text(&a[1]).as_bytes(), config.effective_count()) {
            Ok(found) => found.iter().map(|f| json!([f.title, f.url, f.snippet, f.age])).collect(),
            Err(err) if err.starts_with("searxng found nothing") => json!({"error": err}),
            Err(_) => json!({"error": "decode"}),
        }
    }),
    ("agsecret.FromScript", |a| agsecret::from_script(text(&a[0]).as_bytes()).unwrap_or_default().into()),
    ("agsecret.newestPackage", |a| agsecret::newest_package(text(&a[0])).into()),
    ("agsecret.newer", |a| agsecret::newer(text(&a[0]), text(&a[1])).into()),
    ("agsecret.FromDeb", |a| {
        let hex = text(&a[0]).as_bytes();
        let digit = |b: u8| (b as char).to_digit(16).expect("a hex digit") as u8;
        let raw: Vec<u8> = hex.chunks(2).map(|pair| digit(pair[0]) << 4 | digit(pair[1])).collect();
        match agsecret::from_deb(Read::take(raw.as_slice(), u64::MAX)) {
            Ok(secret) => secret.into(),
            Err(err) => {
                let known = if err.starts_with("data.tar.xz:") {
                    "data.tar.xz:"
                } else if err.starts_with("read ") || err.starts_with("the package has no resources") {
                    "no script read"
                } else {
                    &err
                };
                json!({"error": known})
            }
        }
    }),
    ("servertools.Wants", |a| {
        let body = text(&a[0]).as_bytes();
        let (out, dropped) = servertools::fill_client_tools(body);
        json!({"wants": servertools::wants(body), "body": string(out.unwrap_or_else(|| body.to_vec())), "dropped": dropped.join("|")})
    }),
    ("servertools.MessageSSE", |a| string(servertools::message_sse(&a[0]))),
    ("servertools.htmlToText", |a| {
        let (plain, title) = servertools::html_to_text(text(&a[0]));
        json!([plain, title])
    }),
    ("servertools.checkURL", |a| {
        let domains = |v: &Value| list(v).iter().map(|d| text(d).to_owned()).collect();
        let config = servertools::FetchConfig { allowed: domains(&a[1]), blocked: domains(&a[2]), ..Default::default() };
        servertools::check_url(text(&a[0]), &config).err().unwrap_or("").into()
    }),
    ("servertools.publicIP", |a| text(&a[0]).parse().is_ok_and(servertools::public_ip).into()),
    ("servertools.textual", |a| {
        let media = servertools::media_type(text(&a[0]));
        json!([media, servertools::textual(&media)])
    }),
    ("servertools.search", |a| {
        let items: Vec<_> = list(&a[0]).iter().map(servertools::searchable_of).collect();
        let search = if a[3] == true { servertools::regex_search } else { servertools::bm25_search };
        match search(&items, text(&a[1]), int(&a[2]) as usize) {
            Err(err) => json!({"error": err.split(':').next()}),
            Ok(hits) => json!({"texts": items.iter().map(|i| i.text.as_str()).collect::<Vec<_>>(), "hits": hits.join("|")}),
        }
    }),
    ("servertools.Plan", |a| block_on(plan(a))),
];

fn text(v: &Value) -> &str {
    v.as_str().unwrap_or("")
}

// The numbers of a line are read as floats.
fn int(v: &Value) -> i64 {
    v.as_f64().unwrap_or(0.0) as i64
}

fn list(v: &Value) -> &[Value] {
    v.as_array().map_or(&[], Vec::as_slice)
}

fn string(bytes: Vec<u8>) -> Value {
    String::from_utf8_lossy(&bytes).into_owned().into()
}

fn def(v: &Value) -> provider::Def {
    serde_json::from_value(v.clone()).expect("a definition")
}

/// A provider without its empty fields, as `ptProvider` writes it.
fn shown(p: &provider::Provider) -> Value {
    let Value::Object(mut all) = serde_json::to_value(p).expect("a provider") else { return Value::Null };
    all.retain(|_, v| {
        !(v.is_null()
            || *v == false
            || v.as_str() == Some("")
            || v.as_array().is_some_and(Vec::is_empty)
            || v.as_object().is_some_and(Map::is_empty))
    });
    all.into()
}

fn rule_error(err: &str) -> Value {
    json!({"error": if err.starts_with("bad expression:") { "bad expression:" } else { err }})
}

fn applied(body: &str, rules: &[filter::Rule]) -> Value {
    let out = filter::apply(body.as_bytes(), rules);
    json!({"changed": out.is_some(), "body": string(out.unwrap_or_else(|| body.as_bytes().to_vec()))})
}

async fn plan(a: &[Value]) -> Value {
    let mut p = match servertools::Plan::prepare(text(&a[0]).as_bytes()).await {
        Ok(p) => p,
        Err(err) => return json!({"error": err.message}),
    };
    let mut out = vec![Value::from(p.stream), string(p.request())];
    if let [call, result] = list(&a[2]) {
        p.preface(call.clone(), result.clone(), 2);
    }
    for answer in list(&a[1]) {
        match p.advance(text(answer).as_bytes()).await {
            Err(_) => out.push("not JSON".into()),
            Ok(servertools::Step::Next(next)) => {
                out.push(without_ids(&next));
                continue;
            }
            Ok(servertools::Step::Final(message)) => out.push(without_ids(&gojson::marshal(&message))),
        }
        break;
    }
    out.into()
}

/// The ids that intact makes are random: each becomes its prefix and X.
fn without_ids(json: &[u8]) -> Value {
    let mut text = String::from_utf8_lossy(json).into_owned();
    for prefix in ["srvtoolu_", "mcptoolu_"] {
        let mut from = 0;
        while let Some(at) = text[from..].find(prefix) {
            let start = from + at + prefix.len();
            if text.as_bytes().get(start..start + 24).is_some_and(|id| id.iter().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))) {
                text.replace_range(start..start + 24, "X");
            }
            from = start;
        }
    }
    // The text after it is the one of each regexp engine.
    const REGEXP: &str = "error parsing regexp: ";
    let mut from = 0;
    while let Some(at) = text[from..].find(REGEXP) {
        let start = from + at + REGEXP.len();
        let mut escaped = false;
        let end = text[start..].find(|c| {
            let quote = c == '"' && !escaped;
            escaped = c == '\\' && !escaped;
            quote
        });
        text.replace_range(start..end.map_or(text.len(), |end| start + end), "X");
        from = start;
    }
    text.into()
}
