use std::fmt;

use intact_core::util;
use intact_store::{ContractFinding, ContractTrace, Db, DbError, ERR_NOT_FOUND, Result, args};
use jiff::Timestamp;

use crate::diff::{Candidate, compare_versions};
use crate::reduce::REDUCER_VERSION;

/// The start of the "who" of a status that the automatic review set.
pub const REVIEW_WHO: &str = "review:";

#[derive(Debug)]
pub enum ResolveError {
    /// The status changed at the same time, or it is the wanted one already.
    Conflict,
    NotFound,
    Other(String),
}

impl fmt::Display for ResolveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Conflict => "conflict: finding status was modified concurrently",
            Self::NotFound => ERR_NOT_FOUND,
            Self::Other(reason) => reason,
        })
    }
}

impl From<DbError> for ResolveError {
    fn from(err: DbError) -> Self {
        Self::Other(err.message)
    }
}

pub fn new_finding_id() -> String {
    format!("fnd_{}", util::random_hex::<10>())
}

/// The text of an alert has the count and the id of a finding, never a path or a version.
pub fn format_change_alert(count: usize, finding_id: &str) -> String {
    let finding = if finding_id.is_empty() { String::new() } else { format!(" (finding: {finding_id})") };
    format!("Contract change detected: {count} changes observed{finding}")
}

/// Sets a finding to "fixed" or "wontfix". It keeps the greatest version of the switcher among the trusted traces
/// of the model: only a later one can open the finding again.
pub fn resolve_finding(db: &mut Db, id: &str, status: &str, who: &str, note: &str) -> std::result::Result<(), ResolveError> {
    if !matches!(status, "fixed" | "wontfix") {
        return Err(ResolveError::Other("invalid status: must be fixed or wontfix".into()));
    }
    let finding = db.get_contract_finding(id)?.ok_or(ResolveError::NotFound)?;
    if finding.status == status {
        return Err(ResolveError::Conflict);
    }
    let versions = db.list_trusted_switcher_versions(&finding.model)?;
    let fixed_in = versions.into_iter().reduce(|best, v| if compare_versions(&v, &best).is_gt() { v } else { best }).unwrap_or_default();
    if db.update_contract_finding_status(id, &finding.status, status, who, note, &fixed_in)? { Ok(()) } else { Err(ResolveError::Conflict) }
}

/// Opens a finding for a lost field, counts one more trace on it, or opens it again.
pub fn handle_lost_candidate(db: &mut Db, trace: &ContractTrace, candidate: &Candidate, mapped_path: &str) -> Result<()> {
    if !trace.trusted {
        return Ok(());
    }
    let now = Timestamp::now().as_millisecond();
    let found = db.get_contract_finding_by_path(&candidate.model, &candidate.client_format, &candidate.direction, &candidate.path);
    let Some(finding) = found.ok().flatten() else {
        let finding = ContractFinding {
            id: new_finding_id(),
            model: candidate.model.clone(),
            client_format: candidate.client_format.clone(),
            direction: candidate.direction.clone(),
            path: candidate.path.clone(),
            reducer_version: REDUCER_VERSION,
            tool: trace.tool.clone(),
            class: "lost".into(),
            mapping: mapped_path.into(),
            confidence: 1.0,
            first_trace: trace.id.clone(),
            first_trace_trusted: true,
            last_trace: trace.id.clone(),
            exempt_trace: trace.id.clone(),
            count: 1,
            status: "open".into(),
            created_at: now,
            updated_at: now,
            ..ContractFinding::default()
        };
        db.upsert_contract_finding(&finding)?;
        let sql = "INSERT INTO contract_finding_history (finding_id, at, who, old_status, new_status, note)
			VALUES (?, ?, ?, '', 'open', ?)";
        let _ = db.exec(sql, args![finding.id, now, &trace.key_id, format!("opened by trace {}", trace.id)]);
        return Ok(());
    };

    let newer = !trace.switcher_version.is_empty()
        && !finding.fixed_in.is_empty()
        && compare_versions(&trace.switcher_version, &finding.fixed_in).is_gt();
    let open = match &*finding.status {
        "fixed" => newer && reopen(db, &finding, trace),
        "wontfix" => newer && !is_final(db, &finding.id) && reopen(db, &finding, trace),
        "expired" if !reopen(db, &finding, trace) => return Ok(()),
        _ => true,
    };
    // The shapes of the last trace of an open finding stay in the database.
    if open {
        let sql = "UPDATE contract_findings SET count = count + 1, last_trace = ?, exempt_trace = ?, updated_at = ? WHERE id = ?";
        let _ = db.exec(sql, args![&trace.id, &trace.id, now, finding.id]);
    } else {
        let _ = db.exec(
            "UPDATE contract_findings SET count = count + 1, last_trace = ?, updated_at = ? WHERE id = ?",
            args![&trace.id, now, finding.id],
        );
    }
    Ok(())
}

fn reopen(db: &mut Db, finding: &ContractFinding, trace: &ContractTrace) -> bool {
    let note = format!("reopened by trace {}", trace.id);
    db.update_contract_finding_status(&finding.id, &finding.status, "open", "system", &note, "").unwrap_or(false)
}

/// A "wontfix" of a person or of the review never opens again: a newer switcher shows the same diff that they
/// judged, so to open it would only ask once more. One that a trusted key set can open.
fn is_final(db: &mut Db, finding_id: &str) -> bool {
    let last = db.get_last_finding_history(finding_id).ok().flatten();
    last.is_some_and(|change| ["session", "master", REVIEW_WHO].iter().any(|who| change.who.starts_with(who)))
}
