//! The functions of the crate `contract` that cmd/parity/contract.go calls too. A call of contract.script or
//! drift.script runs a list of operations on a fresh database; the result is one text for each operation and the
//! tables at the end.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

use intact_contract::drift::{Observer, shape};
use intact_contract::*;
use intact_core::gojson::{self, text};
use intact_core::util;
use intact_store::{ContractTrace, Db, ShapeField, Store, args};
use serde_json::{Value, json};

use super::{Function, outcome};

pub const FUNCTIONS: &[Function] = &[
    ("drift.paths", |a| {
        let body = raw(&a[0]);
        let Some(doc) = intact_contract::json::first(&body) else { return Value::Null };
        let paths = shape::paths(&doc.value);
        if paths.len() > 1000 {
            paths.len().into()
        } else {
            paths.into_iter().map(|(path, types)| (path, Value::from(types.to_string()))).collect()
        }
    }),
    ("drift.split", |a| {
        let mut out = Vec::new();
        shape::split_sse(&raw(&a[0]), |e| {
            out.push(json!([e.name, util::hex(e.body)]));
            std::ops::ControlFlow::Continue(())
        });
        out.into()
    }),
    ("drift.names", |a| json!([shape::generated_id(text(&a[0])), shape::legacy_path(text(&a[0])).unwrap_or(text(&a[0]).to_owned())])),
    ("drift.types", |a| {
        let (mut x, y) = (shape::Types::parse(text(&a[0])), shape::Types::parse(text(&a[1])));
        let subset = x.subset_of(y);
        x |= y;
        json!([x.to_string(), subset])
    }),
    ("drift.script", |a| block_on(drift_script(&a[0]))),
    ("contract.reduce", |a| shape_text(reduce(&raw(&a[0]), a[1] == true, text(&a[2]).as_bytes())).into()),
    ("contract.diff", |a| {
        let mappings: Vec<_> = array(&a[2]).iter().map(mapping).collect();
        let noise: Vec<_> = array(&a[3]).iter().map(|n| text(n).to_owned()).collect();
        let (candidates, unmatched) = diff(&record(&a[0]), &record(&a[1]), &mappings, &noise, "m", "anthropic", "request");
        json!([gojson::marshal_string(&candidates), unmatched])
    }),
    ("contract.versions", |a| (compare_versions(text(&a[0]), text(&a[1])) as i8).into()),
    ("contract.valid", |a| {
        let v = text(&a[0]);
        let switcher = validate_switcher_version(v, "2026-09-24T12:00:00Z".parse().unwrap());
        json!([is_valid_trace_id(v), is_valid_model_id(v), is_valid_format(v), error(validate_tool_version(v)), error(switcher)])
    }),
    ("contract.half", |a| match gojson::parse_as::<HalfPayload>(&raw(&a[0])) {
        Ok(h) => {
            json!([h.tool_request, h.tool_response, h.tool_version, h.switcher_version, h.converter.in_format, h.converter.out_format])
        }
        Err(_) => "error".into(),
    }),
    ("contract.decompress", |a| match decompress_half(raw(&a[0]).into(), a[1] == true) {
        Err(_) if a[2] == true => "error".into(),
        Ok(plain) if plain.len() > 100_000 => plain.len().into(),
        result => outcome(result.map(|plain| util::hex(&plain))),
    }),
    ("contract.alert", |a| format_change_alert(int(&a[0]) as usize, text(&a[1])).into()),
    ("contract.script", |a| block_on(lab_script(&a[0]))),
];

fn int(v: &Value) -> i64 {
    v.as_i64().unwrap_or(0)
}

fn array(v: &Value) -> &[Value] {
    v.as_array().map_or(&[], Vec::as_slice)
}

fn record(v: &Value) -> ShapeRecord {
    gojson::parse_as(&gojson::marshal(v)).expect("a shape record")
}

fn mapping(v: &Value) -> Mapping {
    Mapping { in_path: text(&v["inPath"]).into(), out_path: text(&v["outPath"]).into() }
}

fn error<E: std::fmt::Display>(result: Result<(), E>) -> String {
    result.map_or_else(|err| err.to_string(), |()| String::new())
}

/// The characters U+E000 to U+E0FF stand for one byte each, so a line can hold any bytes.
fn raw(v: &Value) -> Vec<u8> {
    let mut out = Vec::new();
    for c in text(v).chars() {
        match c {
            '\u{e000}'..='\u{e0ff}' => out.push(c as u8),
            _ => out.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes()),
        }
    }
    out
}

fn block_on(script: impl Future<Output = Vec<Value>>) -> Value {
    tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap().block_on(script).into()
}

/// Prints a record as `shapeText` of the Go side does.
fn shape_text(mut shape: ShapeRecord) -> String {
    for record in &mut shape.records {
        let leaves = &mut record.leaves;
        if leaves.len() > 1000 {
            let cuts = leaves.iter().filter(|leaf| leaf.kind == "cut").count();
            *leaves = vec![Leaf { path: "many".into(), len: leaves.len(), deltas: cuts, ..Leaf::default() }];
            continue;
        }
        leaves.sort_by(|a, b| {
            let rest = |l: &Leaf| (l.kind.clone(), l.len, l.hash.clone(), l.enum_value.clone());
            a.path.cmp(&b.path).then_with(|| if a.path.contains("{*}") { rest(a).cmp(&rest(b)) } else { std::cmp::Ordering::Equal })
        });
    }
    gojson::marshal_string(&shape)
}

async fn table(store: &Store, sql: String) -> Vec<String> {
    let rows = store.run_slow(move |db| db.query(&sql, &[])).await;
    rows.map_or_else(|err| vec![err.message], |rows| rows.iter().map(|row| row.str(0).replace('\u{fffd}', "")).collect())
}

fn columns(names: &str) -> String {
    let all: Vec<_> = names.split(' ').map(|name| format!("quote({name})")).collect();
    format!("SELECT {}", all.join(" || ' ' || "))
}

async fn drift_script(ops: &Value) -> Vec<Value> {
    let store = Store::open(":memory:").unwrap();
    let mut observer = Observer::new(store.clone()).await;
    let fields = |observer: &Observer, dir: &str, provider: &str, endpoint: &str| {
        let line = |f: ShapeField| {
            format!("{} {} {} {} {} {} {} {}", f.key, f.path, f.kind, f.seen, f.first_obs, f.last_obs, f.gone, !f.last_at.is_empty())
        };
        let mut out: Vec<_> = observer.fields(dir, provider, endpoint).into_iter().map(line).collect();
        out.sort();
        out
    };
    let mut out = Vec::new();
    for op in array(ops) {
        let [dir, provider, endpoint, client] = ["dir", "provider", "endpoint", "client"].map(|name| text(&op[name]));
        let (body, sse) = (raw(&op["body"]), op["sse"] == true);
        match text(&op["op"]) {
            "observe" => {
                for _ in 0..int(&op["times"]) {
                    match client {
                        "" => observer.observe(dir, provider, endpoint, body.clone().into(), sse),
                        _ => observer.observe_from(dir, provider, client, endpoint, body.clone().into(), sse),
                    }
                }
                store.run_slow(|_| ()).await;
            }
            "seed" => out.push(observer.seed(dir, provider, endpoint, body.into(), sse).await.into()),
            "flush" => observer.flush().await,
            "load" => {
                let counts = BTreeMap::from([(dir.to_owned(), int(&op["times"]))]);
                let fields: Vec<_> = array(&op["fields"]).iter().map(shape_field).collect();
                store.run_slow(move |db| db.save_shapes(&counts, &fields)).await.unwrap();
                observer = Observer::new(store.clone()).await;
            }
            "fields" => out.push(fields(&observer, dir, provider, endpoint).into()),
            other => panic!("no operation {other}"),
        }
    }
    observer.flush().await;
    out.push(fields(&observer, "", "", "").into());
    for sql in [
        columns("key observations") + " FROM shape_keys ORDER BY key",
        columns("key path type seen first_obs last_obs gone last_at<>'' legacy") + " FROM shape_fields ORDER BY key, path",
        columns("at<>'' direction provider endpoint event path kind old_type new_type sample client client_key_id acked")
            + " FROM shape_changes ORDER BY direction, provider, endpoint, client, event, path, kind, id",
    ] {
        out.push(table(&store, sql).await.into());
    }
    out
}

fn shape_field(v: &Value) -> ShapeField {
    ShapeField {
        key: text(&v["key"]).into(),
        path: text(&v["path"]).into(),
        kind: text(&v["type"]).into(),
        seen: int(&v["seen"]),
        first_obs: int(&v["firstObs"]),
        last_obs: int(&v["lastObs"]),
        gone: v["gone"] == true,
        last_at: text(&v["lastAt"]).into(),
        legacy: v["legacy"] == true,
    }
}

/// Gives the wanted answers and writes down what it was asked.
#[derive(Default)]
struct LabJudge {
    op: Mutex<Value>,
    asked: Mutex<Vec<String>>,
}

struct Shared(Arc<LabJudge>);

impl Judge for Shared {
    fn has_decision_model(&self) -> Answer<'_, bool> {
        let has = self.0.op.lock().unwrap()["noModel"] != true;
        Box::pin(async move { has })
    }

    fn judge_candidates<'a>(
        &'a self,
        key_id: &'a str,
        candidates: &'a [Candidate],
        unmatched: &'a [String],
        approved: &'a [Mapping],
    ) -> Answer<'a, Result<BTreeMap<String, String>, String>> {
        self.0.asked.lock().unwrap().push(gojson::marshal_string(&(key_id, candidates, unmatched, approved)));
        let op = self.0.op.lock().unwrap().clone();
        Box::pin(async move {
            if op["fail"] == true {
                return Err("timeout".into());
            }
            let answer = |c: &Candidate| {
                [&*c.path, "*"].iter().find_map(|path| op["answers"][*path].as_str()).map(|v| (c.path.clone(), v.to_owned()))
            };
            Ok(candidates.iter().filter_map(answer).collect())
        })
    }
}

/// Everything that a restart of the server replaces.
struct Lab {
    store: Store,
    judge: Arc<LabJudge>,
    alerts: Arc<Mutex<Vec<String>>>,
    captures: Arc<CaptureManager>,
    consumer: Arc<Consumer>,
    open: HashMap<String, Capture>,
    /// (name, id) of each API key.
    keys: Vec<(String, String)>,
}

fn parts(store: &Store, judge: &Arc<LabJudge>, alerts: &Arc<Mutex<Vec<String>>>) -> (Arc<CaptureManager>, Arc<Consumer>) {
    let captures = CaptureManager::new(store.clone(), b"key".to_vec());
    let alerts = alerts.clone();
    let alert = move |model: &str, tool: &str, text: &str| alerts.lock().unwrap().push(format!("{model} {tool} {text}"));
    let judge = JudgeManager::new(store.clone(), Box::new(Shared(judge.clone())));
    let consumer = Consumer::new(&captures, Some(judge), Box::new(alert));
    (captures, consumer)
}

impl Lab {
    fn key_of(&self, name: &str) -> String {
        self.keys.iter().find(|(known, _)| known == name).map_or(name, |(_, id)| id).to_owned()
    }

    fn clean(&self, text: &str) -> String {
        let mut out = self.keys.iter().fold(text.to_owned(), |text, (name, id)| text.replace(id, name));
        for (prefix, len) in [("fnd_", 20), ("golden_", 32)] {
            let mut from = 0;
            while let Some(at) = out[from..].find(prefix).map(|at| from + at) {
                let id = at + prefix.len();
                if out.as_bytes().get(id..id + len).is_some_and(|id| id.iter().all(u8::is_ascii_hexdigit)) {
                    out.replace_range(at + 4..id + len, "");
                }
                from = at + 4;
            }
        }
        out
    }

    async fn db<T: Send + 'static>(&self, work: impl FnOnce(&mut Db) -> intact_store::Result<T> + Send + 'static) -> Result<T, String> {
        self.store.run(work).await.map_err(|err| err.message)
    }

    async fn run(&mut self, op: &Value) -> String {
        let [id, path, model] = ["id", "path", "model"].map(|name| text(&op[name]).to_owned());
        let (key, trusted, provider, endpoint) =
            (self.key_of(text(&op["key"])), op["trusted"] == true, text(&op["provider"]), text(&op["endpoint"]).to_owned());
        match text(&op["op"]) {
            "key" => {
                let name = id.clone();
                let made = self.db(move |db| {
                    let key = db.create_api_key(&name, &[])?;
                    db.set_api_key_trusted(&key.id, trusted)?;
                    Ok(key.id)
                });
                let made = made.await.unwrap();
                self.keys.push((id, made));
                String::new()
            }
            "trust" => error(self.db(move |db| db.set_api_key_trusted(&key, trusted).map(drop)).await),
            claim @ ("claim" | "golden") => {
                let capture = match claim {
                    "claim" => self.captures.claim_traced(&id, &key, trusted, &model, provider).await,
                    _ => self.captures.claim_golden(&key, trusted, provider, text(&op["agent"]), &endpoint).await,
                };
                let claimed = capture.is_some();
                self.open.extend(capture.map(|capture| (id, capture)));
                claimed.to_string()
            }
            half @ ("req" | "resp") => {
                let Some(capture) = self.open.get_mut(&id) else { return "no capture".into() };
                let mut body = vec![b' '; int(&op["fill"]) as usize];
                body.extend(raw(&op["body"]));
                if half == "req" {
                    capture.write_req(body.into())
                } else {
                    capture.write_resp(&body)
                }
                String::new()
            }
            end @ ("seal" | "abort") => {
                let Some(capture) = self.open.remove(&id) else { return "no capture".into() };
                if end == "abort" {
                    capture.abort().await
                } else {
                    capture.seal(op["sse"] == true, op["complete"] == true).await
                }
                String::new()
            }
            "half" => {
                let half = gojson::parse_as(&gojson::marshal(&op["half"])).unwrap();
                let (code, text) =
                    self.captures.submit_half(&id, &key, trusted, half).await.map_or_else(|refused| refused, |code| (code, ""));
                format!("{code} {text}")
            }
            "insert" => self.insert(op, &id, &key).await,
            "process" => {
                for id in table(&self.store, "SELECT id FROM contract_traces WHERE status = 'queued' ORDER BY rowid".into()).await {
                    self.consumer.process(&id).await;
                }
                String::new()
            }
            "judge" => {
                *self.judge.op.lock().unwrap() = op.clone();
                String::new()
            }
            "leases" => {
                let until = int(&op["times"]);
                error(
                    self.db(move |db| {
                        db.exec("UPDATE contract_signatures SET lease_until = ? WHERE verdict_state = 'pending'", args![until]).map(drop)
                    })
                    .await,
                )
            }
            "resolve" => {
                let sql =
                    format!("SELECT id FROM contract_findings WHERE path = '{path}' ORDER BY model, client_format, direction LIMIT 1");
                let id = table(&self.store, sql).await.pop().unwrap_or("unknown".into());
                let (status, who) = (text(&op["status"]).to_owned(), self.key_of(text(&op["who"])));
                error(self.store.run(move |db| resolve_finding(db, &id, &status, &who, "note")).await)
            }
            "review" => {
                let (kind, action) = (text(&op["type"]).to_owned(), text(&op["action"]).to_owned());
                let result = self.db(move |db| {
                    let signature = db.review_signature_verdict(&model, "anthropic", &endpoint, &path, &kind, &action)?;
                    let Some(trace) = db.get_contract_trace(&signature.first_trace_id)? else { return Ok("no trace") };
                    let target =
                        if action == "reject" { "" } else { signature.verdict.strip_prefix("renamed:").unwrap_or(&signature.verdict) };
                    let candidate = Candidate {
                        path: signature.path,
                        kind: signature.value_type,
                        model: signature.model,
                        client_format: signature.client_format,
                        direction: signature.direction,
                        ..Candidate::default()
                    };
                    handle_lost_candidate(db, &trace, &candidate, target).map(|()| "")
                });
                result.await.map_or_else(|err| err, str::to_owned)
            }
            "policy" => gojson::marshal_string(&self.consumer.get_policy().await),
            "restart" => {
                // A capture of a process that died does not end.
                self.open.drain().for_each(|(_, capture)| std::mem::forget(capture));
                (self.captures, self.consumer) = parts(&self.store, &self.judge, &self.alerts);
                error(self.consumer.startup_recovery().await)
            }
            other => panic!("no operation {other}"),
        }
    }

    async fn insert(&self, op: &Value, id: &str, key: &str) -> String {
        for i in 0..int(&op["times"]) as u8 {
            let n = String::from_utf8(vec![b'a' + i / 26, b'a' + i % 26]).unwrap();
            let t = &op["trace"];
            let field = |name: &str| text(&t[name]).to_owned();
            let trace = ContractTrace {
                id: id.replace("%n", &n),
                key_id: key.to_owned(),
                trusted: t["trusted"] == true,
                created: int(&t["created"]),
                provider: field("provider"),
                model: field("model"),
                client_format: field("clientFormat"),
                upstream_format: field("upstreamFormat"),
                tool: field("tool"),
                tool_version: field("toolVersion"),
                switcher_version: field("switcherVersion"),
                status: field("status"),
                reducer_version: int(&t["reducerVersion"]),
                direction: field("direction"),
            };
            let shapes: Vec<_> =
                array(&op["shapes"]).iter().map(|s| ["half", "direction", "record"].map(|name| text(&s[name]).replace("%n", &n))).collect();
            let inserted = self.db(move |db| {
                db.insert_contract_trace(&trace)?;
                shapes.iter().try_for_each(|[half, direction, record]| db.insert_contract_shape(&trace.id, half, direction, record, 1))
            });
            if inserted.await.is_err() {
                return "not new".into();
            }
        }
        String::new()
    }
}

async fn lab_script(ops: &Value) -> Vec<Value> {
    let store = Store::open(":memory:").unwrap();
    let (judge, alerts) = (Arc::new(LabJudge { op: Mutex::new(json!({})), ..LabJudge::default() }), Arc::default());
    let (captures, consumer) = parts(&store, &judge, &alerts);
    consumer.startup_recovery().await.unwrap();
    let mut lab = Lab { store, judge, alerts, captures, consumer, open: HashMap::new(), keys: Vec::new() };
    let mut out = Vec::new();
    for op in array(ops) {
        let result = lab.run(op).await;
        let states =
            table(&lab.store, "SELECT id || '=' || status || trusted FROM contract_traces ORDER BY rowid DESC LIMIT 12".into()).await;
        out.push(lab.clean(&format!("{} {result} | {}", text(&op["op"]), states.join(" "))).into());
    }
    let sql = "SELECT trace_id || ' ' || half || ' ' || direction || ' ' || (created_at > 0) || ' ' || record \
               FROM contract_shapes ORDER BY trace_id, half, direction";
    let mut shapes = table(&lab.store, sql.into()).await;
    for line in &mut shapes {
        if let Some(at) = line.find('{')
            && let Ok(record) = gojson::parse_as(&line.as_bytes()[at..])
        {
            line.replace_range(at.., &shape_text(record));
        }
    }
    shapes.sort_by_key(|line| lab.clean(line));
    let sql = |names: &str, rest: &str| format!("{} FROM {rest}", columns(names));
    let tables = [
        table(
            &lab.store,
            sql(
                "id key_id trusted created>0 provider model client_format upstream_format tool tool_version \
                 switcher_version status reducer_version direction",
                "contract_traces ORDER BY rowid",
            ),
        )
        .await,
        shapes,
        table(
            &lab.store,
            sql(
                "kind subject direction half format event path type seen first_seen>0 last_seen>=first_seen gone \
                 reducer_version key_id first_trace_id",
                "contract_learned ORDER BY kind, subject, direction, half, format, event, path",
            ),
        )
        .await,
        table(
            &lab.store,
            sql(
                "model client_format direction path type verdict verdict_state error_count judged_at>0 lease_until>1000 \
                 key_id first_trace_id reducer_version",
                "contract_signatures ORDER BY model, client_format, direction, path, type",
            ),
        )
        .await,
        table(
            &lab.store,
            sql(
                "id model client_format direction path reducer_version tool class mapping confidence first_trace \
                 first_trace_trusted last_trace exempt_trace count status fixed_in clean_traces created_at>0 updated_at>=created_at",
                "contract_findings ORDER BY model, client_format, direction, path",
            ),
        )
        .await,
        table(
            &lab.store,
            sql(
                "path at>0 who old_status new_status note",
                "contract_finding_history JOIN contract_findings f ON f.id = finding_id ORDER BY contract_finding_history.id",
            ),
        )
        .await,
        table(&lab.store, sql("name count updated_at>0", "contract_counters ORDER BY name")).await,
        lab.judge.asked.lock().unwrap().clone(),
        lab.alerts.lock().unwrap().clone(),
        vec![lab.captures.dropped_count().to_string()],
    ];
    out.extend(tables.iter().map(|lines| lines.iter().map(|line| lab.clean(line)).collect::<Vec<_>>().join("\n").into()));
    out
}
