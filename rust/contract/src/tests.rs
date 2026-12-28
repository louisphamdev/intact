//! The way of a trace from the claim to the verdict, on a database in memory.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use bytes::Bytes;
use intact_core::util::Mutex;
use intact_store::{ContractFinding, ContractTrace, Db, Store, args};
use jiff::Timestamp;

use crate::capture::expire;
use crate::half::MAX_HALF_BYTES;
use crate::*;

/// Answers with a verdict for each path. A path without one is "lost".
struct Stub {
    answers: Mutex<std::result::Result<BTreeMap<String, String>, String>>,
    calls: AtomicUsize,
}

impl Judge for Arc<Stub> {
    fn has_decision_model(&self) -> Answer<'_, bool> {
        Box::pin(async { true })
    }

    fn judge_candidates<'a>(
        &'a self,
        _: &'a str,
        candidates: &'a [Candidate],
        _: &'a [String],
        _: &'a [Mapping],
    ) -> Answer<'a, std::result::Result<BTreeMap<String, String>, String>> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        let answers = self.answers.lock().clone();
        Box::pin(async move {
            let answers = answers?;
            Ok(candidates.iter().map(|c| (c.path.clone(), answers.get(&c.path).cloned().unwrap_or("lost".into()))).collect())
        })
    }
}

struct Lab {
    store: Store,
    captures: Arc<CaptureManager>,
    consumer: Arc<Consumer>,
    judge: Arc<Stub>,
    alerts: Arc<AtomicUsize>,
}

const SWITCHER: &str = "1.0.0+20260924T000000Z";

fn half() -> HalfPayload {
    HalfPayload {
        tool_request: r#"{"model":"m","input":"hi"}"#.into(),
        tool_response: r#"{"output":"hello"}"#.into(),
        tool_version: "1.0.0".into(),
        switcher_version: SWITCHER.into(),
        converter: ConverterFormat { in_format: "anthropic".into(), out_format: "openai".into() },
    }
}

impl Lab {
    fn new() -> Self {
        let store = Store::open(":memory:").unwrap();
        let captures = CaptureManager::new(store.clone(), b"a key of the tests".to_vec());
        let judge = Arc::new(Stub { answers: Mutex::new(Ok(BTreeMap::new())), calls: AtomicUsize::new(0) });
        let (alerts, manager) = (Arc::new(AtomicUsize::new(0)), JudgeManager::new(store.clone(), Box::new(judge.clone())));
        let counted = alerts.clone();
        let alert = move |_: &str, _: &str, _: &str| _ = counted.fetch_add(1, Ordering::Relaxed);
        Self { consumer: Consumer::new(&captures, Some(manager), Box::new(alert)), store, captures, judge, alerts }
    }

    fn answer(&self, path: &str, verdict: &str) {
        *self.judge.answers.lock() = Ok([(path.to_owned(), verdict.to_owned())].into());
    }

    fn calls(&self) -> usize {
        self.judge.calls.load(Ordering::Relaxed)
    }

    async fn db<T: Send + 'static>(&self, work: impl FnOnce(&mut Db) -> intact_store::Result<T> + Send + 'static) -> T {
        self.store.run(work).await.unwrap()
    }

    async fn trusted_key(&self) -> String {
        self.db(|db| {
            let key = db.create_api_key("k", &[])?;
            db.set_api_key_trusted(&key.id, true)?;
            Ok(key.id)
        })
        .await
    }

    async fn claim(&self, id: &str, key_id: &str, trusted: bool) -> Option<Capture> {
        self.captures.claim_traced(id, key_id, trusted, "m", "anthropic").await
    }

    /// A captured exchange that waits for the half of the switcher.
    async fn sealed(&self, id: &str, key_id: &str, trusted: bool) {
        let mut capture = self.claim(id, key_id, trusted).await.expect("a slot");
        fill(&mut capture);
        capture.seal(false, true).await;
    }

    async fn status(&self, id: &str) -> String {
        let id = id.to_owned();
        self.db(move |db| db.get_contract_trace(&id)).await.expect("a trace").status
    }

    /// Lets the consumer see a trace with these leaves: (half, direction, leaves).
    async fn analyse(&self, trace: ContractTrace, shapes: &[(&'static str, &'static str, &str)]) {
        let shapes: Vec<_> = shapes
            .iter()
            .map(|(half, direction, leaves)| (*half, *direction, format!(r#"{{"reducerVersion":1,"records":[{{"leaves":[{leaves}]}}]}}"#)))
            .collect();
        let trace = ContractTrace { model: "m".into(), client_format: "anthropic".into(), status: "queued".into(), ..trace };
        let id = trace.id.clone();
        self.db(move |db| {
            db.insert_contract_trace(&trace)?;
            shapes.iter().try_for_each(|(half, direction, record)| db.insert_contract_shape(&trace.id, half, direction, record, 1))
        })
        .await;
        self.consumer.process(&id).await;
    }

    /// Lets the consumer see a request that lost a field on its way.
    async fn lose(&self, id: &str, key_id: &str, switcher_version: &str) {
        let trace = ContractTrace { switcher_version: switcher_version.into(), ..trace(id, key_id) };
        self.analyse(trace, &[("switcher", "request", LOST), ("intact", "request", "")]).await;
    }

    async fn finding(&self) -> ContractFinding {
        self.db(|db| db.get_contract_finding_by_path("m", "anthropic", "request", "lost_field")).await.expect("a finding")
    }

    async fn resolve(&self, status: &'static str, who: &str) {
        let (id, who) = (self.finding().await.id, who.to_owned());
        self.store.run(move |db| resolve_finding(db, &id, status, &who, "")).await.unwrap();
    }

    /// The numbers of learned rows, signatures and findings.
    async fn rows(&self) -> [i64; 3] {
        let count = |db: &mut Db, table| db.query_row(&format!("SELECT count(*) FROM {table}"), &[]).unwrap().unwrap().int(0);
        self.db(move |db| Ok(["contract_learned", "contract_signatures", "contract_findings"].map(|table| count(db, table)))).await
    }
}

const LOST: &str = r#"{"path":"lost_field","type":"string","len":5}"#;

fn trace(id: &str, key_id: &str) -> ContractTrace {
    ContractTrace { id: id.into(), key_id: key_id.into(), trusted: true, ..ContractTrace::default() }
}

fn fill(capture: &mut Capture) {
    capture.write_req(Bytes::from_static(br#"{"model":"m","messages":[{"role":"user","content":"hi"}]}"#));
    capture.write_resp(br#"{"content":[{"type":"text","#);
    capture.write_resp(br#""text":"hello"}]}"#);
}

#[tokio::test]
async fn untrusted_keys_have_few_slots_and_take_none_of_the_trusted_ones() {
    let lab = Lab::new();
    let mut held = Vec::new();
    for key in 0..8 {
        for i in 0..2 {
            held.push(lab.claim(&format!("trace-untrusted-{key}-{i}"), &format!("key-{key}"), false).await.expect("a slot"));
        }
        assert!(lab.claim(&format!("trace-untrusted-{key}-2"), &format!("key-{key}"), false).await.is_none(), "a third slot of one key");
    }
    assert!(lab.claim("trace-untrusted-8-0", "key-8", false).await.is_none(), "a 17th slot of all keys");
    for i in 0..16 {
        held.push(lab.claim(&format!("trace-of-a-trusted-key-{i}"), "trusted", true).await.expect("a slot"));
    }
    assert!(lab.claim("trace-of-a-trusted-key-16", "trusted", true).await.is_none());

    // A trace id is good once: while it is captured, and later.
    let first = held.swap_remove(0);
    assert!(lab.claim(first.trace_id(), "key-9", true).await.is_none());
    first.abort().await;
    assert_eq!(lab.status("trace-untrusted-0-0").await, "aborted");
    assert!(lab.claim("trace-untrusted-0-0", "key-0", false).await.is_none());
    assert!(lab.claim("trace-untrusted-0-3", "key-0", false).await.is_some(), "the slot is free again");
    assert!(lab.claim("short", "key", true).await.is_none());
}

#[tokio::test]
async fn a_capture_that_nobody_ends_gives_its_slot_back() {
    let lab = Lab::new();
    drop(lab.claim("trace-dropped-1234", "key", false).await);
    assert_eq!(lab.status("trace-dropped-1234").await, "aborted");
    let capture = lab.claim("trace-panicked-1234", "key", false).await;
    let relay = tokio::spawn(async move {
        let _capture = capture;
        panic!("the relay fails (expected in this test)");
    });
    assert!(relay.await.is_err());
    assert_eq!(lab.status("trace-panicked-1234").await, "failed");
    lab.claim("trace-broken-off-1234", "key", false).await.unwrap().seal(true, false).await;
    assert_eq!(lab.status("trace-broken-off-1234").await, "aborted");
    let both = (lab.claim("trace-after-1234", "key", false).await, lab.claim("trace-after-5678", "key", false).await);
    assert!(both.0.is_some() && both.1.is_some());
}

#[tokio::test]
async fn the_golden_samples_of_a_day_are_few() {
    let lab = Lab::new();
    let claim = async |trusted, agent: &str| lab.captures.claim_golden("key", trusted, "claude", agent, "v1/messages").await;
    assert!(claim(false, "claude-cli/1.2.3 (Darwin)").await.is_none());
    for agent in ["curl/7.68.0", "claude-cli/invalid_ver", "claude-cli/", "claude-cli/ 1.2.3"] {
        assert!(claim(true, agent).await.is_none(), "{agent}");
    }
    // A sample that failed does not count.
    claim(true, "claude-cli/1.0.0 darwin").await.unwrap().abort().await;
    for _ in 0..3 {
        claim(true, "claude-cli/1.0.0 darwin").await.expect("a sample").seal(false, true).await;
    }
    assert!(claim(true, "claude-cli/1.0.0").await.is_none(), "a fourth sample of one version");
    for version in 2..6 {
        claim(true, &format!("claude-cli/{version}.0.0")).await.expect("a sample").seal(false, true).await;
    }
    assert!(claim(true, "claude-cli/6.0.0").await.is_none(), "a sixth version");
    let mut held = Vec::new();
    for _ in 0..3 {
        held.push(claim(true, "codex_cli_rs/0.1.0").await.expect("a sample"));
    }
    held.push(claim(true, "codex_cli_rs/0.1.1").await.expect("a sample"));
    assert!(claim(true, "codex_cli_rs/0.1.2").await.is_none(), "a fifth slot");
}

#[tokio::test]
async fn a_half_joins_its_trace_once() {
    let lab = Lab::new();
    let mut sealed = lab.captures.sealed.lock().take().unwrap();
    let submit = async |id: &str, key: &str, trusted| lab.captures.submit_half(id, key, trusted, half()).await.map_err(|(code, _)| code);

    let mut capture = lab.claim("trace-lifecycle-1234", "key", true).await.unwrap();
    fill(&mut capture);
    assert_eq!(submit("trace-lifecycle-1234", "other", true).await, Err(404));
    assert_eq!(submit("trace-unknown-123456", "key", true).await, Err(404));
    assert_eq!(submit("trace-lifecycle-1234", "key", true).await, Ok(202));
    assert_eq!(submit("trace-lifecycle-1234", "key", true).await, Err(409));
    capture.seal(false, true).await;
    assert_eq!(lab.status("trace-lifecycle-1234").await, "queued");
    assert_eq!(sealed.try_recv().unwrap(), "trace-lifecycle-1234");
    assert_eq!(submit("trace-lifecycle-1234", "key", true).await, Err(409));

    lab.sealed("trace-sealed-12345678", "", true).await;
    assert_eq!(submit("trace-sealed-12345678", "", false).await, Err(404), "the master token opened it");
    assert_eq!(submit("trace-sealed-12345678", "", true).await, Ok(200));
    assert_eq!(sealed.try_recv().unwrap(), "trace-sealed-12345678");

    lab.sealed("trace-expired-1234567", "key", true).await;
    assert_eq!(lab.status("trace-expired-1234567").await, "open");
    expire(lab.store.clone(), "trace-expired-1234567".into(), Duration::ZERO).await;
    expire(lab.store.clone(), "trace-sealed-12345678".into(), Duration::ZERO).await;
    assert_eq!(submit("trace-expired-1234567", "key", true).await, Err(410));
    assert_eq!(lab.status("trace-sealed-12345678").await, "queued", "only an open trace expires");
}

#[tokio::test]
async fn a_half_that_comes_during_the_seal_is_not_lost() {
    let lab = Lab::new();
    for i in 0..50 {
        let id = format!("trace-at-the-same-time-{i}");
        let mut capture = lab.claim(&id, "", true).await.unwrap();
        fill(&mut capture);
        let submit = async {
            for _ in 0..i % 10 {
                tokio::task::yield_now().await;
            }
            lab.captures.submit_half(&id, "", true, half()).await
        };
        let (code, ()) = tokio::join!(submit, capture.seal(false, true));
        assert!(matches!(code, Ok(200 | 202)), "{code:?}");
        assert_eq!(lab.status(&id).await, "queued");
        let trace_id = id.clone();
        let shapes = lab.db(move |db| db.list_contract_shapes_for_trace(&trace_id)).await;
        assert_eq!(shapes.len(), 4, "both halves");
    }
}

#[tokio::test]
async fn a_restart_ends_the_open_traces_and_analyses_the_queued_ones() {
    let lab = Lab::new();
    lab.db(|db| {
        ["capturing", "open", "reducing", "queued", "done"].iter().try_for_each(|status| {
            db.insert_contract_trace(&ContractTrace { id: (*status).into(), status: (*status).into(), ..ContractTrace::default() })
        })
    })
    .await;
    lab.consumer.startup_recovery().await.unwrap();
    for (id, status) in [("capturing", "lost"), ("open", "lost"), ("reducing", "lost"), ("queued", "done"), ("done", "done")] {
        assert_eq!(lab.status(id).await, status, "{id}");
    }
}

#[tokio::test]
async fn a_full_queue_drops_a_trace_and_counts_it() {
    let lab = Lab::new();
    let captures = lab.captures.clone();
    lab.db(move |db| {
        for i in 0..257 {
            let id = format!("trace-{i}");
            db.insert_contract_trace(&ContractTrace { id: id.clone(), status: "queued".into(), ..ContractTrace::default() })?;
            captures.enqueue(db, &id);
        }
        Ok(())
    })
    .await;
    assert_eq!((lab.status("trace-255").await, lab.status("trace-256").await), ("queued".into(), "dropped".into()));
    assert_eq!((lab.captures.dropped_count(), lab.db(|db| db.get_contract_counter("dropped_traces")).await), (1, 1));
}

#[tokio::test]
async fn an_untrusted_key_has_eight_places_in_the_queue() {
    let lab = Lab::new();
    let send = async |i: usize| {
        let id = format!("trace-of-the-queue-{i}");
        lab.sealed(&id, "key", false).await;
        assert_eq!(lab.captures.submit_half(&id, "key", false, half()).await, Ok(200));
        id
    };
    let mut ids = Vec::new();
    for i in 0..9 {
        ids.push(send(i).await);
    }
    assert_eq!((lab.status(&ids[7]).await, lab.status(&ids[8]).await), ("queued".into(), "dropped".into()));
    // Each analysed trace makes a place free.
    for i in 9..20 {
        lab.consumer.process(&ids[i - 9]).await;
        ids.push(send(i).await);
        assert_eq!(lab.status(&ids[i]).await, if i == 17 { "dropped" } else { "queued" }, "{i}");
    }
    assert_eq!((lab.rows().await, lab.calls()), ([0; 3], 0), "an untrusted trace teaches nothing");
}

#[tokio::test]
async fn the_consumer_takes_the_sealed_traces() {
    let lab = Lab::new();
    lab.consumer.start();
    lab.sealed("trace-master-12345678", "", true).await;
    assert_eq!(lab.captures.submit_half("trace-master-12345678", "", true, half()).await, Ok(200));
    while lab.status("trace-master-12345678").await != "done" {
        tokio::task::yield_now().await;
    }
    assert!(lab.rows().await[0] > 0, "the master token is trusted");
}

#[tokio::test]
async fn a_key_that_lost_its_trust_teaches_nothing() {
    let lab = Lab::new();
    for (id, while_captured) in [("trace-while-captured", true), ("trace-while-queued-1", false)] {
        let key = lab.trusted_key().await;
        let demoted = key.clone();
        let demote = lab.db(move |db| db.set_api_key_trusted(&demoted, false));
        let mut capture = lab.claim(id, &key, true).await.unwrap();
        fill(&mut capture);
        if while_captured {
            demote.await;
            capture.seal(false, true).await;
            assert_eq!(lab.captures.submit_half(id, &key, false, half()).await, Ok(200));
        } else {
            capture.seal(false, true).await;
            assert_eq!(lab.captures.submit_half(id, &key, true, half()).await, Ok(200));
            demote.await;
        }
        lab.consumer.process(id).await;
        assert_eq!((lab.status(id).await, lab.rows().await, lab.calls()), ("done".into(), [0; 3], 0));
    }
}

#[tokio::test]
async fn a_body_over_the_limit_marks_its_half_only() {
    let lab = Lab::new();
    let mut capture = lab.claim("trace-too-large-1234", "key", true).await.unwrap();
    capture.write_req(vec![0; MAX_HALF_BYTES + 100].into());
    capture.write_resp(br#"{"status":"ok"}"#);
    capture.seal(false, true).await;
    let mut capture = lab.claim("trace-too-large-5678", "key", true).await.unwrap();
    capture.write_resp(&vec![b' '; MAX_HALF_BYTES - 1]);
    capture.write_resp(b"{}");
    capture.write_resp(b"{}");
    capture.seal(false, true).await;
    for (id, cut) in [("trace-too-large-1234", ["request", "response"]), ("trace-too-large-5678", ["response", "request"])] {
        let shapes = lab.db(move |db| Ok(cut.map(|direction| db.get_contract_shape(id, "intact", direction).unwrap()))).await;
        assert!(shapes[0].contains(r#""{cut}""#) && !shapes[1].contains(r#""{cut}""#), "{shapes:?}");
    }
}

/// The policy has the full rate for the model.
async fn watched(lab: &Lab) -> bool {
    lab.consumer.get_policy().await.models.contains_key("m")
}

#[tokio::test]
async fn a_new_field_of_a_known_model_is_a_change() {
    let lab = Lab::new();
    let learn = async |id: String, leaves: &str| lab.analyse(trace(&id, ""), &[("intact", "response", leaves)]).await;
    let (old, new) = (r#"{"path":"id","type":"string"}"#, r#"{"path":"id","type":"string"},{"path":"new","type":"string"}"#);
    learn("first".into(), old).await;
    assert!(!watched(&lab).await, "a new model is no change");
    // A record that was cut teaches nothing: its missing fields are not gone.
    for i in 0..20 {
        learn(format!("cut-{i}"), r#"{"path":"new","type":"string"},{"path":"{cut}","type":"cut"}"#).await;
    }
    assert_eq!((watched(&lab).await, lab.rows().await[0]), (false, 1));
    learn("changed".into(), new).await;
    for i in 0..20 {
        assert!(watched(&lab).await, "{i}");
        learn(format!("same-{i}"), new).await;
    }
    assert!(!watched(&lab).await);
    // The field is gone when 20 records in a row do not have it.
    for i in 0..20 {
        assert!(!watched(&lab).await, "{i}");
        learn(format!("gone-{i}"), old).await;
    }
    assert!(watched(&lab).await);
    assert_eq!(lab.alerts.load(Ordering::Relaxed), 1, "one alert in six hours");
}

#[tokio::test]
async fn a_golden_capture_teaches_what_the_tool_sends() {
    let lab = Lab::new();
    let mut capture =
        lab.captures.claim_golden("key", true, "anthropic", "claude-cli/1.2.3 (darwin; arm64)", "/v1/messages").await.unwrap();
    let id = capture.trace_id().to_owned();
    fill(&mut capture);
    capture.seal(false, true).await;
    lab.consumer.process(&id).await;
    assert_eq!((lab.status(&id).await, lab.calls()), ("done".into(), 0));
    let learned = lab.db(|db| db.list_contract_learned("tool", "claude")).await;
    assert!(learned.iter().any(|row| row.direction == "request") && learned.iter().any(|row| row.direction == "response"));
    assert_eq!(lab.rows().await, [learned.len() as i64, 0, 0]);
}

#[tokio::test]
async fn the_judge_is_asked_once_and_again_after_an_error() {
    let lab = Lab::new();
    let key = lab.trusted_key().await;
    *lab.judge.answers.lock() = Err("timeout".into());
    let signature = async || lab.db(|db| db.get_contract_signature("m", "anthropic", "request", "lost_field", "string")).await.unwrap();
    let lease = async |until: i64| lab.db(move |db| db.exec("UPDATE contract_signatures SET lease_until = ?", args![until])).await;

    lab.lose("trace-1", &key, "").await;
    let pending = signature().await;
    assert_eq!((&*pending.verdict_state, pending.error_count), ("pending", 1));
    lease(i64::MAX).await;
    lab.lose("trace-2", &key, "").await;
    assert_eq!(lab.calls(), 1, "another call waits for the end of the lease");
    lease(1).await;
    // An index that nobody offered is an error too.
    lab.answer("lost_field", "renamed:99");
    lab.lose("trace-3", &key, "").await;
    assert_eq!((signature().await.error_count, lab.rows().await[2]), (2, 0));

    lab.answer("lost_field", "lost");
    lab.lose("trace-4", &key, "").await;
    let approved = signature().await;
    assert_eq!((&*approved.verdict, &*approved.verdict_state), ("lost", "approved"));
    lab.lose("trace-5", &key, "").await;
    let finding = lab.finding().await;
    assert_eq!((finding.count, &*finding.last_trace, lab.calls()), (2, "trace-5", 3));
    assert!(watched(&lab).await, "a lost field asks for more traces");
}

#[tokio::test]
async fn three_wrong_answers_end_the_questions() {
    let lab = Lab::new();
    lab.answer("lost_field", "renamed:+0");
    for i in 0..4 {
        lab.lose(&format!("trace-{i}"), "", "").await;
    }
    let signature = lab.db(|db| db.get_contract_signature("m", "anthropic", "request", "lost_field", "string")).await.unwrap();
    assert_eq!((&*signature.verdict_state, signature.error_count, lab.calls()), ("error", 3, 3));
}

#[tokio::test]
async fn an_approved_rename_is_no_candidate() {
    let lab = Lab::new();
    let shapes = [("switcher", "request", LOST), ("intact", "request", r#"{"path":"new_field","type":"string","len":5}"#)];
    lab.answer("lost_field", "renamed:0");
    lab.analyse(trace("trace-1", ""), &shapes).await;
    let approved = lab.db(|db| db.review_signature_verdict("m", "anthropic", "request", "lost_field", "string", "approve")).await;
    assert_eq!(approved.verdict, "renamed:new_field");
    lab.db(move |db| {
        let trace = db.get_contract_trace("trace-1")?.unwrap();
        let candidate = Candidate {
            path: approved.path,
            kind: approved.value_type,
            model: approved.model,
            client_format: approved.client_format,
            direction: approved.direction,
            ..Candidate::default()
        };
        handle_lost_candidate(db, &trace, &candidate, "new_field")
    })
    .await;
    assert_eq!(lab.finding().await.mapping, "new_field");
    lab.analyse(trace("trace-2", ""), &shapes).await;
    assert_eq!((lab.calls(), lab.finding().await.count), (1, 1));
}

#[tokio::test]
async fn only_a_newer_switcher_opens_a_finding_again() {
    let lab = Lab::new();
    let key = lab.trusted_key().await;
    let after = async |id: &str, version: &str| {
        lab.lose(id, &key, &format!("{version}+20260924T100000Z")).await;
        lab.finding().await.status
    };
    assert_eq!(after("trace-1", "1.0.0").await, "open");
    // The version of an untrusted trace is never the "fixed in".
    lab.db(|db| {
        let huge =
            ContractTrace { trusted: false, model: "m".into(), switcher_version: "99999.0.0+20260924T100000Z".into(), ..trace("huge", "") };
        db.insert_contract_trace(&huge)
    })
    .await;
    lab.resolve("fixed", "key-admin").await;
    assert_eq!(lab.finding().await.fixed_in, "1.0.0+20260924T100000Z");
    assert_eq!(after("trace-0.9", "0.9.0").await, "fixed");
    lab.analyse(ContractTrace { trusted: false, switcher_version: "99.0.0+20260924T100000Z".into(), ..trace("untrusted", "") }, &[]).await;
    assert_eq!(lab.finding().await.status, "fixed");
    assert_eq!(after("trace-1.1", "1.1.0").await, "open");
    lab.resolve("wontfix", &key).await;
    assert_eq!(after("trace-1.2", "1.2.0").await, "open");
    lab.resolve("wontfix", "session").await;
    assert_eq!(after("trace-1.3", "1.3.0").await, "wontfix");
    let id = lab.finding().await.id;
    let again = lab.store.run(move |db| resolve_finding(db, &id, "wontfix", "session", "")).await;
    assert!(matches!(again, Err(ResolveError::Conflict)));
}

#[test]
fn a_version_of_the_switcher_has_a_real_time() {
    let now: Timestamp = "2026-09-24T12:00:00Z".parse().unwrap();
    for (version, good) in [
        ("1.2.3+20260924T120000Z", true),
        ("1.2.3+20260925T120000Z", true),
        ("1.2.3+20260925T120001Z", false),
        ("1.2.3+99999999T999999Z", false),
        ("1.2.3+20260230T120000Z", false),
        ("1.2.3", false),
    ] {
        assert_eq!(validate_switcher_version(version, now).is_ok(), good, "{version}");
    }
}
