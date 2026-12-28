//! The alerts go to the channels that the owner declares: what intact did on its own (a rule added, a model or an
//! account switched off), what it could not fix, and a review that stopped. A channel is a type and the fields of that
//! type, so a new kind of channel is a new entry in `TYPES`.

use std::collections::{BTreeMap, HashMap};
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::task::JoinSet;
use tokio::time::Instant;
use url::{Host, Url};

use super::Api;
use super::http::{Req, Writer};
use super::profiles::read_object;
use super::router::decode;
use intact_core::gojson::{self, null_is_zero};
use intact_core::net::{Allowed, Call, Client};
use intact_core::util::{Mutex, head, rfc3339};
use intact_core::{log, object};
use intact_parts::provider;
use intact_store::NotifyChannel;

/// The error review acted.
pub const EVENT_ERROR_ACTION: &str = "error.action";
/// The error review could not fix a group.
pub const EVENT_ERROR_UNRESOLVED: &str = "error.unresolved";
/// A group of errors grew fast.
pub const EVENT_ERROR_BURST: &str = "error.burst";
/// The drift review blacklisted a field.
pub const EVENT_DRIFT_ACTION: &str = "drift.action";
/// The model of a review failed; the review waits.
pub const EVENT_REVIEW_PAUSED: &str = "review.paused";
/// An account's sign-in no longer works.
pub const EVENT_ACCOUNT_AUTH: &str = "account.auth";
const EVENT_TEST: &str = "test";

#[derive(Serialize)]
struct Event {
    id: &'static str,
    label: &'static str,
}

static EVENTS: [Event; 6] = [
    Event { id: EVENT_ERROR_ACTION, label: "The error review acted: a rule added, a model or an account switched off" },
    Event { id: EVENT_ERROR_UNRESOLVED, label: "The error review could not fix a group of errors" },
    Event { id: EVENT_ERROR_BURST, label: "A group of errors grew fast" },
    Event { id: EVENT_DRIFT_ACTION, label: "The drift review blacklisted a field" },
    Event { id: EVENT_REVIEW_PAUSED, label: "A review stopped: its model cannot be reached" },
    Event { id: EVENT_ACCOUNT_AUTH, label: "An account's sign-in stopped working" },
];

/// One field of a channel type.
#[derive(Serialize, Clone, Copy)]
struct Field {
    id: &'static str,
    label: &'static str,
    #[serde(skip_serializing_if = "str::is_empty")]
    help: &'static str,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    required: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    secret: bool,
    /// "int" or "url".
    #[serde(skip_serializing_if = "str::is_empty")]
    pattern: &'static str,
}

#[derive(Serialize)]
struct ChannelType {
    id: &'static str,
    name: &'static str,
    fields: &'static [Field],
}

const FIELD: Field = Field { id: "", label: "", help: "", required: false, secret: false, pattern: "" };
const LINK: Field = Field {
    id: "link",
    label: "Dashboard address",
    pattern: "url",
    help: "Alerts link back here, such as https://intact.example. Empty: no link.",
    ..FIELD
};
const TELEGRAM: &str = "telegram";
const WEBHOOK: &str = "webhook";

static TYPES: [ChannelType; 2] = [
    ChannelType {
        id: TELEGRAM,
        name: "Telegram",
        fields: &[
            Field {
                id: "botToken",
                label: "Bot token",
                required: true,
                secret: true,
                help: "From @BotFather. The bot must be a member of the chat.",
                ..FIELD
            },
            Field { id: "chatId", label: "Chat id", required: true, help: "A user, group or channel id, such as -1001234567890.", ..FIELD },
            Field {
                id: "threadId",
                label: "Topic id",
                pattern: "int",
                help: "For a forum group: the topic's message_thread_id. Empty: the general topic.",
                ..FIELD
            },
            LINK,
        ],
    },
    ChannelType {
        id: WEBHOOK,
        name: "Webhook",
        fields: &[
            Field {
                id: "url",
                label: "URL",
                required: true,
                pattern: "url",
                help: r#"intact POSTs {"event","title","lines","at","link"} as JSON."#,
                ..FIELD
            },
            Field { id: "secret", label: "Bearer token", secret: true, help: "Sent as Authorization: Bearer. Optional.", ..FIELD },
            LINK,
        ],
    },
];

fn type_of(id: &str) -> Option<&'static ChannelType> {
    TYPES.iter().find(|t| t.id == id)
}

/// One alert.
#[derive(Clone, Default, Serialize)]
pub struct NotifyMsg {
    pub event: String,
    pub title: String,
    pub lines: Vec<String>,
    pub at: String,
    /// The dashboard page, such as "#/errors".
    #[serde(skip)]
    pub path: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub link: String,
}

type Config = BTreeMap<String, String>;

fn value<'a>(config: &'a Config, id: &str) -> &'a str {
    config.get(id).map_or("", String::as_str)
}

// ---------- Telegram ----------

const TELEGRAM_API: &str = "https://api.telegram.org";

/// The most that Telegram takes is 4096.
const TELEGRAM_TEXT: usize = 4000;

fn escape_html(text: &str) -> String {
    text.replace('&', "&amp;").replace('\'', "&#39;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&#34;")
}

fn telegram_text(m: &NotifyMsg) -> String {
    let mut text = format!("🛡 <b>{}</b>", escape_html(&m.title));
    for line in &m.lines {
        text += &format!("\n{}", escape_html(line));
    }
    if !m.link.is_empty() {
        text += &format!("\n<a href=\"{}\">intact</a>", escape_html(&m.link));
    }
    if text.len() > TELEGRAM_TEXT {
        text = format!("{}…", head(&text, TELEGRAM_TEXT));
    }
    text
}

async fn send_telegram(api: &str, config: &Config, m: &NotifyMsg) -> Result<(), String> {
    #[derive(Deserialize, Default)]
    #[serde(default)]
    struct Refusal {
        #[serde(deserialize_with = "null_is_zero")]
        description: String,
    }
    let text = telegram_text(m);
    let mut form =
        vec![("chat_id", value(config, "chatId")), ("disable_web_page_preview", "true"), ("parse_mode", "HTML"), ("text", &text)];
    if !value(config, "threadId").is_empty() {
        form.push(("message_thread_id", value(config, "threadId")));
    }
    let call = Call::post_form(format!("{api}/bot{}/sendMessage", value(config, "botToken")), &form).within(SEND_LIMIT);
    // The text of the error would carry the token.
    let mut answer = call.send().await.map_err(|_| "telegram unreachable")?;
    let (body, _) = answer.read_some(4096).await;
    if answer.status == 200 {
        return Ok(());
    }
    let refusal: Refusal = gojson::parse_as(&body).unwrap_or_default();
    Err(format!("telegram {}: {}", answer.status, refusal.description))
}

// ---------- webhook ----------

/// An address of this host or of a local network, the metadata endpoint of a cloud (169.254.169.254) included. An
/// IPv4 address that is written as IPv6 is the IPv4 address.
fn internal(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(ip) => {
            ip.is_loopback() || ip.is_private() || ip.is_link_local() || ip.is_unspecified() || ip.octets()[..3] == [224, 0, 0]
        }
        IpAddr::V6(ip) => {
            ip.is_loopback()
                || ip.is_unique_local()
                || ip.is_unicast_link_local()
                || ip.is_unspecified()
                || ip.segments()[0] & 0xff0f == 0xff02
        }
    }
}

/// Whether a webhook may connect to this address. It is asked after the name is resolved, so it sees what
/// `blocked_host` cannot: a public name that points inside.
fn public_only(address: SocketAddr) -> bool {
    !internal(address.ip()) && !address.ip().to_canonical().is_multicast()
}

/// A webhook target that must not be reached, or a webhook would be a way to send a request to an internal service.
fn blocked_host(target: &str) -> bool {
    match Url::parse(target).as_ref().map(Url::host) {
        Ok(Some(Host::Domain(name))) => name.is_empty() || name == "localhost" || name.ends_with(".local"),
        Ok(Some(Host::Ipv4(ip))) => internal(ip.into()),
        Ok(Some(Host::Ipv6(ip))) => internal(ip.into()),
        _ => true,
    }
}

/// The one text for a webhook that did not answer. A refused address, a closed port and a timeout must read the same,
/// or the channel test turns into a port scanner. The cause is left out: it names the URL, which for Slack, Discord,
/// ntfy and n8n IS the credential.
const UNREACHED: &str = "webhook target could not be reached";

async fn send_webhook(allowed: Allowed, config: &Config, m: &NotifyMsg) -> Result<(), String> {
    let target = value(config, "url");
    if blocked_host(target) {
        return Err(UNREACHED.to_owned());
    }
    post_webhook(allowed, target, value(config, "secret"), m).await
}

/// A redirect is an answer and is never followed. Each send has its own client: a connection that is kept open would
/// skip the check of the address.
async fn post_webhook(allowed: Allowed, target: &str, secret: &str, m: &NotifyMsg) -> Result<(), String> {
    let mut call = Call::new(hyper::Method::POST, target).header("Content-Type", "application/json").body(gojson::marshal(m));
    if !secret.is_empty() {
        call = call.bearer(secret);
    } else if let Ok(url) = Url::parse(target)
        && (!url.username().is_empty() || url.password().is_some())
    {
        // Go sends the user of the URL as Basic credentials.
        let pair = format!("{}:{}", decode(url.username()), decode(url.password().unwrap_or("")));
        call = call.header("Authorization", &format!("Basic {}", STANDARD.encode(pair)));
    }
    let call = call.within(Duration::from_secs(15)).no_redirects();
    let answer = Client::new(Some(allowed)).map_err(|_| UNREACHED)?.send(call).await.map_err(|_| UNREACHED)?;
    if answer.status >= 300 { Err(format!("webhook answered {}", answer.status)) } else { Ok(()) }
}

// ---------- sending ----------

const SEND_LIMIT: Duration = Duration::from_secs(20);

/// When each alert key was last sent, so a problem that repeats alerts once per window.
#[derive(Default)]
pub struct Notifier(Mutex<HashMap<String, Instant>>);

impl Notifier {
    /// Whether an alert is due, and notes it as sent. One without a key always is.
    fn due(&self, key: &str, window: Duration) -> bool {
        if key.is_empty() {
            return true;
        }
        let mut last = self.0.lock();
        let due = last.get(key).is_none_or(|at| at.elapsed() >= window);
        if due {
            last.insert(key.to_owned(), Instant::now());
        }
        due
    }
}

impl Api {
    /// Sends an alert to each enabled channel that takes the event, and does not wait for it. A key alerts at most once
    /// per window.
    pub fn notify(self: &Arc<Self>, event: &str, key: &str, window: Duration, m: NotifyMsg) {
        if self.notes.due(key, window) {
            let (api, event) = (self.clone(), event.to_owned());
            tokio::spawn(async move { api.alert(&event, m).await });
        }
    }

    /// The same, for a job that has the time: it returns when the alert is out.
    pub async fn notify_and_wait(self: &Arc<Self>, event: &str, key: &str, window: Duration, m: NotifyMsg) {
        if self.notes.due(key, window) {
            self.alert(event, m).await;
        }
    }

    async fn alert(self: &Arc<Self>, event: &str, mut m: NotifyMsg) {
        m.event = event.to_owned();
        m.at = rfc3339(Timestamp::now());
        let channels = self.store.run(|db| db.list_notify_channels()).await.unwrap_or_default();
        let wants = |c: &NotifyChannel| c.enabled && (c.events.is_empty() || c.events.iter().any(|e| e == event));
        let mut sends = JoinSet::new();
        for channel in channels.into_iter().filter(wants) {
            let (api, m) = (self.clone(), m.clone());
            sends.spawn(async move { api.send_to(&channel, m).await });
        }
        sends.join_all().await;
    }

    async fn send_to(&self, channel: &NotifyChannel, mut m: NotifyMsg) -> Result<(), String> {
        let empty = Config::new();
        let config = channel.config.as_ref().unwrap_or(&empty);
        let site = value(config, LINK.id).trim_end_matches('/');
        if !site.is_empty() {
            m.link = format!("{site}/{}", m.path);
        }
        let sent = match channel.kind.as_str() {
            TELEGRAM => send_telegram(self.overridden(TELEGRAM).as_deref().unwrap_or(TELEGRAM_API), config, &m).await,
            WEBHOOK => send_webhook(public_only, config, &m).await,
            other => return Err(format!("unknown channel type {other}")),
        };
        let failure = sent.as_ref().err().cloned().unwrap_or_default();
        if !failure.is_empty() {
            log!("notify {} ({}): {failure}", channel.name, channel.kind);
        }
        let id = channel.id.clone();
        self.store.run(move |db| db.note_notify_sent(&id, &failure)).await;
        sent
    }
}

// ---------- the routes ----------

/// Stands in for a credential that a caller may not read.
pub const MASKED_VALUE: &str = "••••";

fn mask(secret: &str) -> String {
    match secret.len() {
        0 => String::new(),
        1..=8 => MASKED_VALUE.to_owned(),
        n => format!("{MASKED_VALUE}{}", &secret[secret.ceil_char_boundary(n - 4)..]),
    }
}

/// The channel as a caller may see it.
fn masked(mut c: NotifyChannel) -> NotifyChannel {
    let config = c.config.get_or_insert_default();
    for field in type_of(&c.kind).into_iter().flat_map(|t| t.fields).filter(|f| f.secret) {
        let secret = config.entry(field.id.to_owned()).or_default();
        *secret = mask(secret);
    }
    c
}

/// The value of one field, checked. `stored` is the secret of before, for a caller that sent none or the mask.
fn checked(field: &Field, sent: &str, stored: Option<&str>) -> Result<String, String> {
    let mut value = sent.trim();
    if field.secret && (value.is_empty() || value.starts_with(MASKED_VALUE)) {
        value = stored.unwrap_or("");
    }
    let label = field.label;
    if value.is_empty() {
        return if field.required { Err(format!("{label} is required")) } else { Ok(String::new()) };
    }
    match field.pattern {
        "int" if value.parse::<i64>().is_err() => Err(format!("{label}: a number")),
        "url" if !provider::http_url(value) => Err(format!("{label}: an http(s) address")),
        // A webhook posts to this address, so it must not point inside the host.
        "url" if field.id != LINK.id && blocked_host(value) => Err(format!("{label}: a public address, not a private or loopback one")),
        _ => Ok(value.to_owned()),
    }
}

/// Checks a channel against its type. `old` is the stored channel that it replaces.
fn check_channel(mut c: NotifyChannel, old: Option<NotifyChannel>) -> Result<NotifyChannel, String> {
    let kind = type_of(&c.kind).ok_or("type: one of telegram, webhook")?;
    let sent = c.config.take().unwrap_or_default();
    let old = old.unwrap_or_default();
    let stored = old.config.unwrap_or_default();
    // A secret belongs to the destination that it is sent to. When a field of the destination changes, it must be
    // entered again: a caller could otherwise send the operator's token to an address of their own.
    let same_target = old.kind == c.kind
        && kind.fields.iter().filter(|f| !f.secret && f.id != LINK.id).all(|f| value(&sent, f.id).trim() == value(&stored, f.id));
    let mut config = Config::new();
    for field in kind.fields {
        let secret = same_target.then(|| value(&stored, field.id));
        let value = checked(field, value(&sent, field.id), secret)?;
        if !value.is_empty() {
            config.insert(field.id.to_owned(), value);
        }
    }
    c.config = Some(config);
    let mut events: Vec<String> = Vec::new();
    for event in c.events {
        if EVENTS.iter().any(|known| known.id == event) && !events.contains(&event) {
            events.push(event);
        }
    }
    c.events = events;
    Ok(c)
}

impl Api {
    /// The channels (secrets masked), the channel types and the events.
    pub async fn notify_info(self: &Arc<Self>, _: &mut Req, w: &mut Writer) {
        let Ok(channels) = self.store.run(|db| db.list_notify_channels()).await else {
            return w.error(500, "cannot read channels").await;
        };
        let channels: Vec<_> = channels.into_iter().map(masked).collect();
        w.json(&object! {"channels": channels, "types": TYPES, "events": EVENTS}).await;
    }

    /// Checks a channel against its type and stores it. A secret that is left empty or masked keeps the stored one.
    async fn save_channel(&self, mut c: NotifyChannel) -> Result<NotifyChannel, String> {
        let kind = type_of(&c.kind).ok_or("type: one of telegram, webhook")?;
        c.name = c.name.trim().to_owned();
        if c.name.is_empty() {
            c.name = kind.name.to_owned();
        }
        let mut old = None;
        if !c.id.is_empty() {
            let stored = self.store.run(|db| db.list_notify_channels()).await.unwrap_or_default();
            let found = stored.into_iter().find(|x| x.id == c.id).ok_or("no such channel")?;
            c.created.clone_from(&found.created);
            old = Some(found);
        }
        let c = check_channel(c, old)?;
        self.store.run(move |db| db.save_notify_channel(c)).await.map_err(|err| err.to_string())
    }

    pub async fn put_channel(self: &Arc<Self>, r: &mut Req, w: &mut Writer) {
        let Some(mut c) = read_object::<NotifyChannel>(r, 16 << 10).await else { return w.error(400, "bad json").await };
        if !r.var("id").is_empty() {
            c.id = r.var("id").to_owned();
        }
        match self.save_channel(c).await {
            Ok(saved) => w.json(&masked(saved)).await,
            Err(err) => w.error(400, &err).await,
        }
    }

    pub async fn delete_channel(self: &Arc<Self>, r: &mut Req, w: &mut Writer) {
        let id = r.var("id").to_owned();
        match self.store.run(move |db| db.delete_notify_channel(&id)).await {
            Ok(()) => w.json(&json!({"deleted": r.var("id")})).await,
            Err(_) => w.error(500, "cannot delete").await,
        }
    }

    /// Sends a test alert to one channel and says how it went.
    pub async fn test_channel(self: &Arc<Self>, r: &mut Req, w: &mut Writer) {
        let channels = self.store.run(|db| db.list_notify_channels()).await.unwrap_or_default();
        let Some(channel) = channels.into_iter().find(|c| c.id == r.var("id")) else {
            return w.error(404, "no such channel").await;
        };
        let m = NotifyMsg {
            event: EVENT_TEST.to_owned(),
            title: "Test alert".to_owned(),
            lines: vec!["This channel will receive intact's alerts.".to_owned()],
            at: rfc3339(Timestamp::now()),
            path: "#/alerts".to_owned(),
            link: String::new(),
        };
        match self.send_to(&channel, m).await {
            Ok(()) => w.json(&json!({"sent": true})).await,
            Err(err) => w.error(502, &err).await,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::super::oauth::tests::{api, upstream};
    use super::*;

    fn config<const N: usize>(fields: [(&str, &str); N]) -> Config {
        fields.map(|(id, value)| (id.to_owned(), value.to_owned())).into()
    }

    /// A port that sends this answer to each connection, and how many came. "" never answers.
    async fn port(answer: String) -> (u16, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (port, calls) = (listener.local_addr().unwrap().port(), Arc::new(AtomicUsize::new(0)));
        let seen = calls.clone();
        tokio::spawn(async move {
            let mut open = Vec::new();
            while let Ok((mut stream, _)) = listener.accept().await {
                seen.fetch_add(1, Ordering::SeqCst);
                if !answer.is_empty() {
                    let _ = stream.read(&mut [0; 4096]).await;
                    let _ = stream.write_all(answer.as_bytes()).await;
                }
                open.push(stream);
            }
        });
        (port, calls)
    }

    #[test]
    fn a_webhook_never_points_inside() {
        for target in [
            "http://169.254.169.254/latest/meta-data/",
            "http://127.0.0.1:8080/x",
            "http://localhost/x",
            "http://LOCALHOST/x",
            "http://10.0.0.5/x",
            "http://192.168.1.1/x",
            "http://172.16.0.1/x",
            "http://[::1]/x",
            "http://0.0.0.0/x",
            "http://box.local/x",
            "http://[::ffff:127.0.0.1]/x",
            "http://[fe80::1]/",
            "http://[fc00::1]/",
            "http://[ff02::1]/",
            "http://224.0.0.1/",
            "http://2130706433/",
            "http://0x7f.1/",
            "not a url",
            "",
            "mailto:a@b",
        ] {
            assert!(blocked_host(target), "{target}");
        }
        for target in
            ["https://hooks.slack.com/services/x", "https://example.com/webhook", "http://public.example.org:8443/x", "http://8.8.8.8/"]
        {
            assert!(!blocked_host(target), "{target}");
        }
    }

    #[test]
    fn a_connection_never_goes_inside() {
        for address in [
            "127.0.0.1:80",
            "10.66.66.1:443",
            "169.254.169.254:80",
            "[::1]:80",
            "192.168.1.1:80",
            "172.16.0.1:80",
            "0.0.0.0:80",
            "[fe80::1]:80",
            "[fc00::1]:80",
            "224.0.0.1:80",
            "239.1.1.1:80",
            "[ff05::1]:80",
            "[::ffff:10.0.0.1]:80",
            "[::]:80",
        ] {
            assert!(!public_only(address.parse().unwrap()), "{address}");
        }
        for address in ["93.184.216.34:443", "[2606:2800:220:1:248:1893:25c8:1946]:443"] {
            assert!(public_only(address.parse().unwrap()), "{address}");
        }
    }

    /// "localhost." passes the check of the name, so only the check of the resolved address is left.
    #[tokio::test(flavor = "current_thread")]
    async fn a_name_that_resolves_inside_gets_no_request() {
        let (port, calls) = port("HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n".into()).await;
        let target = format!("http://localhost.:{port}/hook");
        assert!(!blocked_host(&target));
        let hook = config([("url", &target)]);
        assert_eq!(send_webhook(public_only, &hook, &NotifyMsg::default()).await.unwrap_err(), UNREACHED);
        let literal = post_webhook(public_only, &format!("http://127.0.0.1:{port}/hook"), "", &NotifyMsg::default()).await;
        assert_eq!((literal.unwrap_err().as_str(), calls.load(Ordering::SeqCst)), (UNREACHED, 0));
        // The same call without the check arrives: nothing else stops it.
        send_webhook(|_| true, &hook, &NotifyMsg::default()).await.unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_redirect_is_an_answer() {
        for status in [302, 307] {
            let (second, followed) = port("HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n".into()).await;
            let answer = format!("HTTP/1.1 {status} Go\r\nlocation: http://127.0.0.1:{second}/\r\ncontent-length: 0\r\n\r\n");
            let (first, _) = port(answer).await;
            let hook = config([("url", &format!("http://localhost.:{first}/"))]);
            let sent = send_webhook(|_| true, &hook, &NotifyMsg::default()).await;
            assert_eq!(sent.unwrap_err(), format!("webhook answered {status}"));
            assert_eq!(followed.load(Ordering::SeqCst), 0);
        }
    }

    /// The channel test must not tell which internal ports are open, and never names the address.
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn every_failure_of_a_webhook_reads_the_same() {
        let (guarded, _) = port(String::new()).await;
        let (stalled, calls) = port(String::new()).await;
        let closed = TcpListener::bind("127.0.0.1:0").await.unwrap().local_addr().unwrap().port();
        for (allowed, port) in [(public_only as Allowed, guarded), (|_| true, closed), (|_| true, stalled)] {
            let hook = config([("url", &format!("http://localhost.:{port}/SECRET")), ("secret", "s3cret")]);
            assert_eq!(send_webhook(allowed, &hook, &NotifyMsg::default()).await.unwrap_err(), "webhook target could not be reached");
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_webhook_gets_the_alert_and_the_credential() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        let url = upstream(move |s| {
            log.lock().push((s.headers["authorization"].to_str().unwrap().to_owned(), s.body));
            std::future::ready((204, String::new()))
        });
        let host = url.await.replace("http://127.0.0.1", "");
        let m = NotifyMsg { event: "test".into(), title: "T".into(), lines: vec!["a".into()], path: "#/x".into(), ..NotifyMsg::default() };
        for (user, secret) in [("", "tok"), ("me:p%40ss@", ""), ("me:x@", "tok")] {
            let hook = config([("url", &format!("http://{user}localhost.{host}/")), ("secret", secret)]);
            send_webhook(|_| true, &hook, &m).await.unwrap();
        }
        let seen = seen.lock();
        assert_eq!(seen.iter().map(|(auth, _)| auth.as_str()).collect::<Vec<_>>(), ["Bearer tok", "Basic bWU6cEBzcw==", "Bearer tok"]);
        assert_eq!(seen[0].1, r#"{"event":"test","title":"T","lines":["a"],"at":""}"#);
    }

    #[test]
    fn a_telegram_text_is_escaped_and_cut_between_characters() {
        let mut m =
            NotifyMsg { title: "a<b>&\"'".into(), lines: vec!["1 < 2".into()], link: "https://x/?a&b".into(), ..NotifyMsg::default() };
        let text = "🛡 <b>a&lt;b&gt;&amp;&#34;&#39;</b>\n1 &lt; 2\n<a href=\"https://x/?a&amp;b\">intact</a>";
        assert_eq!(telegram_text(&m), text);
        m.lines = vec!["é".repeat(3000)];
        let cut = telegram_text(&m);
        assert!(cut.ends_with("é…") && (3998..=4003).contains(&cut.len()), "{}", cut.len());
    }

    /// The token is in the address, so no error may carry it.
    #[tokio::test(flavor = "current_thread")]
    async fn a_telegram_failure_tells_the_reason_and_not_the_token() {
        let refuses = upstream(|_| std::future::ready((400, r#"{"ok":false,"description":"chat not found"}"#.into()))).await;
        let closed = TcpListener::bind("127.0.0.1:0").await.unwrap().local_addr().unwrap();
        let to = config([("botToken", "123:SECRET"), ("chatId", "-1")]);
        let mut errors = Vec::new();
        for api in [refuses, format!("http://{closed}")] {
            errors.push(send_telegram(&api, &to, &NotifyMsg::default()).await.unwrap_err());
        }
        assert_eq!(errors, ["telegram 400: chat not found", "telegram unreachable"]);
    }

    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn a_key_alerts_once_per_window() {
        let (notes, hour) = (Notifier::default(), Duration::from_secs(3600));
        assert!(notes.due("", hour) && notes.due("", hour));
        assert!(notes.due("a", hour) && !notes.due("a", hour) && notes.due("b", hour));
        tokio::time::advance(hour - Duration::from_secs(1)).await;
        assert!(!notes.due("a", hour));
        tokio::time::advance(Duration::from_secs(1)).await;
        assert!(notes.due("a", hour) && !notes.due("a", hour));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn an_alert_goes_to_the_channels_that_take_the_event() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        let telegram = upstream(move |s| {
            log.lock().push((s.path, s.body));
            std::future::ready((200, "{}".into()))
        });
        let api = api(&[("telegram", &telegram.await)]).await;
        for (token, enabled, events) in [
            ("all", true, vec![]),
            ("drift", true, vec![EVENT_DRIFT_ACTION]),
            ("off", false, vec![]),
            ("burst", true, vec![EVENT_ERROR_BURST]),
        ] {
            let c = NotifyChannel {
                kind: TELEGRAM.into(),
                enabled,
                events: events.into_iter().map(str::to_owned).collect(),
                config: Some(config([("botToken", token), ("chatId", "-1"), ("threadId", "7"), ("link", "https://i.example/")])),
                ..NotifyChannel::default()
            };
            api.store.run(move |db| db.save_notify_channel(c)).await.unwrap();
        }
        let m = NotifyMsg { title: "T".into(), path: "#/errors".into(), ..NotifyMsg::default() };
        for _ in 0..2 {
            api.notify_and_wait(EVENT_DRIFT_ACTION, "k", Duration::from_secs(60), m.clone()).await;
        }
        let mut seen = seen.lock().clone();
        seen.sort();
        assert_eq!(seen.iter().map(|(path, _)| path.as_str()).collect::<Vec<_>>(), ["/botall/sendMessage", "/botdrift/sendMessage"]);
        assert!(seen[0].1.starts_with("chat_id=-1&disable_web_page_preview=true&"), "{}", seen[0].1);
        assert!(seen[0].1.contains("message_thread_id=7") && seen[0].1.contains("https%3A%2F%2Fi.example%2F%23%2Ferrors"), "{}", seen[0].1);
    }

    #[test]
    fn a_secret_is_shown_by_its_end() {
        for (secret, shown) in [
            ("", ""),
            ("12345678", "••••"),
            ("123456789", "••••6789"),
            ("aaaaaaé", "••••"),
            ("aaaaaaaaéé", "••••éé"),
            ("aaaaaaaé123", "••••123"),
        ] {
            assert_eq!(mask(secret), shown, "{secret}");
        }
    }

    fn channel(kind: &str, fields: Config) -> NotifyChannel {
        NotifyChannel { kind: kind.into(), config: Some(fields), ..NotifyChannel::default() }
    }

    #[test]
    fn the_fields_of_a_channel_are_checked() {
        let telegram = |topic| channel(TELEGRAM, config([("botToken", "x"), ("chatId", "1"), ("threadId", topic)]));
        let hook = |url| channel(WEBHOOK, config([("url", url)]));
        for (c, want) in [
            (channel(TELEGRAM, config([("chatId", "1")])), "Bot token is required"),
            (channel(TELEGRAM, config([("botToken", "x")])), "Chat id is required"),
            // The mask of a channel that does not exist is no credential.
            (channel(TELEGRAM, config([("botToken", "••••GHIJ"), ("chatId", "1")])), "Bot token is required"),
            (telegram("a"), "Topic id: a number"),
            (hook("ftp://x"), "URL: an http(s) address"),
            (hook("http://10.0.0.1/"), "URL: a public address, not a private or loopback one"),
            (channel("sms", Config::new()), "type: one of telegram, webhook"),
        ] {
            assert_eq!(check_channel(c, None).err().as_deref(), Some(want));
        }
        let mut good = telegram(" 12 ");
        good.events = [EVENT_ERROR_ACTION, "bogus", EVENT_ERROR_ACTION].map(str::to_owned).into();
        good.config.as_mut().unwrap().insert("other".into(), "x".into());
        // The link of an alert may point inside: intact never calls it.
        good.config.as_mut().unwrap().insert("link".into(), "http://10.66.66.1/".into());
        let good = check_channel(good, None).unwrap();
        assert_eq!(good.events, [EVENT_ERROR_ACTION]);
        assert_eq!(good.config.unwrap(), config([("botToken", "x"), ("chatId", "1"), ("threadId", "12"), ("link", "http://10.66.66.1/")]));
    }

    /// A stored secret belongs to the destination and the type that it was entered for.
    #[test]
    fn a_secret_is_not_carried_to_a_new_destination_or_type() {
        let secret = |c: Result<NotifyChannel, String>, id: &str| c.map(|c| value(&c.config.unwrap(), id).to_owned());
        let old = channel(TELEGRAM, config([("botToken", "123:ABCDEFGHIJ"), ("chatId", "-100"), ("link", "https://a.example")]));
        let sent = |chat, link| channel(TELEGRAM, config([("botToken", "••••GHIJ"), ("chatId", chat), ("link", link)]));
        assert_eq!(secret(check_channel(sent("-100", "https://b.example"), Some(old.clone())), "botToken"), Ok("123:ABCDEFGHIJ".into()));
        assert_eq!(secret(check_channel(sent("-200", ""), Some(old.clone())), "botToken"), Err("Bot token is required".into()));
        // A row from before the change of a type has the fields of both, so only the type tells them apart.
        let url = ("url", "https://hooks.example.com/services/T/B/Z");
        let both = config([("botToken", "123:ABCDEFGHIJ"), ("chatId", "-100"), url, ("secret", "bearer-1234567890")]);
        let hook = channel(WEBHOOK, config([url, ("secret", "••••7890")]));
        assert_eq!(secret(check_channel(hook.clone(), Some(channel(TELEGRAM, both.clone()))), "secret"), Ok(String::new()));
        assert_eq!(secret(check_channel(hook, Some(channel(WEBHOOK, both))), "secret"), Ok("bearer-1234567890".into()));
    }
}
