use std::collections::{BTreeMap, HashSet};
use std::ops::ControlFlow;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use bytes::Bytes;
use intact_core::log;
use intact_core::util::{self, Mutex};
use intact_store::{Db, ShapeChange, ShapeField, Store, parse_rfc3339};
use jiff::Timestamp;

use super::shape::{self, Types};
use crate::json;

/// A key learns in silence for its first observations.
const LEARN_OBSERVATIONS: i64 = 3;
/// A field is gone when it was nearly always there and then is missing for a run of observations.
const GONE_AFTER: i64 = 20;
const GONE_MIN_SEEN: i64 = 20;
const GONE_MIN_RATIO: f64 = 0.9;
const QUEUE_SIZE: usize = 256;
const FLUSH_EVERY: Duration = Duration::from_secs(30);
const SAMPLE_LIMIT: usize = 300;

/// What a client sent to intact.
pub const REQUEST: &str = "request";
/// What a provider answered.
pub const RESPONSE: &str = "response";

#[derive(Default)]
struct Field {
    types: Types,
    seen: i64,
    first_obs: i64,
    last_obs: i64,
    last_at: Option<Timestamp>,
    gone: bool,
    dirty: bool,
    /// The old rule for names learned this "{*}" path. It never reports a removal, and a real field name may take
    /// its counters over.
    legacy: bool,
}

#[derive(Default)]
struct Key {
    obs: i64,
    fields: BTreeMap<String, Field>,
    dirty: bool,
}

/// A document that passed through intact.
struct Document {
    direction: String,
    provider: String,
    client: String,
    endpoint: String,
    body: Bytes,
    /// The body is a stream of server-sent events.
    sse: bool,
}

/// Learns structures and records their changes, on the slow thread of the store.
pub struct Observer {
    store: Store,
    keys: Mutex<BTreeMap<String, Key>>,
    queued: AtomicUsize,
}

impl Observer {
    /// Loads what was learned before, and saves what is new every 30 seconds.
    pub async fn new(store: Store) -> Arc<Self> {
        let observer = Self::load(store).await;
        let this = observer.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(FLUSH_EVERY).await;
                this.flush().await;
            }
        });
        observer
    }

    async fn load(store: Store) -> Arc<Self> {
        let mut keys: BTreeMap<String, Key> = BTreeMap::new();
        match store.run_slow(Db::load_shapes).await {
            Ok((counts, fields)) => {
                keys.extend(counts.into_iter().map(|(key, obs)| (key, Key { obs, ..Key::default() })));
                for f in fields {
                    let field = Field {
                        types: Types::parse(&f.kind),
                        seen: f.seen,
                        first_obs: f.first_obs,
                        last_obs: f.last_obs,
                        last_at: parse_rfc3339(&f.last_at),
                        gone: f.gone,
                        dirty: false,
                        legacy: f.legacy,
                    };
                    keys.entry(f.key).or_default().fields.insert(f.path, field);
                }
            }
            Err(err) => log!("drift: load: {err}"),
        }
        Arc::new(Self { store, keys: Mutex::new(keys), queued: AtomicUsize::new(0) })
    }

    /// Queues a document. It never delays a request: when the queue is full, the document is skipped.
    pub fn observe(self: &Arc<Self>, direction: &str, provider: &str, endpoint: &str, body: Bytes, sse: bool) {
        self.observe_from(direction, provider, "", endpoint, body, sse);
    }

    /// The same for a document of a named client. Requests are learned for each client, so the habit of one client
    /// (a field it always sends) does not read as a change of another one.
    pub fn observe_from(self: &Arc<Self>, direction: &str, provider: &str, client: &str, endpoint: &str, body: Bytes, sse: bool) {
        if body.is_empty() || self.queued.load(Ordering::Relaxed) >= QUEUE_SIZE {
            return;
        }
        let document = Document {
            direction: direction.into(),
            provider: provider.into(),
            client: client.into(),
            endpoint: endpoint.into(),
            body,
            sse,
        };
        self.queued.fetch_add(1, Ordering::Relaxed);
        let this = self.clone();
        self.store.start_slow(move |db| {
            this.queued.fetch_sub(1, Ordering::Relaxed);
            this.process(db, &document, false);
        });
    }

    /// Learns a document as the reference structure and records no change: a capture of the real tool, taken before
    /// intact serves it. Returns how many JSON documents it held.
    pub async fn seed(self: &Arc<Self>, direction: &str, provider: &str, endpoint: &str, body: Bytes, sse: bool) -> usize {
        let this = self.clone();
        let document = Document {
            direction: direction.into(),
            provider: provider.into(),
            client: String::new(),
            endpoint: endpoint.into(),
            body,
            sse,
        };
        self.store.run_slow(move |db| this.process(db, &document, true)).await
    }

    fn process(&self, db: &mut Db, from: &Document, quiet: bool) -> usize {
        let mut learned = 0;
        let mut learn = |event: &str, body: &[u8], doc: Option<json::Doc<'_>>| {
            if let Some(doc) = doc {
                self.learn(db, from, event, &shape::paths(&doc.value), body, quiet);
                learned += 1;
            }
        };
        if from.sse {
            shape::split_sse(&from.body, |event| {
                learn(event.name, event.body, event.doc);
                ControlFlow::Continue(())
            });
        } else {
            learn("", &from.body, json::first(&from.body));
        }
        learned
    }

    fn learn(&self, db: &mut Db, from: &Document, event: &str, paths: &BTreeMap<String, Types>, body: &[u8], quiet: bool) {
        let Document { direction, provider, endpoint, client, .. } = from;
        let at = if client.is_empty() { "" } else { "@" };
        let now = Timestamp::now();
        let mut changes = Vec::new();
        {
            let mut keys = self.keys.lock();
            let key = keys.entry(format!("{direction}|{provider}|{endpoint}{at}{client}|{event}")).or_default();
            key.obs += 1;
            key.dirty = true;
            let learning = quiet || key.obs <= LEARN_OBSERVATIONS;
            let mut change = |path: &str, kind: &str, old: String, new: String| {
                if !learning {
                    changes.push(ShapeChange {
                        at: util::rfc3339(now),
                        direction: direction.clone(),
                        provider: provider.clone(),
                        endpoint: endpoint.clone(),
                        event: event.to_owned(),
                        path: path.to_owned(),
                        kind: kind.to_owned(),
                        old_type: old,
                        new_type: new,
                        sample: sample(body),
                        client: client.clone(),
                        ..ShapeChange::default()
                    });
                }
            };
            for (path, types) in paths {
                let Some(field) = key.fields.get_mut(path) else {
                    // The old rule collapsed this name to "{*}". The field takes over the counters of that entry, so
                    // the new name is no change for the review.
                    let legacy = shape::legacy_path(path).and_then(|old| key.fields.get(&old)).filter(|old| old.legacy);
                    let mut field = Field {
                        types: *types,
                        seen: 1,
                        first_obs: key.obs,
                        last_obs: key.obs,
                        last_at: Some(now),
                        dirty: true,
                        ..Field::default()
                    };
                    match legacy {
                        Some(old) => {
                            field.types |= old.types;
                            field.seen = old.seen + 1;
                            field.first_obs = old.first_obs;
                        }
                        None => change(path, "added", String::new(), types.to_string()),
                    }
                    key.fields.insert(path.clone(), field);
                    continue;
                };
                if field.gone {
                    field.gone = false;
                    change(path, "returned", String::new(), types.to_string());
                }
                // A type that the field had before is no change. A new one is, and joins the set.
                if !types.subset_of(field.types) {
                    let old = field.types;
                    field.types |= *types;
                    if !old.is_null() {
                        change(path, "type", old.to_string(), field.types.to_string());
                    }
                }
                field.seen += 1;
                field.last_obs = key.obs;
                field.last_at = Some(now);
                field.dirty = true;
            }
            for (path, field) in &mut key.fields {
                if field.legacy || field.gone || key.obs - field.last_obs < GONE_AFTER || field.seen < GONE_MIN_SEEN {
                    continue;
                }
                let span = field.last_obs - field.first_obs + 1;
                if field.seen as f64 / span as f64 >= GONE_MIN_RATIO {
                    field.gone = true;
                    field.dirty = true;
                    change(path, "removed", field.types.to_string(), String::new());
                }
            }
        }
        for change in topmost(changes) {
            if let Err(err) = db.add_shape_change(&change) {
                log!("drift: {err}");
            }
        }
    }

    /// Writes the counters to the database, after every document that was observed before.
    pub async fn flush(self: &Arc<Self>) {
        let this = self.clone();
        self.store.run_slow(move |db| this.save(db)).await;
    }

    fn save(&self, db: &mut Db) {
        let mut counts = BTreeMap::new();
        let mut fields = Vec::new();
        for (name, key) in &*self.keys.lock() {
            if key.dirty {
                counts.insert(name.clone(), key.obs);
            }
            let dirty = key.fields.iter().filter(|(_, field)| field.dirty);
            fields.extend(dirty.map(|(path, field)| ShapeField { legacy: field.legacy, ..known(name, path, field) }));
        }
        if counts.is_empty() && fields.is_empty() {
            return;
        }
        // After an error the marks stay, so the next flush tries these observations again.
        if let Err(err) = db.save_shapes(&counts, &fields) {
            log!("drift: save: {err}");
            return;
        }
        for key in self.keys.lock().values_mut() {
            key.dirty = false;
            key.fields.values_mut().for_each(|field| field.dirty = false);
        }
    }

    /// What is known of the keys of a direction, a provider and an endpoint ("" fits any), ordered by key and path.
    pub fn fields(&self, direction: &str, provider: &str, endpoint: &str) -> Vec<ShapeField> {
        let fits = |want: &str, have: &str| want.is_empty() || want == have;
        let mut out = Vec::new();
        for (name, key) in &*self.keys.lock() {
            let parts: Vec<&str> = name.splitn(4, '|').collect();
            if let [d, p, e, _] = parts[..]
                && fits(direction, d)
                && fits(provider, p)
                && fits(endpoint, e.split('@').next().unwrap_or(e))
            {
                out.extend(key.fields.iter().map(|(path, field)| known(name, path, field)));
            }
        }
        out
    }
}

fn known(key: &str, path: &str, field: &Field) -> ShapeField {
    ShapeField {
        key: key.to_owned(),
        path: path.to_owned(),
        kind: field.types.to_string(),
        seen: field.seen,
        first_obs: field.first_obs,
        last_obs: field.last_obs,
        gone: field.gone,
        last_at: field.last_at.map(util::rfc3339).unwrap_or_default(),
        legacy: false,
    }
}

/// The start of the document that a change was seen in.
fn sample(body: &[u8]) -> String {
    // A few bytes more than the limit, so that a character at the limit is whole or left out.
    let text = String::from_utf8_lossy(&body[..body.len().min(SAMPLE_LIMIT + 4)]);
    if body.len() > SAMPLE_LIMIT { format!("{}…", util::head(&text, SAMPLE_LIMIT)) } else { text.into_owned() }
}

/// Drops an added or removed field whose parent was added or removed in the same document: a new object is one
/// change, not one for each field in it.
fn topmost(changes: Vec<ShapeChange>) -> Vec<ShapeChange> {
    let whole: HashSet<(String, String)> =
        changes.iter().filter(|c| matches!(&*c.kind, "added" | "removed")).map(|c| (c.kind.clone(), c.path.clone())).collect();
    let covered = |c: &ShapeChange| {
        std::iter::successors(parent(&c.path), |path| parent(path)).any(|path| whole.contains(&(c.kind.clone(), path.to_owned())))
    };
    changes.into_iter().filter(|c| !covered(c)).collect()
}

/// The path one level up: "a[].b.c" → "a[].b" → "a[]" → "a".
fn parent(path: &str) -> Option<&str> {
    path.strip_suffix("[]").or_else(|| path.rsplit_once('.').map(|(up, _)| up)).filter(|up| !up.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use intact_store::{ShapeChangeFilter, args};

    const PATH: &str = "chat/completions";

    fn bytes(text: &str) -> Bytes {
        Bytes::copy_from_slice(text.as_bytes())
    }

    async fn send(observer: &Arc<Observer>, body: &str, times: i64) {
        for _ in 0..times {
            observer.observe(REQUEST, "groq", PATH, bytes(body), false);
        }
        observer.store.run_slow(|_| ()).await;
    }

    /// The changes as "path kind old new", oldest first.
    async fn changes(store: &Store) -> Vec<String> {
        let list = store.run(|db| db.list_shape_changes(&ShapeChangeFilter::default())).await.unwrap();
        list.iter().rev().map(|c| format!("{} {} {}>{}", c.path, c.kind, c.old_type, c.new_type)).collect()
    }

    #[tokio::test]
    async fn a_new_field_a_new_type_and_a_gone_field_are_changes() {
        let store = Store::open(":memory:").unwrap();
        let observer = Observer::load(store.clone()).await;
        send(&observer, r#"{"model":"m","usage":{"in":1},"temperature":1}"#, GONE_MIN_SEEN).await;
        assert!(changes(&store).await.is_empty());
        send(&observer, r#"{"model":"m","usage":{"in":1},"temperature":"hot","x_new":{"a":{"b":1}}}"#, 1).await;
        send(&observer, r#"{"model":"m"}"#, GONE_AFTER - 1).await;
        let mut want = vec!["temperature type number>number|string", "x_new added >object"];
        assert_eq!(changes(&store).await, want);
        // The whole object went, so it is one change. x_new was seen once: too few to call it gone.
        send(&observer, r#"{"model":"m"}"#, 1).await;
        want.extend(["temperature removed number|string>", "usage removed object>"]);
        assert_eq!(changes(&store).await, want);
        send(&observer, r#"{"model":"m","temperature":null}"#, 1).await;
        want.push("temperature returned >null");
        assert_eq!(changes(&store).await, want);

        observer.flush().await;
        let again = Observer::load(store).await;
        assert_eq!(again.fields(REQUEST, "groq", ""), observer.fields("", "", "chat/completions"));
        assert_eq!(again.fields(REQUEST, "", "").len(), 7);
        assert!(again.fields(RESPONSE, "", "").is_empty() && again.fields("", "", "chat").is_empty());
    }

    #[tokio::test]
    async fn a_name_that_the_old_rule_collapsed_is_no_change() {
        let store = Store::open(":memory:").unwrap();
        store
            .run(|db| {
                let key = "request|groq|chat/completions|";
                db.exec(
                    "INSERT INTO shape_fields (key, path, type, seen, first_obs, last_obs, legacy) \
                         VALUES (?, '{*}', 'number', 100, 1, 100, 1)",
                    args![key],
                )?;
                db.exec("INSERT INTO shape_keys (key, observations) VALUES (?, 100)", args![key])
            })
            .await
            .unwrap();
        let observer = Observer::load(store.clone()).await;
        send(&observer, r#"{"top_logprobs":2}"#, 25).await;
        assert!(changes(&store).await.is_empty());
        let field = &observer.fields("", "", "")[0];
        assert_eq!((&*field.path, field.seen, field.first_obs), ("top_logprobs", 125, 1));
        send(&observer, r#"{"top_logprobs":2,"foo":1}"#, 1).await;
        assert_eq!(changes(&store).await, ["foo added >number"]);
    }

    #[tokio::test]
    async fn a_seed_is_silent_and_a_stream_is_learned_by_event() {
        let store = Store::open(":memory:").unwrap();
        let observer = Observer::load(store.clone()).await;
        let stream = "data: {\"type\":\"a\",\"x\":1}\n\ndata: {\"type\":\"b\"}\n\ndata: [DONE]\n\ndata: {broken\n\n";
        for _ in 0..5 {
            assert_eq!(observer.seed(RESPONSE, "groq", PATH, bytes(stream), true).await, 2);
        }
        observer.observe_from(RESPONSE, "groq", "cli", PATH, bytes("[1]"), false);
        observer.flush().await;
        let keys: Vec<_> =
            observer.fields(RESPONSE, "groq", PATH).into_iter().map(|f| format!("{} {} {}", f.key, f.path, f.seen)).collect();
        let key = "response|groq|chat/completions";
        assert_eq!(keys, [format!("{key}@cli| [] 1"), format!("{key}|a type 5"), format!("{key}|a x 5"), format!("{key}|b type 5")]);
        assert!(changes(&store).await.is_empty());
    }

    #[tokio::test]
    async fn a_full_queue_skips_a_document() {
        let observer = Observer::load(Store::open(":memory:").unwrap()).await;
        let (go, wait) = std::sync::mpsc::channel::<()>();
        observer.store.start_slow(move |_| wait.recv().unwrap());
        for _ in 0..QUEUE_SIZE + 10 {
            observer.observe(REQUEST, "groq", PATH, bytes(r#"{"a":1}"#), false);
        }
        go.send(()).unwrap();
        observer.flush().await;
        assert_eq!(observer.fields("", "", "")[0].seen, QUEUE_SIZE as i64);
    }

    #[test]
    fn a_sample_is_cut_at_a_character() {
        assert_eq!(sample("é".repeat(150).as_bytes()), "é".repeat(150));
        assert_eq!(sample(format!("a{}", "é".repeat(150)).as_bytes()), format!("a{}…", "é".repeat(149)));
    }
}
