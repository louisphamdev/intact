use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;

use bytes::Bytes;
use intact_core::gojson;
use intact_core::util::{self, Mutex};
use intact_store::{ContractTrace, Db, Store};
use jiff::Timestamp;
use tokio::sync::mpsc;
use tokio::task::spawn_blocking;

use crate::half::{HalfPayload, MAX_HALF_BYTES, is_tool_version, is_valid_model_id, is_valid_trace_id};
use crate::reduce::{REDUCER_VERSION, reduce};

/// The untrusted keys together have as many slots as the trusted ones.
const MAX_TRACED_SLOTS: usize = 16;
const MAX_UNTRUSTED_SLOTS_PER_KEY: usize = 2;
const MAX_UNTRUSTED_QUEUE_PER_KEY: usize = 8;
const MAX_GOLDEN_SLOTS: usize = 4;
const MAX_GOLDEN_SAMPLES_PER_DAY: usize = 3;
const MAX_GOLDEN_VERSIONS_PER_TOOL: usize = 5;
const QUEUE_SIZE: usize = 256;
/// How long a trace waits for the half of the switcher.
const OPEN_FOR: Duration = Duration::from_secs(30 * 60);

fn now_ms() -> i64 {
    Timestamp::now().as_millisecond()
}

#[derive(Default)]
struct Slots {
    trusted: usize,
    untrusted: usize,
    untrusted_by_key: HashMap<String, usize>,
    /// The sealed traces of an untrusted key that wait for the consumer.
    queued: HashMap<String, usize>,
    golden: usize,
    golden_samples: HashMap<String, usize>,
    golden_versions: HashMap<String, HashSet<String>>,
    /// The captures that are not sealed, with the half of the switcher that came before the seal.
    active: HashMap<String, Option<HalfPayload>>,
}

/// Holds the captures in their limits and joins the two halves of a trace.
///
/// A step that reads the state of a trace and changes it is one job of `store.run`. These jobs run one after
/// another, so an upload never meets a capture that is half sealed.
pub struct CaptureManager {
    pub(crate) store: Store,
    /// The secret of the hashes in the shapes.
    key: Vec<u8>,
    slots: Mutex<Slots>,
    queue: mpsc::Sender<String>,
    /// The other end of the queue, until the consumer takes it.
    pub(crate) sealed: Mutex<Option<mpsc::Receiver<String>>>,
    dropped: AtomicI64,
}

impl CaptureManager {
    pub fn new(store: Store, key: Vec<u8>) -> Arc<Self> {
        let (queue, sealed) = mpsc::channel(QUEUE_SIZE);
        Arc::new(Self { store, key, slots: Mutex::default(), queue, sealed: Mutex::new(Some(sealed)), dropped: AtomicI64::new(0) })
    }

    /// Starts the capture of a request with an X-Intact-Trace header. `None`: the request is served and not captured.
    pub async fn claim_traced(
        self: &Arc<Self>,
        trace_id: &str,
        key_id: &str,
        trusted: bool,
        model: &str,
        provider: &str,
    ) -> Option<Capture> {
        if !is_valid_trace_id(trace_id) || !is_valid_model_id(model) {
            return None;
        }
        let trace = ContractTrace { trusted, model: model.into(), ..new_trace(trace_id.into(), key_id, provider) };
        let this = self.clone();
        self.store
            .run(move |db| {
                // A trace id is good for one capture.
                if matches!(db.get_contract_trace(&trace.id), Ok(Some(_))) || !this.take_slot(&trace) {
                    return None;
                }
                let capture = Capture::new(this, &trace, None);
                let _ = db.insert_contract_trace(&trace);
                Some(capture)
            })
            .await
    }

    fn take_slot(&self, trace: &ContractTrace) -> bool {
        let slots = &mut *self.slots.lock();
        if slots.active.contains_key(&trace.id) {
            return false;
        }
        if trace.trusted {
            if slots.trusted >= MAX_TRACED_SLOTS {
                return false;
            }
            slots.trusted += 1;
        } else {
            let of_key = slots.untrusted_by_key.get(&trace.key_id).copied().unwrap_or(0);
            if slots.untrusted >= MAX_TRACED_SLOTS || of_key >= MAX_UNTRUSTED_SLOTS_PER_KEY {
                return false;
            }
            slots.untrusted += 1;
            slots.untrusted_by_key.insert(trace.key_id.clone(), of_key + 1);
        }
        slots.active.insert(trace.id.clone(), None);
        true
    }

    /// Starts the capture of a request of the real Claude Code or Codex: a few a day for each version, to learn what
    /// the tool sends when no switcher is between.
    pub async fn claim_golden(
        self: &Arc<Self>,
        key_id: &str,
        trusted: bool,
        provider: &str,
        user_agent: &str,
        endpoint: &str,
    ) -> Option<Capture> {
        if !trusted {
            return None;
        }
        let (tool, rest) = [("claude", "claude-cli/"), ("codex", "codex_cli_rs/")]
            .iter()
            .find_map(|(tool, prefix)| Some((*tool, user_agent.strip_prefix(prefix)?)))?;
        let version = rest.split([' ', '\t', '\r', '\n']).next().filter(|version| is_tool_version(version))?;
        let today = Timestamp::now().strftime("%Y-%m-%d").to_string();
        let sample = format!("{provider}:{endpoint}:{version}:{today}");

        let id = format!("golden_{}", util::random_hex::<16>());
        {
            let slots = &mut *self.slots.lock();
            if slots.golden >= MAX_GOLDEN_SLOTS || slots.golden_samples.get(&sample).is_some_and(|n| *n >= MAX_GOLDEN_SAMPLES_PER_DAY) {
                return None;
            }
            let versions = slots.golden_versions.entry(format!("{tool}:{today}")).or_default();
            if !versions.contains(version) && versions.len() >= MAX_GOLDEN_VERSIONS_PER_TOOL {
                return None;
            }
            versions.insert(version.to_owned());
            slots.golden += 1;
            *slots.golden_samples.entry(sample.clone()).or_default() += 1;
            slots.active.insert(id.clone(), None);
        }
        let trace = ContractTrace { trusted: true, tool: tool.into(), tool_version: version.into(), ..new_trace(id, key_id, provider) };
        let capture = Capture::new(self.clone(), &trace, Some(sample));
        self.store.run(move |db| _ = db.insert_contract_trace(&trace)).await;
        Some(capture)
    }

    /// Takes the half of llm-switcher. The status is 200, 202 while the capture still runs, or the refusal: 404, 409
    /// or 410.
    pub async fn submit_half(
        self: &Arc<Self>,
        trace_id: &str,
        caller_key_id: &str,
        caller_trusted: bool,
        half: HalfPayload,
    ) -> Result<u16, (u16, &'static str)> {
        let (this, id, caller) = (self.clone(), trace_id.to_owned(), caller_key_id.to_owned());
        let taken = self.store.run(move |db| this.take_half(db, &id, &caller, caller_trusted, half)).await?;
        let Some((half, trusted)) = taken else { return Ok(202) };
        self.join_half(trace_id, caller_key_id, trusted, half).await;
        Ok(200)
    }

    /// The half with the trust of the trace when it can be joined now, or `None` when it waits for the seal.
    fn take_half(
        &self,
        db: &mut Db,
        id: &str,
        caller: &str,
        caller_trusted: bool,
        half: HalfPayload,
    ) -> Result<Option<(HalfPayload, bool)>, (u16, &'static str)> {
        let Ok(Some(trace)) = db.get_contract_trace(id) else { return Err((404, "trace not found")) };
        if trace.key_id != caller || trace.key_id.is_empty() && !caller_trusted {
            return Err((404, "not opener"));
        }
        if db.list_contract_shapes_for_trace(id).unwrap_or_default().iter().any(|shape| shape.half == "switcher") {
            return Err((409, "half already stored"));
        }
        if let Some(held) = self.slots.lock().active.get_mut(id) {
            if held.is_some() {
                return Err((409, "half already held"));
            }
            *held = Some(half);
            return Ok(None);
        }
        match self.start_join(db, &trace) {
            Some(trusted) => Ok(Some((half, trusted))),
            None => Err((410, "trace not open")),
        }
    }

    /// Moves an open trace to "reducing". The result is whether its key is still trusted.
    fn start_join(&self, db: &mut Db, trace: &ContractTrace) -> Option<bool> {
        if !matches!(db.update_contract_trace_status_cas(&trace.id, "open", "reducing"), Ok(true)) {
            return None;
        }
        Some(still_trusted(db, trace))
    }

    async fn join_half(self: &Arc<Self>, trace_id: &str, key_id: &str, trusted: bool, half: HalfPayload) {
        let this = self.clone();
        let reduced = spawn_blocking(move || {
            let HalfPayload { tool_request, tool_response, tool_version, switcher_version, converter } = half;
            let shape = |body: String, sse| (!body.is_empty()).then(|| gojson::marshal_string(&reduce(body.as_bytes(), sse, &this.key)));
            let sse = tool_response.contains("event:") || tool_response.contains("data:");
            (shape(tool_request, false), shape(tool_response, sse), tool_version, switcher_version, converter)
        });
        let Ok((request, response, tool_version, switcher_version, converter)) = reduced.await else { return };
        let (this, id, key_id) = (self.clone(), trace_id.to_owned(), key_id.to_owned());
        self.store
            .run(move |db| {
                let _ =
                    db.update_contract_trace_versions(&id, &tool_version, &switcher_version, &converter.in_format, &converter.out_format);
                for (direction, shape) in [("request", request), ("response", response)] {
                    if let Some(shape) = shape {
                        let _ = db.insert_contract_shape(&id, "switcher", direction, &shape, now_ms());
                    }
                }
                if !trusted && !this.take_queue_slot(&key_id) {
                    let _ = db.update_contract_trace_status(&id, "dropped");
                    return;
                }
                if matches!(db.update_contract_trace_status_cas(&id, "reducing", "queued"), Ok(true)) {
                    this.enqueue(db, &id);
                }
            })
            .await;
    }

    fn take_queue_slot(&self, key_id: &str) -> bool {
        let mut slots = self.slots.lock();
        let queued = slots.queued.entry(key_id.to_owned()).or_default();
        let free = *queued < MAX_UNTRUSTED_QUEUE_PER_KEY;
        *queued += usize::from(free);
        free
    }

    /// The consumer is done with a trace.
    pub(crate) fn release_queue_slot(&self, key_id: &str, trusted: bool) {
        if !trusted && let Some(queued) = self.slots.lock().queued.get_mut(key_id) {
            *queued = queued.saturating_sub(1);
        }
    }

    /// Hands a sealed trace to the consumer. When its queue is full, the trace is dropped and only counted.
    pub(crate) fn enqueue(&self, db: &mut Db, trace_id: &str) {
        if self.queue.try_send(trace_id.to_owned()).is_err() {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            let _ = db.increment_contract_counter("dropped_traces", 1);
            let _ = db.update_contract_trace_status_cas(trace_id, "queued", "dropped");
        }
    }

    /// The traces that this process dropped.
    pub fn dropped_count(&self) -> i64 {
        self.dropped.load(Ordering::Relaxed)
    }
}

/// Ends a trace whose other half did not come in time.
pub(crate) async fn expire(store: Store, trace_id: String, after: Duration) {
    tokio::time::sleep(after).await;
    store.run_slow(move |db| _ = db.update_contract_trace_status_cas(&trace_id, "open", "expired")).await;
}

fn new_trace(id: String, key_id: &str, provider: &str) -> ContractTrace {
    ContractTrace {
        id,
        key_id: key_id.into(),
        created: now_ms(),
        provider: provider.into(),
        status: "capturing".into(),
        reducer_version: REDUCER_VERSION,
        ..ContractTrace::default()
    }
}

/// A key can lose its trust between the capture and the analysis. The master token has no key id.
pub(crate) fn still_trusted(db: &mut Db, trace: &ContractTrace) -> bool {
    let trusted = trace.trusted && (trace.key_id.is_empty() || db.is_key_trusted(&trace.key_id));
    if trace.trusted && !trusted {
        let _ = db.update_contract_trace_trusted(&trace.id, false);
    }
    trusted
}

/// One exchange that is recorded. It holds a slot until its end: dropped without a seal, it gives the slot back.
pub struct Capture {
    manager: Arc<CaptureManager>,
    trace_id: String,
    key_id: String,
    trusted: bool,
    /// The sample that a golden capture counts for.
    golden: Option<String>,
    request: Bytes,
    response: Vec<u8>,
    request_cut: bool,
    response_cut: bool,
    active: bool,
}

impl Capture {
    fn new(manager: Arc<CaptureManager>, trace: &ContractTrace, golden: Option<String>) -> Self {
        Self {
            manager,
            trace_id: trace.id.clone(),
            key_id: trace.key_id.clone(),
            trusted: trace.trusted,
            golden,
            request: Bytes::new(),
            response: Vec::new(),
            request_cut: false,
            response_cut: false,
            active: true,
        }
    }

    pub fn trace_id(&self) -> &str {
        &self.trace_id
    }

    /// Keeps the body of the request, up to 4 MiB. It is the memory of the server, not a copy.
    pub fn write_req(&mut self, body: Bytes) {
        self.request_cut = body.len() > MAX_HALF_BYTES;
        self.request = body.slice(..body.len().min(MAX_HALF_BYTES));
    }

    /// Adds a piece of the answer of the upstream, up to 4 MiB in all.
    pub fn write_resp(&mut self, piece: &[u8]) {
        let rest = MAX_HALF_BYTES - self.response.len();
        self.response_cut |= piece.len() > rest;
        self.response.extend_from_slice(&piece[..piece.len().min(rest)]);
    }

    /// Ends the capture after the response is written. It is not `complete` when the client or the upstream broke off.
    pub async fn seal(mut self, sse: bool, complete: bool) {
        if !complete {
            return self.abort().await;
        }
        let manager = self.manager.clone();
        let (request, response) = (std::mem::take(&mut self.request), std::mem::take(&mut self.response));
        let (request_cut, response_cut) = (self.request_cut, self.response_cut);
        let reduced = spawn_blocking(move || {
            let shape = |body: &[u8], sse, cut| {
                let mut shape = reduce(body, sse, &manager.key);
                if cut {
                    shape.mark_cut();
                }
                gojson::marshal_string(&shape)
            };
            let first = shape(&request, false, request_cut);
            drop(request);
            (first, shape(&response, sse, response_cut))
        });
        let Ok((request, response)) = reduced.await else { return };
        let (manager, trace_id, key_id) = (self.manager.clone(), self.trace_id.clone(), self.key_id.clone());
        let store = manager.store.clone();
        let golden = self.golden.is_some();
        let joined = store.run(move |db| self.commit(db, &request, &response)).await;
        if !golden {
            tokio::spawn(expire(store, trace_id.clone(), OPEN_FOR));
        }
        if let Some((half, trusted)) = joined {
            manager.join_half(&trace_id, &key_id, trusted, half).await;
        }
    }

    /// Stores the two shapes and opens the trace. The result is the half that waited, if it can be joined.
    fn commit(mut self, db: &mut Db, request: &str, response: &str) -> Option<(HalfPayload, bool)> {
        let status = if self.golden.is_some() { "queued" } else { "open" };
        let stored = db.commit_intact_shapes_and_seal(&self.trace_id, status, request, response, now_ms());
        let held = self.release(false);
        if !matches!(stored, Ok(true)) {
            let _ = db.update_contract_trace_status(&self.trace_id, "failed");
            return None;
        }
        if self.golden.is_some() {
            self.manager.enqueue(db, &self.trace_id);
            return None;
        }
        let trace =
            ContractTrace { id: self.trace_id.clone(), key_id: self.key_id.clone(), trusted: self.trusted, ..ContractTrace::default() };
        let half = held?;
        Some((half, self.manager.start_join(db, &trace)?))
    }

    /// Ends the capture of a request that got no answer to record.
    pub async fn abort(mut self) {
        self.release(true);
        let id = self.trace_id.clone();
        self.manager.store.run(move |db| _ = db.update_contract_trace_status(&id, "aborted")).await;
    }

    /// Gives the slot back. A capture that failed does not count as a golden sample.
    fn release(&mut self, failed: bool) -> Option<HalfPayload> {
        self.active = false;
        let slots = &mut *self.manager.slots.lock();
        if let Some(sample) = &self.golden {
            slots.golden -= 1;
            if failed && let Some(samples) = slots.golden_samples.get_mut(sample) {
                *samples -= 1;
            }
        } else if self.trusted {
            slots.trusted -= 1;
        } else {
            slots.untrusted -= 1;
            if let Some(of_key) = slots.untrusted_by_key.get_mut(&self.key_id) {
                *of_key -= 1;
            }
        }
        slots.active.remove(&self.trace_id).flatten()
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        if self.active {
            self.release(true);
            let id = std::mem::take(&mut self.trace_id);
            let status = if std::thread::panicking() { "failed" } else { "aborted" };
            self.manager.store.start(move |db| _ = db.update_contract_trace_status(&id, status));
        }
    }
}
