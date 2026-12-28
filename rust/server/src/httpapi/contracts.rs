//! The Contract Lab routes. The keys of an answer are doubled where the first version wrote them in snake case.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use jiff::Timestamp;
use serde::Deserialize;
use serde_json::{Value, json};

use super::Api;
use super::http::{BodyError, Req, Writer};
use super::profiles::read_object;
use intact_contract::{
    Candidate, HalfError, HalfPayload, MAX_HALF_BYTES, REDUCER_VERSION, ResolveError, ShapeRecord, decompress_half, handle_lost_candidate,
    is_valid_format, resolve_finding, validate_switcher_version, validate_tool_version,
};
use intact_core::gojson::{self, float, null_is_zero};
use intact_core::util::{hex, sha256};
use intact_core::{log, object};
use intact_store::{ContractFinding, ContractShape, Db, args};

/// A nil slice.
fn list_or_null(list: Vec<Value>) -> Value {
    if list.is_empty() { Value::Null } else { list.into() }
}

/// One finding for the dashboard and MCP.
pub fn finding_json(f: &ContractFinding) -> Value {
    json!({
        "id": f.id, "model": f.model, "client_format": f.client_format, "clientFormat": f.client_format, "direction": f.direction,
        "path": f.path, "reducer_version": f.reducer_version, "reducerVersion": f.reducer_version, "tool": f.tool, "class": f.class,
        "mapping": f.mapping, "confidence": float(f.confidence), "first_trace": f.first_trace, "firstTrace": f.first_trace,
        "first_trace_trusted": f.first_trace_trusted, "firstTraceTrusted": f.first_trace_trusted, "last_trace": f.last_trace,
        "lastTrace": f.last_trace, "exempt_trace": f.exempt_trace, "exemptTrace": f.exempt_trace, "count": f.count, "status": f.status,
        "fixed_in": f.fixed_in, "fixedIn": f.fixed_in, "clean_traces": f.clean_traces, "cleanTraces": f.clean_traces,
        "created_at": f.created_at, "updated_at": f.updated_at, "reviewCause": f.review_cause, "reviewConf": float(f.review_conf),
        "reviewBy": f.review_by, "reviewNote": f.review_note,
    })
}

/// One entry of the index: the version of a contract is a hash over its learned paths.
fn index_entry(db: &mut Db, model: &str) -> Value {
    let learned = db.list_contract_learned("model", model).unwrap_or_default();
    let mut paths: Vec<_> = learned.iter().map(|l| format!("{}:{}", l.path, l.value_type)).collect();
    paths.sort();
    let all: String = paths.iter().map(|path| format!("{path};")).collect();
    let mut number = |sql: &str| db.query_row(sql, args![model]).ok().flatten().map_or(0, |row| row.int(0));
    json!({
        "kind": "model", "subject": model, "model": model, "contractVersion": hex(&sha256(all.as_bytes())[..12]),
        "lastSample": number("SELECT created FROM contract_traces WHERE model = ? ORDER BY created DESC LIMIT 1"),
        "openFindings": number("SELECT count(*) FROM contract_findings WHERE model = ? AND status = 'open'"),
    })
}

/// The reduced shape of one half, with the lengths and the delta counts and never a hash. `None` for a broken record.
fn shape_json(shape: &ContractShape) -> Option<Value> {
    let record: ShapeRecord = gojson::parse_as(shape.record.as_bytes()).ok()?;
    let records = record.records.iter().map(|r| {
        let leaves = r.leaves.iter().map(|l| {
            let mut leaf = json!({"path": l.path, "type": l.kind});
            if l.len > 0 {
                leaf["len"] = l.len.into();
            }
            if !l.enum_value.is_empty() {
                leaf["enum"] = l.enum_value.as_str().into();
            }
            if l.deltas > 0 {
                leaf["deltas"] = l.deltas.into();
            }
            leaf
        });
        let mut record = json!({"leaves": list_or_null(leaves.collect())});
        if !r.event.is_empty() {
            record["event"] = r.event.as_str().into();
        }
        record
    });
    Some(json!({"half": shape.half, "direction": shape.direction, "records": list_or_null(records.collect())}))
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Resolution {
    #[serde(deserialize_with = "null_is_zero")]
    status: String,
    #[serde(deserialize_with = "null_is_zero")]
    note: String,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct SignatureReview {
    #[serde(deserialize_with = "null_is_zero")]
    model: String,
    #[serde(deserialize_with = "null_is_zero")]
    client_format: String,
    #[serde(deserialize_with = "null_is_zero")]
    direction: String,
    #[serde(deserialize_with = "null_is_zero")]
    path: String,
    #[serde(rename = "type", deserialize_with = "null_is_zero")]
    kind: String,
    #[serde(deserialize_with = "null_is_zero")]
    action: String,
}

/// The most that a decision about a finding or a signature may send.
const DECISION_LIMIT: usize = 1 << 20;

// ---------- the halves of the switcher ----------

/// Checks the upload of a switcher. The error is the status and the text of the answer.
fn read_half(body: Result<bytes::Bytes, BodyError>, gzip: bool) -> Result<HalfPayload, (u16, String)> {
    let bad = |text: &str| (400, text.to_owned());
    let too_large = || (413, "payload too large".to_owned());
    let body = body.map_err(|err| if matches!(err, BodyError::TooBig) { too_large() } else { bad("cannot read body") })?;
    let plain = decompress_half(body, gzip).map_err(|err| match err {
        HalfError::TooLarge => too_large(),
        HalfError::Broken(reason) => (400, format!("cannot decompress body: {reason}")),
    })?;
    let half = gojson::parse_as::<Option<HalfPayload>>(&plain).map_err(|_| bad("invalid json"))?.unwrap_or_default();
    validate_tool_version(&half.tool_version).map_err(|_| bad("invalid toolVersion"))?;
    validate_switcher_version(&half.switcher_version, Timestamp::now()).map_err(|err| (400, format!("invalid switcherVersion: {err}")))?;
    if !is_valid_format(&half.converter.in_format) || !is_valid_format(&half.converter.out_format) {
        return Err(bad("invalid converter formats"));
    }
    Ok(half)
}

impl Api {
    pub async fn contract_trace_half(self: &Arc<Self>, r: &mut Req, w: &mut Writer) {
        let trusted = self.is_caller_trusted(&r.ctx.principal).await;
        let gzip = r.header("Content-Encoding") == "gzip";
        let half = match read_half(r.read_body(MAX_HALF_BYTES).await, gzip) {
            Ok(half) => half,
            Err((status, text)) => return w.error(status, &text).await,
        };
        match self.captures.submit_half(r.var("id"), &r.ctx.principal.key_id, trusted, half).await {
            Ok(status) => w.write_header(status),
            Err((404, _)) => w.error(404, "trace not found").await,
            Err((status, text)) => w.error(status, text).await,
        }
    }

    /// The status of a trace, for the key that opened it or a trusted caller.
    pub async fn contract_trace_status(self: &Arc<Self>, r: &mut Req, w: &mut Writer) {
        let id = r.var("id").to_owned();
        let p = &r.ctx.principal;
        let trace = self.store.run(move |db| db.get_contract_trace(&id)).await.ok().flatten();
        let owns = |key: &str| !key.is_empty() && key == p.key_id;
        match trace {
            Some(trace) if owns(&trace.key_id) || self.is_caller_trusted(p).await => w.json(&json!({"status": trace.status})).await,
            _ => w.error(404, "trace not found").await,
        }
    }

    pub async fn contract_policy(self: &Arc<Self>, _: &mut Req, w: &mut Writer) {
        w.json(&self.consumer.get_policy().await).await;
    }

    // ---------- what intact learned ----------

    /// The contract of each model, or of one. `None` when there is none.
    pub async fn contracts_index(&self, model: &str) -> Option<Vec<Value>> {
        let only = model.to_owned();
        let read = move |db: &mut Db| {
            let mut models = BTreeSet::new();
            for sql in
                ["SELECT DISTINCT subject FROM contract_learned WHERE kind = 'model'", "SELECT DISTINCT model FROM contract_findings"]
            {
                models.extend(db.query(sql, &[]).unwrap_or_default().iter().map(|row| row.str(0)));
            }
            models.retain(|model| !model.is_empty() && (only.is_empty() || only == *model));
            models.iter().map(|model| index_entry(db, model)).collect::<Vec<_>>()
        };
        Some(self.store.run(read).await).filter(|all| !all.is_empty())
    }

    pub async fn contract_index(self: &Arc<Self>, _: &mut Req, w: &mut Writer) {
        w.json(&self.contracts_index("").await).await;
    }

    /// The learned contract of a model and the golden contract of each tool, without a hash or a length.
    pub async fn contract_of(&self, model: &str) -> Result<Value, String> {
        let name = model.to_owned();
        let read = move |db: &mut Db| {
            let learned = db.list_contract_learned("model", &name)?;
            let golden = ["claude", "codex"].map(|tool| (tool, db.list_contract_learned("tool", tool).unwrap_or_default()));
            Ok::<_, intact_store::DbError>((learned, golden))
        };
        let (learned, golden) = self.store.run(read).await.map_err(|err| err.message)?;
        let learned = learned.iter().map(|l| {
            let mut entry = json!({
                "path": l.path, "type": l.value_type, "seen": l.seen, "firstSeen": l.first_seen, "lastSeen": l.last_seen,
                "format": l.format, "direction": l.direction,
            });
            if !l.event.is_empty() {
                entry["event"] = l.event.as_str().into();
            }
            entry
        });
        let golden = golden.iter().flat_map(|(tool, learned)| {
            learned
                .iter()
                .map(move |l| json!({"tool": tool, "path": l.path, "type": l.value_type, "seen": l.seen, "direction": l.direction}))
        });
        Ok(json!({"model": model, "learned": list_or_null(learned.collect()), "golden": list_or_null(golden.collect())}))
    }

    pub async fn contract_model_details(self: &Arc<Self>, r: &mut Req, w: &mut Writer) {
        match self.contract_of(r.var("model")).await {
            Ok(contract) => w.json(&contract).await,
            Err(err) => w.error(404, &err).await,
        }
    }

    // ---------- for a trusted caller ----------

    /// Answers 404 to a caller that is not trusted: for them the route does not exist.
    async fn only_trusted(&self, r: &Req, w: &mut Writer) -> bool {
        let trusted = self.is_caller_trusted(&r.ctx.principal).await;
        if !trusted {
            w.plain_error(404, "404 page not found").await;
        }
        trusted
    }

    /// The findings of trusted traces: ?status, since.
    pub async fn contract_findings(self: &Arc<Self>, r: &mut Req, w: &mut Writer) {
        if !self.only_trusted(r, w).await {
            return;
        }
        let (status, since) = (r.query_value("status"), r.query_value("since").parse().unwrap_or(0));
        match self.store.run(move |db| db.list_contract_findings(&status, since, true)).await {
            Ok(findings) => w.json(&findings.iter().map(finding_json).collect::<Vec<_>>()).await,
            Err(err) => w.error(500, &err.message).await,
        }
    }

    /// The reduced halves of one trace, as the fixture of a test.
    pub async fn contract_fixture(self: &Arc<Self>, r: &mut Req, w: &mut Writer) {
        if !self.only_trusted(r, w).await {
            return;
        }
        let id = r.var("traceId").to_owned();
        let shapes = self.store.run(move |db| db.list_contract_shapes_for_trace(&id)).await.unwrap_or_default();
        if shapes.is_empty() {
            return w.plain_error(404, "404 page not found").await;
        }
        w.json(&json!({"traceId": r.var("traceId"), "shapes": list_or_null(shapes.iter().filter_map(shape_json).collect())})).await;
    }

    /// {"status":"fixed"|"wontfix","note"}
    pub async fn contract_resolve_finding(self: &Arc<Self>, r: &mut Req, w: &mut Writer) {
        if !self.only_trusted(r, w).await {
            return;
        }
        let Some(Resolution { status, note }) = read_object(r, DECISION_LIMIT).await else { return w.error(400, "invalid json").await };
        let who = if r.ctx.principal.admin { "session".to_owned() } else { r.ctx.principal.key_id.clone() };
        let (id, to) = (r.var("id").to_owned(), status.clone());
        match self.store.run(move |db| resolve_finding(db, &id, &to, &who, &note)).await {
            Ok(()) => w.json(&json!({"ok": true, "status": status})).await,
            Err(ResolveError::Conflict) => w.error(409, "finding status conflict").await,
            Err(ResolveError::NotFound) => w.error(404, "finding not found").await,
            Err(ResolveError::Other(reason)) => w.error(400, &reason).await,
        }
    }

    pub async fn contract_traces_list(self: &Arc<Self>, r: &mut Req, w: &mut Writer) {
        if !self.only_trusted(r, w).await {
            return;
        }
        let read =
            self.store.run(|db| db.list_recent_traces(100).map(|traces| (traces, db.get_contract_counter("dropped_traces").unwrap_or(0))));
        match read.await {
            Ok((traces, dropped)) => w.json(&object! {"traces": traces, "dropped": dropped.max(self.captures.dropped_count())}).await,
            Err(err) => w.error(500, &err.message).await,
        }
    }

    pub async fn contract_finding_history(self: &Arc<Self>, r: &mut Req, w: &mut Writer) {
        if !self.only_trusted(r, w).await {
            return;
        }
        let id = r.var("id").to_owned();
        let history = match self.store.run(move |db| db.list_finding_history(&id)).await {
            Ok(history) => history,
            Err(err) => return w.error(500, &err.message).await,
        };
        let entry = |h: &intact_store::ContractFindingHistory| {
            json!({
                "id": h.id, "finding_id": h.finding_id, "at": h.at, "who": h.who, "old_status": h.old_status, "new_status": h.new_status,
                "note": h.note,
            })
        };
        w.json(&history.iter().map(entry).collect::<Vec<_>>()).await;
    }

    /// What the judge decided of each unmatched field: ?state.
    pub async fn contract_signatures_list(self: &Arc<Self>, r: &mut Req, w: &mut Writer) {
        if !self.only_trusted(r, w).await {
            return;
        }
        let state = r.query_value("state");
        let signatures = match self.store.run(move |db| db.list_contract_signatures(&state)).await {
            Ok(signatures) => signatures,
            Err(err) => return w.error(500, &err.message).await,
        };
        let entry = |s: &intact_store::ContractSignature| {
            json!({
                "model": s.model, "client_format": s.client_format, "clientFormat": s.client_format, "direction": s.direction,
                "path": s.path, "type": s.value_type, "verdict": s.verdict, "verdict_state": s.verdict_state,
                "verdictState": s.verdict_state, "error_count": s.error_count, "judged_at": s.judged_at, "key_id": s.key_id, "first_trace_id": s.first_trace_id,
                "reducer_version": s.reducer_version,
            })
        };
        w.json(&signatures.iter().map(entry).collect::<Vec<_>>()).await;
    }

    /// A person approves or rejects a verdict of the judge. A rejected verdict, and an approved new name, are applied to
    /// the first trace when it is a trusted one.
    pub async fn contract_review_signature(self: &Arc<Self>, r: &mut Req, w: &mut Writer) {
        if !r.ctx.principal.admin {
            return w.plain_error(404, "404 page not found").await;
        }
        if !self.only_trusted(r, w).await {
            return;
        }
        let Some(b) = read_object::<SignatureReview>(r, DECISION_LIMIT).await else { return w.error(400, "invalid json").await };
        if !matches!(b.action.as_str(), "approve" | "reject") {
            return w.error(400, "action must be 'approve' or 'reject'").await;
        }
        let review = move |db: &mut Db| {
            let s = db.review_signature_verdict(&b.model, &b.client_format, &b.direction, &b.path, &b.kind, &b.action)?;
            let mapped = if b.action == "reject" {
                Some("")
            } else {
                s.verdict.strip_prefix("renamed").map(|to| to.strip_prefix(':').unwrap_or(&s.verdict))
            };
            let trace = if s.first_trace_id.is_empty() { None } else { db.get_contract_trace(&s.first_trace_id).ok().flatten() };
            if let (Some(mapped), Some(trace)) = (mapped, trace.filter(|trace| trace.trusted)) {
                let (model, client_format, direction) = (s.model.clone(), s.client_format.clone(), s.direction.clone());
                let lost =
                    Candidate { model, client_format, direction, path: s.path.clone(), kind: s.value_type.clone(), ..Candidate::default() };
                let _ = handle_lost_candidate(db, &trace, &lost, mapped);
            }
            Ok::<_, intact_store::DbError>(s)
        };
        match self.store.run(review).await {
            Ok(s) => w.json(&json!({"ok": true, "verdictState": s.verdict_state, "verdict": s.verdict})).await,
            Err(err) => w.error(500, &err.message).await,
        }
    }

    /// Prunes at the start too: a gateway that is restarted more often than daily never reaches the first tick.
    pub async fn contract_prune_loop(self: Arc<Self>) {
        loop {
            if let Err(err) = self.store.run_slow(|db| db.prune_contracts(Timestamp::now(), REDUCER_VERSION)).await {
                log!("contract prune: {err}");
            }
            tokio::time::sleep(Duration::from_secs(24 * 3600)).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::ctx::Ctx;
    use super::super::oauth::tests::{api, signed_in_api};
    use super::super::principal::Principal;
    use super::*;
    use intact_store::ContractLearned;

    #[test]
    fn a_fixture_has_no_hash() {
        let record = r#"{"records":[{"event":"done","leaves":[{"path":"a","type":"string","len":3,"hash":"cafe","deltas":2},{"path":"b","type":"string","enum":"x"}]},{"leaves":null}]}"#;
        let shape = |record: &str| ContractShape {
            half: "A".into(),
            direction: "request".into(),
            record: record.into(),
            ..ContractShape::default()
        };
        let want = json!({"half": "A", "direction": "request", "records": [
            {"event": "done", "leaves": [
                {"path": "a", "type": "string", "len": 3, "deltas": 2}, {"path": "b", "type": "string", "enum": "x"},
            ]},
            {"leaves": null},
        ]});
        assert_eq!(shape_json(&shape(record)), Some(want));
        assert_eq!(shape_json(&shape("broken")), None);
    }

    #[test]
    fn an_upload_is_checked_in_order() {
        let half = |change: &dyn Fn(&mut Value)| {
            let mut half = json!({
                "toolVersion": "2.1.0", "switcherVersion": "1.0.0+20260101T000000Z",
                "converter": {"inFormat": "anthropic", "outFormat": "gemini"},
            });
            change(&mut half);
            read_half(Ok(half.to_string().into()), false).err()
        };
        assert_eq!(half(&|_| ()), None);
        assert_eq!(half(&|h| h["toolVersion"] = "a b\n".into()), Some((400, "invalid toolVersion".into())));
        assert_eq!(half(&|h| h["converter"]["outFormat"] = "x".into()), Some((400, "invalid converter formats".into())));
        assert!(
            half(&|h| h["switcherVersion"] = "x".into())
                .is_some_and(|(status, text)| status == 400 && text.starts_with("invalid switcherVersion: "))
        );
        assert_eq!(read_half(Ok("[]".into()), false).err(), Some((400, "invalid json".into())));
        assert_eq!(read_half(Err(BodyError::TooBig), false).err(), Some((413, "payload too large".into())));
        assert!(
            read_half(Ok("no gzip".into()), true)
                .is_err_and(|(status, text)| status == 400 && text.starts_with("cannot decompress body: "))
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn the_index_has_each_model_once() {
        let api = api(&[]).await;
        assert_eq!(api.contracts_index("").await, None);
        let write = |db: &mut Db| {
            for (kind, subject, path) in [("model", "b", "y"), ("model", "b", "x"), ("tool", "claude", "t")] {
                let l = ContractLearned {
                    kind: kind.into(),
                    subject: subject.into(),
                    path: path.into(),
                    value_type: "string".into(),
                    ..ContractLearned::default()
                };
                db.upsert_contract_learned(&l).unwrap();
            }
            for (id, model, status) in [("1", "a", "open"), ("2", "b", "open"), ("3", "b", "wontfix")] {
                let f = ContractFinding {
                    id: id.into(),
                    path: id.into(),
                    model: model.into(),
                    status: status.into(),
                    ..ContractFinding::default()
                };
                db.upsert_contract_finding(&f).unwrap();
            }
        };
        api.store.run(write).await;
        let index = api.contracts_index("").await.unwrap();
        let of = |i: usize| {
            (
                index[i]["subject"].as_str().unwrap(),
                index[i]["openFindings"].as_i64().unwrap(),
                index[i]["contractVersion"].as_str().unwrap(),
            )
        };
        // printf '' | sha256sum, and printf 'x:string;y:string;' | sha256sum
        assert_eq!((index.len(), of(0), of(1)), (2, ("a", 1, "e3b0c44298fc1c149afbf4c8"), ("b", 1, B_VERSION)));
        assert_eq!(api.contracts_index("b").await.unwrap(), index[1..]);
        assert_eq!(api.contracts_index("c").await, None);
        let contract = api.contract_of("a").await.unwrap();
        assert_eq!((&contract["learned"], contract["golden"][0]["tool"].as_str()), (&Value::Null, Some("claude")));
    }

    const B_VERSION: &str = "7e5069f4dabd273dd5d78bd2";

    /// The Go tests TestContractsTraceRoutes and TestC3OpenerAccessControl.
    #[tokio::test(flavor = "current_thread")]
    async fn only_the_opener_of_a_trace_adds_its_half() {
        let api = signed_in_api(&[]).await;
        let key = |name: &'static str| {
            let api = api.clone();
            async move {
                let id = api.store.run(move |db| db.create_api_key(name, &[])).await.unwrap().id;
                Principal { key_id: id, name: name.into(), ..Principal::default() }
            }
        };
        let (opener, other, trusted, master) = (key("a").await, key("b").await, key("c").await, Principal::admin("env"));
        let id = trusted.key_id.clone();
        api.store.run(move |db| db.set_api_key_trusted(&id, true)).await.unwrap();
        let status = async |id: &'static str, p: &Principal| {
            let mut r = Req::internal(Ctx::default().by(p.clone()), "/contracts", "");
            r.vars.push(("id", id.into()));
            let mut w = Writer::memory();
            api.contract_trace_status(&mut r, &mut w).await;
            (w.status(), String::from_utf8(w.body().to_vec()).unwrap())
        };
        let submit = async |id: &'static str, p: &Principal, body: Vec<u8>, encoding: &str| {
            let mut r = Req::internal(Ctx::default().by(p.clone()), "/contracts", body);
            r.vars.push(("id", id.into()));
            intact_core::net::set_header(&mut r.headers, "Content-Encoding", encoding);
            let mut w = Writer::memory();
            api.contract_trace_half(&mut r, &mut w).await;
            w.status()
        };
        let half = json!({
            "toolRequest": r#"{"model":"test"}"#, "toolResponse": r#"{"output":"pong"}"#, "toolVersion": "1.0.0",
            "switcherVersion": "1.0.0+20260101T000000Z", "converter": {"inFormat": "anthropic", "outFormat": "openai"},
        });
        let half = half.to_string().into_bytes();
        const OF_KEY: &str = "trace-of-a-key-12345678";
        const OF_MASTER: &str = "trace-of-master-12345678";
        let _open = [
            api.captures.claim_traced(OF_KEY, &opener.key_id, false, "test", "anthropic").await.unwrap(),
            api.captures.claim_traced(OF_MASTER, "", true, "test", "anthropic").await.unwrap(),
        ];
        // A trusted key reads the status of every trace, and adds a half to none but its own.
        for (trace, caller, reads, adds) in [
            (OF_KEY, &other, 404, 404),
            (OF_KEY, &trusted, 200, 404),
            (OF_KEY, &master, 200, 404),
            (OF_MASTER, &other, 404, 404),
            ("no-such-trace-12345678", &master, 404, 404),
        ] {
            let (read, text) = status(trace, caller).await;
            assert_eq!((read, submit(trace, caller, half.clone(), "").await), (reads, adds), "{trace} {}: {text}", caller.name);
        }
        for trace in [OF_KEY, OF_MASTER] {
            let shapes = api.store.run(move |db| db.list_contract_shapes_for_trace(trace)).await.unwrap();
            assert!(shapes.is_empty());
        }
        assert_eq!(status(OF_KEY, &opener).await, (200, "{\"status\":\"capturing\"}\n".to_owned()));
        // It is held until the capture ends, and a second one is refused.
        assert_eq!(submit(OF_KEY, &opener, half.clone(), "").await, 202);
        assert_eq!(submit(OF_KEY, &opener, half, "").await, 409);
        let mut bomb = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        std::io::Write::write_all(&mut bomb, &vec![0; 5 << 20]).unwrap();
        assert_eq!(submit(OF_KEY, &opener, bomb.finish().unwrap(), "gzip").await, 413);
    }

    /// For a caller that is not trusted these routes do not exist.
    #[tokio::test(flavor = "current_thread")]
    async fn a_key_that_is_not_trusted_sees_no_route() {
        let api = signed_in_api(&[]).await;
        let key = Principal { key_id: "k1".into(), name: "k".into(), ..Principal::default() };
        for (principal, trusted) in [(key, false), (Principal::admin("session"), true)] {
            for i in 0..6 {
                let mut r = Req::internal(Ctx::default().by(principal.clone()), "/contracts", "{}");
                let mut w = Writer::memory();
                match i {
                    0 => api.contract_findings(&mut r, &mut w).await,
                    1 => api.contract_traces_list(&mut r, &mut w).await,
                    2 => api.contract_finding_history(&mut r, &mut w).await,
                    3 => api.contract_signatures_list(&mut r, &mut w).await,
                    4 => api.contract_resolve_finding(&mut r, &mut w).await,
                    _ => api.contract_review_signature(&mut r, &mut w).await,
                }
                let hidden = w.status() == 404 && w.body().starts_with(b"404 page not found");
                assert_eq!(hidden, !trusted, "{i} {}", String::from_utf8_lossy(w.body()));
            }
        }
    }
}
