use std::collections::{BTreeMap, HashMap};
use std::pin::Pin;

use intact_core::util::Mutex;
use intact_store::{ContractSignature, Db, Result, Store};
use jiff::Timestamp;

use crate::diff::{Candidate, Mapping};
use crate::findings::handle_lost_candidate;
use crate::reduce::REDUCER_VERSION;

pub type Answer<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Decides what became of the fields that a diff did not match.
pub trait Judge: Send + Sync {
    /// Without a decision model a candidate only waits.
    fn has_decision_model(&self) -> Answer<'_, bool>;

    /// The answer for each path: "lost", "normalized", "noise" or "renamed:<index in unmatched>".
    fn judge_candidates<'a>(
        &'a self,
        key_id: &'a str,
        candidates: &'a [Candidate],
        unmatched: &'a [String],
        approved: &'a [Mapping],
    ) -> Answer<'a, std::result::Result<BTreeMap<String, String>, String>>;
}

const MAX_CALLS_PER_KEY_AND_DAY: u32 = 50;
const LEASE_MS: i64 = 5 * 60 * 1000;

/// Asks the judge once for each new field, and keeps its verdict.
pub struct JudgeManager {
    store: Store,
    judge: Box<dyn Judge>,
    /// The calls for "<key id>:<day>".
    calls: Mutex<HashMap<String, u32>>,
}

impl JudgeManager {
    pub fn new(store: Store, judge: Box<dyn Judge>) -> Self {
        Self { store, judge, calls: Mutex::default() }
    }

    /// The process that held a lease is gone.
    pub(crate) fn reset_leases(db: &mut Db) -> Result<()> {
        db.exec("UPDATE contract_signatures SET lease_until = 0 WHERE verdict_state = 'pending' AND lease_until > 0", &[]).map(drop)
    }

    pub async fn process_candidates(
        &self,
        key_id: &str,
        trace_id: &str,
        candidates: Vec<Candidate>,
        unmatched: Vec<String>,
        approved: &[Mapping],
    ) {
        if candidates.is_empty() {
            return;
        }
        let has_model = self.judge.has_decision_model().await;
        let (key, trace) = (key_id.to_owned(), trace_id.to_owned());
        let to_judge = self.store.run_slow(move |db| lease(db, &key, &trace, candidates, has_model)).await;
        if to_judge.is_empty() || !self.count_call(key_id) {
            return;
        }
        let answers = self.judge.judge_candidates(key_id, &to_judge, &unmatched, approved).await.unwrap_or_default();
        let trace = trace_id.to_owned();
        self.store.run_slow(move |db| to_judge.iter().for_each(|c| keep_verdict(db, &trace, c, answers.get(&c.path), &unmatched))).await;
    }

    fn count_call(&self, key_id: &str) -> bool {
        let mut calls = self.calls.lock();
        let calls = calls.entry(format!("{key_id}:{}", Timestamp::now().strftime("%Y-%m-%d"))).or_default();
        let allowed = *calls < MAX_CALLS_PER_KEY_AND_DAY;
        *calls += u32::from(allowed);
        allowed
    }
}

/// Takes the candidates that nobody judged and nobody asks about at this moment.
fn lease(db: &mut Db, key_id: &str, trace_id: &str, candidates: Vec<Candidate>, has_model: bool) -> Vec<Candidate> {
    let now = Timestamp::now().as_millisecond();
    let until = now + LEASE_MS;
    let mut free = |c: &Candidate| {
        let known = db.get_contract_signature(&c.model, &c.client_format, &c.direction, &c.path, &c.kind).ok().flatten();
        let Some(known) = known.filter(|known| !known.model.is_empty()) else {
            let signature = ContractSignature {
                model: c.model.clone(),
                client_format: c.client_format.clone(),
                direction: c.direction.clone(),
                path: c.path.clone(),
                value_type: c.kind.clone(),
                verdict_state: "pending".into(),
                lease_until: if has_model { until } else { 0 },
                key_id: key_id.into(),
                first_trace_id: trace_id.into(),
                reducer_version: REDUCER_VERSION,
                ..ContractSignature::default()
            };
            return db.insert_contract_signature(&signature).is_ok() && has_model;
        };
        match &*known.verdict_state {
            "approved" if known.verdict == "lost" => {
                count_lost(db, trace_id, c);
                false
            }
            "pending" if has_model && known.lease_until < now => {
                db.lease_contract_signature(&c.model, &c.client_format, &c.direction, &c.path, &c.kind, until).unwrap_or(false)
            }
            _ => false,
        }
    };
    candidates.into_iter().filter(|c| free(c)).collect()
}

/// "lost" is approved at once. A person approves the other verdicts.
fn keep_verdict(db: &mut Db, trace_id: &str, c: &Candidate, answer: Option<&String>, unmatched: &[String]) {
    let verdict = match answer.map(String::as_str) {
        Some(verdict @ ("lost" | "normalized" | "noise")) => Some(verdict.to_owned()),
        Some(renamed) => renamed
            .strip_prefix("renamed:")
            .and_then(|index| unmatched.get(index.parse::<usize>().ok().filter(|n| n.to_string() == index)?))
            .map(|path| format!("renamed:{path}")),
        None => None,
    };
    // The third call without a valid answer ends in the state "error".
    let Some(verdict) = verdict else {
        let _ = db.increment_signature_error(&c.model, &c.client_format, &c.direction, &c.path, &c.kind);
        return;
    };
    let state = if verdict == "lost" { "approved" } else { "proposed" };
    let now = Timestamp::now().as_millisecond();
    let _ = db.update_signature_verdict(&c.model, &c.client_format, &c.direction, &c.path, &c.kind, &verdict, state, now);
    if verdict == "lost" {
        count_lost(db, trace_id, c);
    }
}

fn count_lost(db: &mut Db, trace_id: &str, candidate: &Candidate) {
    if let Ok(Some(trace)) = db.get_contract_trace(trace_id) {
        let _ = handle_lost_candidate(db, &trace, candidate, "");
    }
}
