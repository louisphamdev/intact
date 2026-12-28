use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use intact_core::gojson;
use intact_core::util::Mutex;
use intact_store::{ContractLearned, ContractTrace, Db, Result, Store, args};
use jiff::Timestamp;
use serde::Serialize;

use crate::capture::{CaptureManager, still_trusted};
use crate::diff::{Candidate, Mapping, diff};
use crate::findings::format_change_alert;
use crate::judge::JudgeManager;
use crate::reduce::{REDUCER_VERSION, ShapeRecord};

/// A path that was missing in so many records in a row is a change.
const GONE_AFTER: u32 = 20;
/// So many traces of a changed model are sampled at the full rate.
const WATCH_TRACES: u32 = 20;
const ALERT_EVERY: Duration = Duration::from_secs(6 * 60 * 60);

/// Gets the model, the tool and the text.
pub type Alert = Box<dyn Fn(&str, &str, &str) + Send + Sync>;

/// Analyses the sealed traces, one after another.
pub struct Consumer {
    store: Store,
    captures: Arc<CaptureManager>,
    judge: Option<JudgeManager>,
    alert: Alert,
    known: Mutex<Known>,
}

#[derive(Default)]
struct Known {
    /// "<kind>:<subject>:<direction>" → path → for how many records in a row it was missing.
    paths: HashMap<String, HashMap<String, u32>>,
    /// The events of each format and the versions of each tool.
    events: HashMap<String, HashSet<String>>,
    versions: HashMap<String, HashSet<String>>,
    alerted: HashMap<String, Instant>,
    /// For how many traces a changed model stays at the full rate.
    changed_models: HashMap<String, u32>,
    changed_tools: HashSet<String>,
}

/// How many of its requests a switcher sends with a trace.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PolicyInfo {
    pub models: BTreeMap<String, f64>,
    pub default: f64,
    pub changed_models: usize,
    pub changed_tools: usize,
}

/// The place of an untrusted trace in the queue. It is free when the trace is done, also after a panic.
struct QueueSlot {
    captures: Arc<CaptureManager>,
    key_id: String,
    trusted: bool,
}

impl Drop for QueueSlot {
    fn drop(&mut self) {
        self.captures.release_queue_slot(&self.key_id, self.trusted);
    }
}

/// What is left to do for a trace after its shapes are compared.
struct Compared {
    trace: ContractTrace,
    answer: Option<ShapeRecord>,
    candidates: Vec<Candidate>,
    unmatched: Vec<String>,
    approved: Vec<Mapping>,
    _slot: QueueSlot,
}

impl Consumer {
    pub fn new(captures: &Arc<CaptureManager>, judge: Option<JudgeManager>, alert: Alert) -> Arc<Self> {
        Arc::new(Self { store: captures.store.clone(), captures: captures.clone(), judge, alert, known: Mutex::default() })
    }

    /// Takes the sealed traces from now on.
    pub fn start(self: &Arc<Self>) {
        let Some(mut sealed) = self.captures.sealed.lock().take() else { return };
        let this = self.clone();
        tokio::spawn(async move {
            while let Some(trace_id) = sealed.recv().await {
                this.process(&trace_id).await;
            }
        });
    }

    /// Ends the traces that the last process left, and analyses those that it had queued.
    pub async fn startup_recovery(self: &Arc<Self>) -> Result<()> {
        let queued = self.store.run_slow(|db| {
            db.reset_startup_traces()?;
            JudgeManager::reset_leases(db)?;
            db.query("SELECT id FROM contract_traces WHERE status = 'queued' ORDER BY created ASC", &[])
        });
        for row in queued.await? {
            self.process(&row.str(0)).await;
        }
        Ok(())
    }

    /// Analyses one trace. A panic ends this trace only.
    pub async fn process(self: &Arc<Self>, trace_id: &str) {
        if tokio::spawn(self.clone().analyse(trace_id.to_owned())).await.is_err() {
            let id = trace_id.to_owned();
            self.store.run_slow(move |db| _ = db.update_contract_trace_status(&id, "failed")).await;
        }
    }

    async fn analyse(self: Arc<Self>, trace_id: String) {
        let this = self.clone();
        let Some(mut work) = self.store.run_slow(move |db| this.compare(db, &trace_id)).await else { return };
        if let Some(judge) = &self.judge {
            let (candidates, unmatched) = (std::mem::take(&mut work.candidates), std::mem::take(&mut work.unmatched));
            judge.process_candidates(&work.trace.key_id, &work.trace.id, candidates, unmatched, &work.approved).await;
        }
        let this = self.clone();
        let done = move |db: &mut Db| {
            if let Some(answer) = &work.answer {
                this.learn(db, &work.trace, answer, "response");
            }
            let _ = db.update_contract_trace_status(&work.trace.id, "done");
        };
        self.store.run_slow(done).await;
    }

    /// `None`: the trace needs no judge, and it is done.
    fn compare(&self, db: &mut Db, trace_id: &str) -> Option<Compared> {
        let trace = db.get_contract_trace(trace_id).ok()?.filter(|trace| trace.status == "queued")?;
        let slot = QueueSlot { captures: self.captures.clone(), key_id: trace.key_id.clone(), trusted: trace.trusted };
        let end = |db: &mut Db, status| {
            let _ = db.update_contract_trace_status(trace_id, status);
            None
        };
        if is_golden(&trace) {
            for shape in db.list_contract_shapes_for_trace(trace_id).unwrap_or_default().iter().filter(|shape| shape.half == "intact") {
                if let Ok(record) = gojson::parse_as(shape.record.as_bytes()) {
                    self.learn(db, &trace, &record, &shape.direction);
                }
            }
            return end(db, "done");
        }
        // An untrusted trace teaches nothing, asks no judge and opens no finding.
        if !still_trusted(db, &trace) {
            return end(db, "done");
        }
        let Ok(shapes) = db.list_contract_shapes_for_trace(trace_id) else { return end(db, "failed") };
        let mut records: HashMap<(&str, &str), ShapeRecord> = HashMap::new();
        for shape in &shapes {
            if let Ok(record) = gojson::parse_as(shape.record.as_bytes()) {
                records.insert((&shape.half, &shape.direction), record);
            }
        }
        let mut work = Compared { trace, answer: None, candidates: Vec::new(), unmatched: Vec::new(), approved: Vec::new(), _slot: slot };
        for (direction, input, output) in [("request", "switcher", "intact"), ("response", "intact", "switcher")] {
            let (model, format) = (&work.trace.model, &work.trace.client_format);
            let (mappings, noise) = approved(db, model, direction);
            if let (Some(input), Some(output)) = (records.get(&(input, direction)), records.get(&(output, direction))) {
                let (candidates, unmatched) = diff(input, output, &mappings, &noise, model, format, direction);
                count_clean_trace(db, model, direction, output);
                work.candidates.extend(candidates);
                work.unmatched.extend(unmatched);
            }
            work.approved.extend(mappings);
        }
        work.answer = records.remove(&("intact", "response"));
        Some(work)
    }

    /// Learns the paths of a record and looks for a change: a new path, event or version, or a path that went away.
    fn learn(&self, db: &mut Db, trace: &ContractTrace, record: &ShapeRecord, direction: &str) {
        let (kind, subject) = if is_golden(trace) { ("tool", &trace.tool) } else { ("model", &trace.model) };
        // A record that was cut would show its missing paths as gone.
        if record.has_cut_leaf() || subject.is_empty() {
            return;
        }
        let name = format!("{kind}:{subject}:{direction}");
        if !self.known.lock().paths.contains_key(&name) {
            let learned = db.list_contract_learned(kind, subject).unwrap_or_default();
            let paths = learned.into_iter().filter(|row| row.direction == direction).map(|row| (row.path, 0)).collect();
            self.known.lock().paths.insert(name.clone(), paths);
        }

        // The type and the count of each (event, path): the database gets one statement for all the leaves of a list.
        let mut seen: BTreeMap<(&str, &str), (&str, i64)> = BTreeMap::new();
        for record in &record.records {
            for leaf in record.leaves.iter().filter(|leaf| leaf.kind != "invalid") {
                let row = seen.entry((&record.event, &leaf.path)).or_default();
                *row = (&leaf.kind, row.1 + 1);
            }
        }
        let changes = self.known.lock().changes(trace, kind, &name, record, &seen);
        let now = Timestamp::now().as_millisecond();
        for ((event, path), (value_type, count)) in seen {
            let _ = db.upsert_contract_learned(&ContractLearned {
                kind: kind.into(),
                subject: subject.clone(),
                direction: direction.into(),
                half: "intact".into(),
                format: trace.upstream_format.clone(),
                event: event.into(),
                path: path.into(),
                value_type: value_type.into(),
                seen: count,
                first_seen: now,
                last_seen: now,
                gone: 0,
                reducer_version: REDUCER_VERSION,
                key_id: trace.key_id.clone(),
                first_trace_id: trace.id.clone(),
            });
        }
        if changes > 0 && self.known.lock().alert_is_due(subject) {
            (self.alert)(&trace.model, &trace.tool, &format_change_alert(changes, ""));
        }
    }

    pub async fn get_policy(&self) -> PolicyInfo {
        let findings = self.store.run(|db| db.list_contract_findings("open", 0, true)).await.unwrap_or_default();
        let known = self.known.lock();
        let changed = known.changed_models.iter().filter(|(_, traces)| **traces > 0).map(|(model, _)| model.clone());
        let mut models: BTreeMap<String, f64> = changed.map(|model| (model, 1.0)).collect();
        let changed_models = models.len();
        // A lost field is confirmed by ten traces that have it.
        let lost = findings.into_iter().filter(|f| f.class == "lost" && f.clean_traces < 10);
        models.extend(lost.map(|f| (f.model, 1.0)));
        PolicyInfo { models, default: 0.02, changed_models, changed_tools: known.changed_tools.len() }
    }
}

impl Known {
    /// Adds what a record shows and returns how many changes it has.
    fn changes(
        &mut self,
        trace: &ContractTrace,
        kind: &str,
        name: &str,
        record: &ShapeRecord,
        seen: &BTreeMap<(&str, &str), (&str, i64)>,
    ) -> usize {
        let mut changes = 0;
        // The first record of a subject, of a format or of a tool is no change.
        let mut add = |known: &mut HashSet<String>, was_empty: bool, value: &str| {
            let new = known.insert(value.to_owned()) && !was_empty;
            changes += usize::from(new);
            new
        };
        let events = self.events.entry(trace.upstream_format.clone()).or_default();
        let was_empty = events.is_empty();
        for record in record.records.iter().filter(|record| !record.event.is_empty()) {
            add(events, was_empty, &record.event);
        }
        if !trace.tool.is_empty() && !trace.tool_version.is_empty() {
            let versions = self.versions.entry(trace.tool.clone()).or_default();
            let was_empty = versions.is_empty();
            if add(versions, was_empty, &trace.tool_version) {
                self.changed_tools.insert(trace.tool.clone());
            }
        }

        let paths = self.paths.entry(name.to_owned()).or_default();
        let was_empty = paths.is_empty();
        paths.values_mut().for_each(|missing| *missing += 1);
        for (_, path) in seen.keys() {
            if paths.insert((*path).to_owned(), 0).is_none() && !was_empty {
                changes += 1;
            }
        }
        changes += paths.values().filter(|missing| **missing == GONE_AFTER).count();

        if kind == "model" {
            let watched = self.changed_models.entry(trace.model.clone()).or_default();
            *watched = if changes > 0 { WATCH_TRACES } else { watched.saturating_sub(1) };
        }
        changes
    }

    fn alert_is_due(&mut self, subject: &str) -> bool {
        let due = self.alerted.get(subject).is_none_or(|last| last.elapsed() >= ALERT_EVERY);
        if due {
            self.alerted.insert(subject.to_owned(), Instant::now());
        }
        due
    }
}

/// The capture of the real tool, which has no half of a switcher.
fn is_golden(trace: &ContractTrace) -> bool {
    matches!(&*trace.tool, "claude" | "codex") && trace.switcher_version.is_empty()
}

/// The renames and the noise that the diff of a model takes as known.
fn approved(db: &mut Db, model: &str, direction: &str) -> (Vec<Mapping>, Vec<String>) {
    let (mut mappings, mut noise) = (Vec::new(), Vec::new());
    let sql = "SELECT path, verdict FROM contract_signatures
		WHERE model = ? AND direction = ? AND verdict_state = 'approved'";
    for row in db.query(sql, args![model, direction]).unwrap_or_default() {
        let (path, verdict) = (row.str(0), row.str(1));
        if let Some(out_path) = verdict.strip_prefix("renamed:") {
            mappings.push(Mapping { in_path: path, out_path: out_path.into() });
        } else if verdict == "noise" {
            noise.push(path);
        }
    }
    let sql = "SELECT path, mapping FROM contract_findings
		WHERE model = ? AND direction = ? AND mapping != ''";
    let rows = db.query(sql, args![model, direction]).unwrap_or_default();
    mappings.extend(rows.iter().map(|row| Mapping { in_path: row.str(0), out_path: row.str(1) }));
    (mappings, noise)
}

/// A trace that has the field of an open finding speaks for it.
fn count_clean_trace(db: &mut Db, model: &str, direction: &str, output: &ShapeRecord) {
    let Ok(findings) = db.list_contract_findings("open", 0, true) else { return };
    for finding in findings.iter().filter(|f| f.model == model && f.direction == direction) {
        if output.records.iter().flat_map(|record| &record.leaves).any(|leaf| leaf.path == finding.path) {
            let _ = db.increment_finding_clean_traces(&finding.id);
        }
    }
}
