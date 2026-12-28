//! Sends a conversation back to the account that holds its prompt cache. Anthropic keeps that cache per
//! organization, so a session that moves to another account pays the full cache write again.

use std::collections::HashMap;
use std::time::Duration;

use serde::{Deserialize, Deserializer};
use serde_json::Value;
use serde_json::value::RawValue;
use tokio::time::Instant;

use super::Api;
use super::errlog::quota_class;
use super::http::Req;
use super::variants::Attempt;
use intact_core::gojson::{self, null_is_zero, text};
use intact_core::util::{Mutex, hex, sha256};
use intact_store::Connection;

/// Remembers which account last answered each session.
#[derive(Default)]
pub struct Affinity(Mutex<HashMap<String, (String, Instant)>>);

/// A session idle this long has lost its cache anyway.
const TTL: Duration = Duration::from_secs(3600);
/// The oldest sessions are dropped past this.
const MAX: usize = 20_000;

impl Affinity {
    pub fn get(&self, key: &str) -> Option<String> {
        let mut all = self.0.lock();
        let (connection, seen) = all.get(key)?;
        if seen.elapsed() > TTL {
            all.remove(key);
            return None;
        }
        Some(connection.clone())
    }

    pub fn set(&self, key: &str, connection: &str) {
        let mut all = self.0.lock();
        if !all.contains_key(key) && all.len() >= MAX {
            prune(&mut all);
        }
        all.insert(key.to_owned(), (connection.to_owned(), Instant::now()));
    }
}

/// Drops the expired entries, then the older half if it is still full.
fn prune(all: &mut HashMap<String, (String, Instant)>) {
    all.retain(|_, (_, seen)| seen.elapsed() <= TTL);
    let Some(oldest) = all.values().map(|(_, seen)| *seen).min() else { return };
    if all.len() >= MAX {
        let middle = oldest + oldest.elapsed() / 2;
        all.retain(|_, (_, seen)| *seen > middle);
    }
}

// ---------- the name of a conversation ----------

/// The parts of a body that name its conversation. A text is kept as it came: a long body is not copied.
#[derive(Default, Deserialize)]
#[serde(default)]
struct Conversation<'a> {
    #[serde(borrow, deserialize_with = "null_is_zero")]
    messages: Vec<Option<Message<'a>>>,
    #[serde(borrow, deserialize_with = "some")]
    input: Option<&'a RawValue>,
    #[serde(borrow, deserialize_with = "null_is_zero")]
    request: CodeAssist<'a>,
}
/// The contents of Gemini in a Code Assist envelope.
#[derive(Default, Deserialize)]
#[serde(default)]
struct CodeAssist<'a> {
    #[serde(borrow, deserialize_with = "null_is_zero")]
    contents: Vec<Option<Message<'a>>>,
}
#[derive(Default, Deserialize)]
#[serde(default)]
struct Message<'a> {
    #[serde(deserialize_with = "null_is_zero")]
    role: String,
    #[serde(borrow, deserialize_with = "some")]
    content: Option<&'a RawValue>,
    #[serde(borrow, deserialize_with = "some")]
    parts: Option<&'a RawValue>,
}

/// A null is a text too.
fn some<'de, D: Deserializer<'de>>(d: D) -> Result<Option<&'de RawValue>, D::Error> {
    <&RawValue>::deserialize(d).map(Some)
}

/// Names the caller's conversation, scoped to the API key. A client that names its session adds that name in
/// front; any other client is named by the conversation alone. "" when the body holds no conversation.
pub fn session_key(r: &Req, body: &[u8]) -> String {
    let body = String::from_utf8_lossy(body);
    let head = conversation_head(&body);
    let name = session_name(&r.header("X-Claude-Code-Session-Id"), &body);
    let (kind, id) = if !name.is_empty() {
        ("s:", name + &head)
    } else if !head.is_empty() {
        ("c:", head)
    } else {
        return String::new();
    };
    // One key cannot move the sessions of another one, and the map holds short keys only.
    let id = format!("{}|{id}", r.ctx.principal.key_id);
    if id.len() > 256 { format!("{kind}h:{}", hex(&sha256(id.as_bytes()))) } else { format!("{kind}{id}") }
}

/// Hashes the first message that is not a system message, the start of what the provider caches. A compaction's
/// summary starts a new conversation, and a side request of the client is its own, so neither moves the pinned
/// conversation. Chat and Messages bodies carry messages, a Responses body input, and a Code Assist envelope
/// the contents of Gemini.
fn conversation_head(body: &str) -> String {
    let Ok(mut body) = serde_json::from_str::<Conversation>(body) else { return String::new() };
    if body.messages.is_empty() {
        match body.input {
            None => {
                let first = body.request.contents.into_iter().next();
                return first.map_or_else(String::new, |m| m.map_or_else(|| head_hash("", None), |m| head_hash(&m.role, m.parts)));
            }
            Some(text) if text.get().starts_with(['"', 'n']) => return head_hash("user", Some(text)),
            Some(items) => body.messages = serde_json::from_str(items.get()).unwrap_or_default(),
        }
    }
    let mut all = body.messages.into_iter().map(Option::unwrap_or_default);
    all.find(|m| !matches!(&*m.role, "system" | "developer")).map_or_else(String::new, |m| head_hash(&m.role, m.content))
}

/// The marks of cache_control move every turn, so they are not hashed. Any other text is hashed as it came.
fn head_hash(role: &str, content: Option<&RawValue>) -> String {
    let content = content.map_or("", RawValue::get);
    let blocks =
        gojson::parse(content.as_bytes()).ok().filter(|v| v.as_array().is_some_and(|all| all.iter().all(|b| b.is_object() || b.is_null())));
    let content = blocks.map_or_else(
        || content.into(),
        |mut blocks| {
            for block in blocks.as_array_mut().into_iter().flatten().filter_map(Value::as_object_mut) {
                block.remove("cache_control");
            }
            gojson::marshal(&blocks)
        },
    );
    format!("#{}", hex(&sha256(&[role.as_bytes(), b"\0", &content].concat())[..8]))
}

/// The session that the client names: Claude Code's header, the trajectory of the Antigravity CLI, OpenAI's
/// prompt_cache_key, or the session_id inside metadata.user_id.
fn session_name(header: &str, body: &str) -> String {
    #[derive(Default, Deserialize)]
    #[serde(default)]
    struct Named {
        #[serde(deserialize_with = "null_is_zero")]
        metadata: Metadata,
        #[serde(deserialize_with = "null_is_zero")]
        prompt_cache_key: String,
        #[serde(deserialize_with = "null_is_zero")]
        request: Request,
    }
    #[derive(Default, Deserialize)]
    #[serde(default)]
    struct Metadata {
        #[serde(deserialize_with = "null_is_zero")]
        user_id: String,
    }
    #[derive(Default, Deserialize)]
    #[serde(default)]
    struct Request {
        #[serde(deserialize_with = "null_is_zero")]
        labels: Labels,
    }
    #[derive(Default, Deserialize)]
    #[serde(default)]
    struct Labels {
        #[serde(deserialize_with = "null_is_zero")]
        trajectory_id: String,
    }
    if !header.is_empty() {
        return header.to_owned();
    }
    let Ok(body) = serde_json::from_str::<Named>(body) else { return String::new() };
    if !body.request.labels.trajectory_id.is_empty() {
        return format!("traj:{}", body.request.labels.trajectory_id);
    }
    if !body.prompt_cache_key.is_empty() {
        return format!("pck:{}", body.prompt_cache_key);
    }
    let user = body.metadata.user_id;
    if let Ok(user) = gojson::parse(user.as_bytes())
        && !text(&user["session_id"]).is_empty()
    {
        return text(&user["session_id"]).to_owned();
    }
    // Older Claude Code: user_<hash>_account_<uuid>_session_<uuid>. Any other plain user id names a person.
    user.rsplit_once("_session_").map_or("", |(_, id)| id).to_owned()
}

impl Api {
    /// Puts the account of the session first, then the rotation order of the provider with standby accounts
    /// last, without moving the rotation cursor. `None` when the session is unknown, its account is gone, or its
    /// account is a standby while a normal account is active: then the rotation decides.
    pub async fn session_order(&self, key: &str, targets: &[Connection]) -> Option<Vec<Connection>> {
        if key.is_empty() {
            return None;
        }
        let id = self.sessions.get(key)?;
        let home = targets.iter().rfind(|c| c.id == id)?.clone();
        let ordered = self.rotation(&targets[0].provider).await.ordered(targets.to_vec());
        let (standby, normal): (Vec<_>, Vec<_>) = ordered.into_iter().filter(|c| c.id != id).partition(|c| c.standby);
        if home.standby && !normal.is_empty() {
            return None;
        }
        Some([vec![home], normal, standby].concat())
    }

    /// Whether the quota of an account for a model is spent until a known time, read from the quota cache only
    /// (no fetch on the request path). An account without a reset time is never parked.
    fn is_spent(&self, connection: &str, model: &str) -> bool {
        let Some(quota) = self.quota.cached(connection) else { return false };
        let (left, windows) = quota_class(&quota, model);
        let now = jiff::Timestamp::now();
        left == 0.0 && windows.iter().any(|w| w.used_pct >= 100.0 && w.reset_at.parse::<jiff::Timestamp>().is_ok_and(|t| t > now))
    }

    /// Drops the attempts whose account has spent its quota for the model until the reset. With every account
    /// spent it keeps them all, so the caller gets the provider's own answer.
    pub fn skip_spent(&self, attempts: Vec<Attempt>, model: &str) -> Vec<Attempt> {
        let spent: Vec<bool> =
            attempts.iter().map(|at| self.is_spent(&at.conn.id, if at.model.is_empty() { model } else { &at.model })).collect();
        if spent.iter().all(|s| *s) {
            return attempts;
        }
        attempts.into_iter().zip(spent).filter_map(|(at, spent)| (!spent).then_some(at)).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::httpapi::ctx::Ctx;
    use intact_core::net::set_header;

    fn key(header: &str, key_id: &str, body: &str) -> String {
        let mut r = Req::internal(Ctx::default(), "/v1/messages", "");
        set_header(&mut r.headers, "X-Claude-Code-Session-Id", header);
        r.ctx.principal.key_id = key_id.into();
        session_key(&r, body.as_bytes())
    }

    #[test]
    fn a_conversation_keeps_its_name_when_the_cache_marks_move() {
        let one = key(
            "",
            "",
            r#"{"messages":[{"role":"system","content":"s"},{"role":"user","content":[{"type":"text","text":"a","cache_control":{"type":"ephemeral"}}]}]}"#,
        );
        let two =
            key("", "", r#"{"messages":[{"role":"user","content":[{"text":"a","type":"text"}]},{"role":"assistant","content":"b"}]}"#);
        assert!(one.starts_with("c:|#") && one == two, "{one} {two}");
        assert_ne!(one, key("", "", r#"{"messages":[{"role":"user","content":"b"}]}"#));
        assert_eq!(key("", "", "{}"), "");
        assert_eq!(key("", "", "nonsense"), "");
    }

    /// The hashes are what the Go version makes of these bodies.
    #[test]
    fn a_text_is_hashed_as_it_came() {
        for (body, want) in [
            (r##"{"messages":[{"role":"user","content":"Chào"}]}"##, "c:|#1585d6e3384ef74c"),
            (r##"{"messages":[{"role":"user","content":"Ch\u00e0o"}]}"##, "c:|#e1d9a620dc2c4608"),
            (
                r##"{"messages":[{"role":"user","content":[ {"type":"text","text":"<Ch\u00e0o>","n":1.0,"cache_control":{}} , null ]}]}"##,
                "c:|#38ce71c77784bf0c",
            ),
            (r##"{"messages":[{"role":"user","content":[ "a", {"cache_control":1} ]}]}"##, "c:|#373e786f258b0292"),
            (r##"{"messages":[null]}"##, "c:|#6e340b9cffb37a98"),
            (r##"{"messages":[{"role":"system"},{"role":"user"}]}"##, "c:|#5a203624ac6abef5"),
            (r##"{"messages":[{"role":"user","content":null}],"input":"x"}"##, "c:|#fe009e49c24b4441"),
            (r##"{"input":null}"##, "c:|#fe009e49c24b4441"),
            (r##"{"input":"hello"}"##, "c:|#4741d5ba2353f8cf"),
            (r##"{"input":[{"type":"function_call","name":"n"}]}"##, "c:|#6e340b9cffb37a98"),
            (
                r##"{"input":[{"role":"developer","content":"d"},{"role":"user","content":[{"type":"input_text","text":"a"}]}]}"##,
                "c:|#a844051c90148775",
            ),
            (r##"{"request":{"contents":[{"role":"user","parts":[{"text":"a"}]}]}}"##, "c:|#3f005d40c3486b8a"),
            (r##"{"messages":{},"input":"x"}"##, ""),
            (r##"{"messages":[],"input":[]}"##, ""),
            (r##"{"metadata":5,"messages":[{"role":"user","content":"b"}]}"##, "c:|#477292ed6b78e2da"),
            (r##"{"prompt_cache_key":"p","input":"\ud800"}"##, "s:|pck:p#655626e66e8ee71d"),
        ] {
            assert_eq!(key("", "", body), want, "{body}");
        }
    }

    #[test]
    fn a_client_names_its_session_in_several_ways() {
        for (header, body, want) in [
            ("abc", "{}", "s:k|abc"),
            ("", r#"{"prompt_cache_key":"p"}"#, "s:k|pck:p"),
            ("", r#"{"metadata":{"user_id":"{\"session_id\":\"x\"}"}}"#, "s:k|x"),
            ("", r#"{"metadata":{"user_id":"user_1_account_2_session_3"}}"#, "s:k|3"),
            ("", r#"{"metadata":{"user_id":"someone"}}"#, ""),
            ("", r#"{"request":{"labels":{"trajectory_id":"t"}}}"#, "s:k|traj:t"),
        ] {
            assert_eq!(key(header, "k", body), want);
        }
        assert!(key(&"x".repeat(300), "k", "{}").starts_with("s:h:"));
        let input = key("", "", r#"{"input":"hello"}"#);
        assert_eq!(input, key("", "", r#"{"messages":[{"role":"user","content":"hello"}]}"#));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn an_idle_session_is_forgotten() {
        tokio::time::pause();
        let sessions = Affinity::default();
        sessions.set("a", "1");
        tokio::time::advance(TTL).await;
        assert_eq!(sessions.get("a").as_deref(), Some("1"));
        tokio::time::advance(Duration::from_secs(1)).await;
        assert_eq!(sessions.get("a"), None);
        for i in 0..MAX {
            sessions.set(&i.to_string(), "1");
            tokio::time::advance(Duration::from_millis(1)).await;
        }
        sessions.set("last", "2");
        assert!(sessions.0.lock().len() <= MAX / 2 + 2);
        assert!(sessions.get("19999").is_some() && sessions.get("0").is_none());
    }
}
