//! The records of the contract analysis: traces, their reduced shapes, findings, learned paths and verdicts.

use intact_core::util;
use serde::Serialize;

use crate::args;
use crate::db::{Db, DbError, Result, Row, Val};
use crate::{NO_ROWS, NilVec, Verdict, now_ms};

/// The metadata of one proxied or golden exchange.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct ContractTrace {
    pub id: String,
    #[serde(rename = "keyId")]
    pub key_id: String,
    pub trusted: bool,
    pub created: i64,
    pub provider: String,
    pub model: String,
    #[serde(rename = "clientFormat")]
    pub client_format: String,
    #[serde(rename = "upstreamFormat")]
    pub upstream_format: String,
    pub tool: String,
    #[serde(rename = "toolVersion")]
    pub tool_version: String,
    #[serde(rename = "switcherVersion")]
    pub switcher_version: String,
    pub status: String,
    #[serde(rename = "reducerVersion")]
    pub reducer_version: i64,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub direction: String,
}

/// The reduced shape record of one half.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct ContractShape {
    #[serde(rename = "traceId")]
    pub trace_id: String,
    pub half: String,
    pub direction: String,
    pub record: String,
    #[serde(rename = "createdAt")]
    pub created_at: i64,
}

/// A field on which the switcher and intact differ.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct ContractFinding {
    pub id: String,
    pub model: String,
    #[serde(rename = "clientFormat")]
    pub client_format: String,
    pub direction: String,
    pub path: String,
    #[serde(rename = "reducerVersion")]
    pub reducer_version: i64,
    pub tool: String,
    pub class: String,
    pub mapping: String,
    pub confidence: f64,
    #[serde(rename = "firstTrace")]
    pub first_trace: String,
    #[serde(rename = "first_trace_trusted")]
    pub first_trace_trusted: bool,
    #[serde(rename = "lastTrace")]
    pub last_trace: String,
    #[serde(rename = "exemptTrace")]
    pub exempt_trace: String,
    pub count: i64,
    pub status: String,
    #[serde(rename = "fixedIn")]
    pub fixed_in: String,
    #[serde(rename = "cleanTraces")]
    pub clean_traces: i64,
    #[serde(rename = "createdAt")]
    pub created_at: i64,
    #[serde(rename = "updatedAt")]
    pub updated_at: i64,
    #[serde(rename = "reviewCause")]
    pub review_cause: String,
    #[serde(rename = "reviewConf")]
    pub review_conf: f64,
    #[serde(rename = "reviewBy")]
    pub review_by: String,
    #[serde(rename = "reviewNote")]
    pub review_note: String,
    #[serde(rename = "reviewResolved")]
    pub review_resolved: bool,
    #[serde(rename = "reviewedAt")]
    pub reviewed_at: i64,
}

/// A status change of a finding.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct ContractFindingHistory {
    pub id: i64,
    #[serde(rename = "findingId")]
    pub finding_id: String,
    pub at: i64,
    pub who: String,
    #[serde(rename = "oldStatus")]
    pub old_status: String,
    #[serde(rename = "newStatus")]
    pub new_status: String,
    pub note: String,
}

/// A field structure observed in trusted traffic.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct ContractLearned {
    pub kind: String,
    pub subject: String,
    pub direction: String,
    pub half: String,
    pub format: String,
    pub event: String,
    pub path: String,
    #[serde(rename = "type")]
    pub value_type: String,
    pub seen: i64,
    #[serde(rename = "firstSeen")]
    pub first_seen: i64,
    #[serde(rename = "lastSeen")]
    pub last_seen: i64,
    pub gone: i64,
    #[serde(rename = "reducerVersion")]
    pub reducer_version: i64,
    #[serde(rename = "keyId")]
    pub key_id: String,
    #[serde(rename = "firstTraceId")]
    pub first_trace_id: String,
}

/// The decision of the judge for one candidate signature, kept so that it is judged once.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct ContractSignature {
    pub model: String,
    #[serde(rename = "clientFormat")]
    pub client_format: String,
    pub direction: String,
    pub path: String,
    #[serde(rename = "type")]
    pub value_type: String,
    pub verdict: String,
    #[serde(rename = "verdictState")]
    pub verdict_state: String,
    #[serde(rename = "errorCount")]
    pub error_count: i64,
    #[serde(rename = "judgedAt")]
    pub judged_at: i64,
    #[serde(rename = "leaseUntil")]
    pub lease_until: i64,
    #[serde(rename = "keyId")]
    pub key_id: String,
    #[serde(rename = "firstTraceId")]
    pub first_trace_id: String,
    #[serde(rename = "reducerVersion")]
    pub reducer_version: i64,
}

pub(crate) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS contract_traces (
	id               TEXT PRIMARY KEY,
	key_id           TEXT NOT NULL DEFAULT '',
	trusted          INTEGER NOT NULL DEFAULT 0,
	created          INTEGER NOT NULL,
	provider         TEXT NOT NULL DEFAULT '',
	model            TEXT NOT NULL DEFAULT '',
	client_format    TEXT NOT NULL DEFAULT '',
	upstream_format  TEXT NOT NULL DEFAULT '',
	tool             TEXT NOT NULL DEFAULT '',
	tool_version     TEXT NOT NULL DEFAULT '',
	switcher_version TEXT NOT NULL DEFAULT '',
	status           TEXT NOT NULL,
	reducer_version  INTEGER NOT NULL DEFAULT 1,
	direction        TEXT NOT NULL DEFAULT ''
);

CREATE TABLE IF NOT EXISTS contract_shapes (
	trace_id   TEXT NOT NULL,
	half       TEXT NOT NULL,
	direction  TEXT NOT NULL,
	record     TEXT NOT NULL,
	created_at INTEGER NOT NULL DEFAULT 0,
	PRIMARY KEY (trace_id, half, direction)
);

CREATE TABLE IF NOT EXISTS contract_learned (
	kind            TEXT NOT NULL,
	subject         TEXT NOT NULL,
	direction       TEXT NOT NULL,
	half            TEXT NOT NULL,
	format          TEXT NOT NULL,
	event           TEXT NOT NULL,
	path            TEXT NOT NULL,
	type            TEXT NOT NULL,
	seen            INTEGER NOT NULL DEFAULT 0,
	first_seen      INTEGER NOT NULL DEFAULT 0,
	last_seen       INTEGER NOT NULL DEFAULT 0,
	gone            INTEGER NOT NULL DEFAULT 0,
	reducer_version INTEGER NOT NULL DEFAULT 1,
	key_id          TEXT NOT NULL DEFAULT '',
	first_trace_id  TEXT NOT NULL DEFAULT '',
	PRIMARY KEY (kind, subject, direction, half, format, event, path)
);

CREATE TABLE IF NOT EXISTS contract_findings (
	id                  TEXT PRIMARY KEY,
	model               TEXT NOT NULL,
	client_format       TEXT NOT NULL,
	direction           TEXT NOT NULL,
	path                TEXT NOT NULL,
	reducer_version     INTEGER NOT NULL DEFAULT 1,
	tool                TEXT NOT NULL DEFAULT '',
	class               TEXT NOT NULL,
	mapping             TEXT NOT NULL DEFAULT '',
	confidence          REAL NOT NULL DEFAULT 1.0,
	first_trace         TEXT NOT NULL,
	first_trace_trusted INTEGER NOT NULL DEFAULT 0,
	last_trace          TEXT NOT NULL,
	exempt_trace        TEXT NOT NULL DEFAULT '',
	count               INTEGER NOT NULL DEFAULT 1,
	status              TEXT NOT NULL DEFAULT 'open',
	fixed_in            TEXT NOT NULL DEFAULT '',
	clean_traces        INTEGER NOT NULL DEFAULT 0,
	created_at          INTEGER NOT NULL DEFAULT 0,
	updated_at          INTEGER NOT NULL DEFAULT 0,
	UNIQUE (model, client_format, direction, path)
);

CREATE TABLE IF NOT EXISTS contract_counters (
	name       TEXT PRIMARY KEY,
	count      INTEGER NOT NULL DEFAULT 0,
	updated_at INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS contract_finding_history (
	id         INTEGER PRIMARY KEY AUTOINCREMENT,
	finding_id TEXT NOT NULL,
	at         INTEGER NOT NULL,
	who        TEXT NOT NULL,
	old_status TEXT NOT NULL,
	new_status TEXT NOT NULL,
	note       TEXT NOT NULL DEFAULT ''
);

CREATE TABLE IF NOT EXISTS contract_signatures (
	model           TEXT NOT NULL,
	client_format   TEXT NOT NULL,
	direction       TEXT NOT NULL,
	path            TEXT NOT NULL,
	type            TEXT NOT NULL,
	verdict         TEXT NOT NULL DEFAULT '',
	verdict_state   TEXT NOT NULL DEFAULT 'pending',
	error_count     INTEGER NOT NULL DEFAULT 0,
	judged_at       INTEGER NOT NULL DEFAULT 0,
	lease_until     INTEGER NOT NULL DEFAULT 0,
	key_id          TEXT NOT NULL DEFAULT '',
	first_trace_id  TEXT NOT NULL DEFAULT '',
	reducer_version INTEGER NOT NULL DEFAULT 1,
	PRIMARY KEY (model, client_format, direction, path, type)
);";

const TRACE_COLUMNS: &str = "id, key_id, trusted, created, provider, model, client_format,
		upstream_format, tool, tool_version, switcher_version, status, reducer_version, direction";

const FINDING_COLUMNS: &str = "id, model, client_format, direction, path, reducer_version,
		tool, class, mapping, confidence, first_trace, first_trace_trusted, last_trace,
		exempt_trace, count, status, fixed_in, clean_traces, created_at, updated_at,
		review_cause, review_conf, review_by, review_note, review_resolved, reviewed_at";

const HISTORY_COLUMNS: &str = "id, finding_id, at, who, old_status, new_status, note";

const SIGNATURE_COLUMNS: &str = "model, client_format, direction, path, type, verdict, verdict_state,
		error_count, judged_at, lease_until, key_id, first_trace_id, reducer_version";

const SIGNATURE_KEY: &str = "model = ? AND client_format = ? AND direction = ? AND path = ? AND type = ?";

const SAVE_SHAPE: &str = "INSERT INTO contract_shapes (trace_id, half, direction, record, created_at)
		VALUES (?, ?, ?, ?, ?)
		ON CONFLICT(trace_id, half, direction) DO UPDATE SET record=excluded.record, created_at=excluded.created_at";

fn trace(row: &Row) -> ContractTrace {
    ContractTrace {
        id: row.str(0),
        key_id: row.str(1),
        trusted: row.bool(2),
        created: row.int(3),
        provider: row.str(4),
        model: row.str(5),
        client_format: row.str(6),
        upstream_format: row.str(7),
        tool: row.str(8),
        tool_version: row.str(9),
        switcher_version: row.str(10),
        status: row.str(11),
        reducer_version: row.int(12),
        direction: row.str(13),
    }
}

fn finding(row: &Row) -> ContractFinding {
    ContractFinding {
        id: row.str(0),
        model: row.str(1),
        client_format: row.str(2),
        direction: row.str(3),
        path: row.str(4),
        reducer_version: row.int(5),
        tool: row.str(6),
        class: row.str(7),
        mapping: row.str(8),
        confidence: row.real(9),
        first_trace: row.str(10),
        first_trace_trusted: row.bool(11),
        last_trace: row.str(12),
        exempt_trace: row.str(13),
        count: row.int(14),
        status: row.str(15),
        fixed_in: row.str(16),
        clean_traces: row.int(17),
        created_at: row.int(18),
        updated_at: row.int(19),
        review_cause: row.str(20),
        review_conf: row.real(21),
        review_by: row.str(22),
        review_note: row.str(23),
        review_resolved: row.bool(24),
        reviewed_at: row.int(25),
    }
}

fn history(row: &Row) -> ContractFindingHistory {
    ContractFindingHistory {
        id: row.int(0),
        finding_id: row.str(1),
        at: row.int(2),
        who: row.str(3),
        old_status: row.str(4),
        new_status: row.str(5),
        note: row.str(6),
    }
}

fn signature(row: &Row) -> ContractSignature {
    ContractSignature {
        model: row.str(0),
        client_format: row.str(1),
        direction: row.str(2),
        path: row.str(3),
        value_type: row.str(4),
        verdict: row.str(5),
        verdict_state: row.str(6),
        error_count: row.int(7),
        judged_at: row.int(8),
        lease_until: row.int(9),
        key_id: row.str(10),
        first_trace_id: row.str(11),
        reducer_version: row.int(12),
    }
}

fn unhex(text: &str) -> Option<Vec<u8>> {
    let digit = |b: u8| char::from(b).to_digit(16);
    let pairs = text.as_bytes().chunks(2);
    pairs.map(|p| Some((digit(p[0])? * 16 + digit(*p.get(1)?)?) as u8)).collect()
}

impl Db {
    /// The HMAC secret of 32 bytes, made on first use.
    pub fn get_contract_key(&mut self) -> Result<Vec<u8>> {
        if let Some(key) = unhex(&self.get_setting("INTACT_CONTRACT_KEY")?).filter(|key| key.len() == 32) {
            return Ok(key);
        }
        let key = util::random_bytes::<32>();
        self.set_setting("INTACT_CONTRACT_KEY", &util::hex(&key))?;
        Ok(key.to_vec())
    }

    pub fn insert_contract_trace(&mut self, t: &ContractTrace) -> Result<()> {
        let sql = format!("INSERT INTO contract_traces ({TRACE_COLUMNS}) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)");
        let args = args![
            &t.id,
            &t.key_id,
            t.trusted,
            t.created,
            &t.provider,
            &t.model,
            &t.client_format,
            &t.upstream_format,
            &t.tool,
            &t.tool_version,
            &t.switcher_version,
            &t.status,
            t.reducer_version,
            &t.direction
        ];
        self.exec(&sql, args).map(drop)
    }

    pub fn get_contract_trace(&mut self, id: &str) -> Result<Option<ContractTrace>> {
        let sql = format!("SELECT {TRACE_COLUMNS} FROM contract_traces WHERE id = ?");
        Ok(self.query_row(&sql, args![id])?.map(|row| trace(&row)))
    }

    /// Changes the status of a trace only if it is still `from`.
    pub fn update_contract_trace_status_cas(&mut self, id: &str, from: &str, to: &str) -> Result<bool> {
        Ok(self.exec("UPDATE contract_traces SET status = ? WHERE id = ? AND status = ?", args![to, id, from])? > 0)
    }

    pub fn update_contract_trace_status(&mut self, id: &str, to: &str) -> Result<()> {
        self.exec("UPDATE contract_traces SET status = ? WHERE id = ?", args![to, id]).map(drop)
    }

    pub fn update_contract_trace_trusted(&mut self, id: &str, trusted: bool) -> Result<()> {
        self.exec("UPDATE contract_traces SET trusted = ? WHERE id = ?", args![trusted, id]).map(drop)
    }

    /// Moves the traces that were in flight when the process stopped to `lost`.
    pub fn reset_startup_traces(&mut self) -> Result<()> {
        self.exec("UPDATE contract_traces SET status = 'lost' WHERE status IN ('capturing', 'open', 'reducing')", &[]).map(drop)
    }

    /// Stores the shapes of intact and moves the trace out of `capturing`, in one transaction. False when the
    /// trace is not capturing: then nothing is stored.
    pub fn commit_intact_shapes_and_seal(
        &mut self,
        trace_id: &str,
        status_to: &str,
        request: &str,
        response: &str,
        now: i64,
    ) -> Result<bool> {
        const NOT_CAPTURING: &str = "not capturing";
        let now = if now == 0 { now_ms() } else { now };
        let sealed = self.tx(|db| {
            for (direction, record) in [("request", request), ("response", response)] {
                if !record.is_empty() {
                    db.exec(SAVE_SHAPE, args![trace_id, "intact", direction, record, now])?;
                }
            }
            let sql = "UPDATE contract_traces SET status = ? WHERE id = ? AND status = 'capturing'";
            match db.exec(sql, args![status_to, trace_id])? {
                0 => Err(DbError::new(NOT_CAPTURING)),
                _ => Ok(true),
            }
        });
        match sealed {
            Err(e) if e.message == NOT_CAPTURING => Ok(false),
            other => other,
        }
    }

    /// Updates the version and format fields of a trace. An empty value keeps the stored one.
    pub fn update_contract_trace_versions(&mut self, id: &str, tool: &str, switcher: &str, client: &str, upstream: &str) -> Result<()> {
        let sql = "UPDATE contract_traces SET
		tool_version = CASE WHEN ? != '' THEN ? ELSE tool_version END,
		switcher_version = CASE WHEN ? != '' THEN ? ELSE switcher_version END,
		client_format = CASE WHEN ? != '' THEN ? ELSE client_format END,
		upstream_format = CASE WHEN ? != '' THEN ? ELSE upstream_format END
		WHERE id = ?";
        self.exec(sql, args![tool, tool, switcher, switcher, client, client, upstream, upstream, id]).map(drop)
    }

    /// Stores the reduced shape of one half and direction.
    pub fn insert_contract_shape(&mut self, trace_id: &str, half: &str, direction: &str, record: &str, created_at: i64) -> Result<()> {
        let created_at = if created_at == 0 { now_ms() } else { created_at };
        self.exec(SAVE_SHAPE, args![trace_id, half, direction, record, created_at]).map(drop)
    }

    /// The record of one half, or "".
    pub fn get_contract_shape(&mut self, trace_id: &str, half: &str, direction: &str) -> Result<String> {
        let sql = "SELECT record FROM contract_shapes WHERE trace_id = ? AND half = ? AND direction = ?";
        Ok(self.query_row(sql, args![trace_id, half, direction])?.map_or_else(String::new, |row| row.str(0)))
    }

    pub fn list_contract_shapes_for_trace(&mut self, trace_id: &str) -> Result<NilVec<ContractShape>> {
        let sql = "SELECT trace_id, half, direction, record, created_at FROM contract_shapes WHERE trace_id = ?";
        let shape = |row: &Row| ContractShape {
            trace_id: row.str(0),
            half: row.str(1),
            direction: row.str(2),
            record: row.str(3),
            created_at: row.int(4),
        };
        Ok(self.query(sql, args![trace_id])?.iter().map(shape).collect())
    }

    pub fn count_contract_shapes(&mut self, model: &str, direction: &str) -> Result<i64> {
        let sql = "SELECT count(*) FROM contract_shapes s
		JOIN contract_traces t ON s.trace_id = t.id
		WHERE t.model = ? AND s.direction = ?";
        Ok(self.query_row(sql, args![model, direction])?.map_or(0, |row| row.int(0)))
    }

    /// Inserts a finding, or counts it again when its model, format, direction and path are known. A fixed
    /// finding that comes back as open opens again and is judged again.
    pub fn upsert_contract_finding(&mut self, finding: &ContractFinding) -> Result<()> {
        let mut f = finding.clone();
        let now = now_ms();
        if f.created_at == 0 {
            f.created_at = now;
        }
        if f.updated_at == 0 {
            f.updated_at = now;
        }
        if f.reducer_version == 0 {
            f.reducer_version = 1;
        }
        if f.confidence == 0.0 {
            f.confidence = 1.0;
        }
        if f.status.is_empty() {
            f.status = "open".into();
        }
        let sql = "INSERT INTO contract_findings (
		id, model, client_format, direction, path, reducer_version, tool, class,
		mapping, confidence, first_trace, first_trace_trusted, last_trace,
		exempt_trace, count, status, fixed_in, clean_traces, created_at, updated_at
	) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
	ON CONFLICT(model, client_format, direction, path) DO UPDATE SET
		reducer_version=excluded.reducer_version,
		tool=excluded.tool,
		class=excluded.class,
		mapping=excluded.mapping,
		confidence=excluded.confidence,
		last_trace=excluded.last_trace,
		exempt_trace=CASE WHEN excluded.exempt_trace != '' THEN excluded.exempt_trace ELSE contract_findings.exempt_trace END,
		count=contract_findings.count + 1,
		status=CASE WHEN contract_findings.status = 'fixed' AND excluded.status = 'open' THEN 'open' ELSE contract_findings.status END,
		reviewed_at=CASE WHEN contract_findings.status = 'fixed' AND excluded.status = 'open' THEN 0 ELSE contract_findings.reviewed_at END,
		updated_at=excluded.updated_at";
        let args = args![
            &f.id,
            &f.model,
            &f.client_format,
            &f.direction,
            &f.path,
            f.reducer_version,
            &f.tool,
            &f.class,
            &f.mapping,
            f.confidence,
            &f.first_trace,
            f.first_trace_trusted,
            &f.last_trace,
            &f.exempt_trace,
            f.count,
            &f.status,
            &f.fixed_in,
            f.clean_traces,
            f.created_at,
            f.updated_at
        ];
        self.exec(sql, args).map(drop)
    }

    pub fn get_contract_finding(&mut self, id: &str) -> Result<Option<ContractFinding>> {
        let sql = format!("SELECT {FINDING_COLUMNS} FROM contract_findings WHERE id = ?");
        Ok(self.query_row(&sql, args![id])?.map(|row| finding(&row)))
    }

    pub fn get_contract_finding_by_path(
        &mut self,
        model: &str,
        client: &str,
        direction: &str,
        path: &str,
    ) -> Result<Option<ContractFinding>> {
        let sql =
            format!("SELECT {FINDING_COLUMNS} FROM contract_findings WHERE model = ? AND client_format = ? AND direction = ? AND path = ?");
        Ok(self.query_row(&sql, args![model, client, direction, path])?.map(|row| finding(&row)))
    }

    fn findings(&mut self, rest: &str, args: &[Val]) -> Result<NilVec<ContractFinding>> {
        let sql = format!("SELECT {FINDING_COLUMNS} FROM contract_findings WHERE {rest}");
        Ok(self.query(&sql, args)?.iter().map(finding).collect())
    }

    pub fn list_contract_findings(&mut self, status: &str, since: i64, trusted_only: bool) -> Result<NilVec<ContractFinding>> {
        let mut rest = String::from("1=1");
        let mut args: Vec<Val> = Vec::new();
        if !status.is_empty() {
            rest.push_str(" AND status = ?");
            args.push(status.into());
        }
        if since > 0 {
            rest.push_str(" AND updated_at >= ?");
            args.push(since.into());
        }
        if trusted_only {
            rest.push_str(" AND first_trace_trusted = 1");
        }
        rest.push_str(" ORDER BY updated_at DESC");
        self.findings(&rest, &args)
    }

    /// The open findings of trusted traces that no reviewer judged since they opened, oldest first.
    pub fn unreviewed_contract_findings(&mut self, limit: i64) -> Result<NilVec<ContractFinding>> {
        self.findings("status = 'open' AND first_trace_trusted = 1 AND reviewed_at = 0 ORDER BY created_at LIMIT ?", args![limit])
    }

    /// The open findings that a decision model judged and left open, and no resolver settled.
    pub fn unresolved_contract_findings(&mut self, limit: i64) -> Result<NilVec<ContractFinding>> {
        self.findings("status = 'open' AND reviewed_at > 0 AND review_resolved = 0 ORDER BY created_at LIMIT ?", args![limit])
    }

    /// Records a reviewer's verdict on a finding. It does not change the status.
    pub fn set_contract_finding_review(&mut self, id: &str, v: &Verdict) -> Result<()> {
        let sql = "UPDATE contract_findings SET review_cause = ?, review_conf = ?, review_by = ?, review_note = ?,
		review_resolved = ?, reviewed_at = ? WHERE id = ?";
        let args = args![&v.cause, v.conf, &v.by, util::head(&v.note, 500), v.resolved, now_ms(), id];
        self.exec(sql, args).map(drop)
    }

    /// Changes the status of a finding only if it is still `old`, and records the change.
    pub fn update_contract_finding_status(
        &mut self,
        id: &str,
        old: &str,
        new: &str,
        who: &str,
        note: &str,
        fixed_in: &str,
    ) -> Result<bool> {
        let now = now_ms();
        self.tx(|db| {
            // A finding that opens again is judged again.
            let sql = "UPDATE contract_findings SET status = ?, fixed_in = CASE WHEN ? != '' THEN ? ELSE fixed_in END, updated_at = ?,
		reviewed_at = CASE WHEN ? = 'open' THEN 0 ELSE reviewed_at END, review_resolved = CASE WHEN ? = 'open' THEN 0 ELSE review_resolved END
		WHERE id = ? AND status = ?";
            if db.exec(sql, args![new, fixed_in, fixed_in, now, new, new, id, old])? == 0 {
                return Ok(false);
            }
            let sql = "INSERT INTO contract_finding_history (finding_id, at, who, old_status, new_status, note)
		VALUES (?, ?, ?, ?, ?, ?)";
            db.exec(sql, args![id, now, who, old, new, note])?;
            Ok(true)
        })
    }

    /// Adds the observations of a path of trusted records.
    pub fn upsert_contract_learned(&mut self, l: &ContractLearned) -> Result<()> {
        let version = if l.reducer_version == 0 { 1 } else { l.reducer_version };
        let now = now_ms();
        let first = if l.first_seen == 0 { now } else { l.first_seen };
        let last = if l.last_seen == 0 { now } else { l.last_seen };
        let sql = "INSERT INTO contract_learned (
		kind, subject, direction, half, format, event, path, type, seen, first_seen, last_seen, gone, reducer_version, key_id, first_trace_id
	) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
	ON CONFLICT(kind, subject, direction, half, format, event, path) DO UPDATE SET
		type=excluded.type,
		seen=contract_learned.seen + excluded.seen,
		last_seen=excluded.last_seen,
		gone=0";
        let args = args![
            &l.kind,
            &l.subject,
            &l.direction,
            &l.half,
            &l.format,
            &l.event,
            &l.path,
            &l.value_type,
            l.seen,
            first,
            last,
            l.gone,
            version,
            &l.key_id,
            &l.first_trace_id
        ];
        self.exec(sql, args).map(drop)
    }

    pub fn list_contract_learned(&mut self, kind: &str, subject: &str) -> Result<NilVec<ContractLearned>> {
        let sql = "SELECT kind, subject, direction, half, format, event, path, type, seen, first_seen, last_seen, gone, reducer_version, key_id, first_trace_id
		FROM contract_learned WHERE kind = ? AND subject = ?";
        let learned = |row: &Row| ContractLearned {
            kind: row.str(0),
            subject: row.str(1),
            direction: row.str(2),
            half: row.str(3),
            format: row.str(4),
            event: row.str(5),
            path: row.str(6),
            value_type: row.str(7),
            seen: row.int(8),
            first_seen: row.int(9),
            last_seen: row.int(10),
            gone: row.int(11),
            reducer_version: row.int(12),
            key_id: row.str(13),
            first_trace_id: row.str(14),
        };
        Ok(self.query(sql, args![kind, subject])?.iter().map(learned).collect())
    }

    /// Deletes the learned rows and the signatures of one key id, or of one reducer version.
    pub fn reset_contract(&mut self, key_id: &str, reducer_version: i64) -> Result<()> {
        if !key_id.is_empty() && reducer_version > 0 {
            return Err(DbError::new("cannot specify both key and reducer version"));
        }
        if key_id.is_empty() && reducer_version <= 0 {
            return Err(DbError::new("must specify either key or reducer version"));
        }
        self.tx(|db| {
            for table in ["contract_learned", "contract_signatures"] {
                if key_id.is_empty() {
                    db.exec(&format!("DELETE FROM {table} WHERE reducer_version = ?"), args![reducer_version])?;
                } else {
                    db.exec(&format!("DELETE FROM {table} WHERE key_id = ?"), args![key_id])?;
                }
            }
            Ok(())
        })
    }

    /// Adds the columns that are newer than the table of findings.
    pub(crate) fn migrate_contract(&mut self) -> Result<()> {
        if !self.columns("contract_findings")?.iter().any(|c| c == "clean_traces") {
            self.exec("ALTER TABLE contract_findings ADD COLUMN clean_traces INTEGER NOT NULL DEFAULT 0", &[])?;
        }
        for column in [
            "review_cause TEXT NOT NULL DEFAULT ''",
            "review_conf REAL NOT NULL DEFAULT 0",
            "review_by TEXT NOT NULL DEFAULT ''",
            "review_note TEXT NOT NULL DEFAULT ''",
            "review_resolved INTEGER NOT NULL DEFAULT 0",
            "reviewed_at INTEGER NOT NULL DEFAULT 0",
        ] {
            self.add_column("contract_findings", column, "migrate contract_findings")?;
        }
        Ok(())
    }

    pub fn get_contract_signature(
        &mut self,
        model: &str,
        client: &str,
        direction: &str,
        path: &str,
        value_type: &str,
    ) -> Result<Option<ContractSignature>> {
        let sql = format!("SELECT {SIGNATURE_COLUMNS} FROM contract_signatures WHERE {SIGNATURE_KEY}");
        Ok(self.query_row(&sql, args![model, client, direction, path, value_type])?.map(|row| signature(&row)))
    }

    /// Inserts a signature that does not exist yet.
    pub fn insert_contract_signature(&mut self, s: &ContractSignature) -> Result<()> {
        let version = if s.reducer_version == 0 { 1 } else { s.reducer_version };
        let state = if s.verdict_state.is_empty() { "pending" } else { &s.verdict_state };
        let sql = format!(
            "INSERT INTO contract_signatures ({SIGNATURE_COLUMNS}) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
	ON CONFLICT(model, client_format, direction, path, type) DO NOTHING"
        );
        let args = args![
            &s.model,
            &s.client_format,
            &s.direction,
            &s.path,
            &s.value_type,
            &s.verdict,
            state,
            s.error_count,
            s.judged_at,
            s.lease_until,
            &s.key_id,
            &s.first_trace_id,
            version
        ];
        self.exec(&sql, args).map(drop)
    }

    /// Takes the lease of a pending signature whose lease is over.
    pub fn lease_contract_signature(
        &mut self,
        model: &str,
        client: &str,
        direction: &str,
        path: &str,
        value_type: &str,
        until: i64,
    ) -> Result<bool> {
        let sql = format!(
            "UPDATE contract_signatures SET lease_until = ? WHERE {SIGNATURE_KEY} AND verdict_state = 'pending' AND lease_until <= ?"
        );
        Ok(self.exec(&sql, args![until, model, client, direction, path, value_type, now_ms()])? > 0)
    }

    /// Counts an error of the judge; the third one marks the signature `error`.
    pub fn increment_signature_error(&mut self, model: &str, client: &str, direction: &str, path: &str, value_type: &str) -> Result<()> {
        let sql = format!(
            "UPDATE contract_signatures SET
		error_count = error_count + 1,
		verdict_state = CASE WHEN error_count + 1 >= 3 THEN 'error' ELSE verdict_state END,
		lease_until = 0
		WHERE {SIGNATURE_KEY}"
        );
        self.exec(&sql, args![model, client, direction, path, value_type]).map(drop)
    }

    /// Sets the verdict and ends the lease.
    #[allow(clippy::too_many_arguments, reason = "the key of a signature has five parts")]
    pub fn update_signature_verdict(
        &mut self,
        model: &str,
        client: &str,
        direction: &str,
        path: &str,
        value_type: &str,
        verdict: &str,
        state: &str,
        judged_at: i64,
    ) -> Result<()> {
        let sql =
            format!("UPDATE contract_signatures SET verdict = ?, verdict_state = ?, judged_at = ?, lease_until = 0 WHERE {SIGNATURE_KEY}");
        self.exec(&sql, args![verdict, state, judged_at, model, client, direction, path, value_type]).map(drop)
    }

    /// The signatures, filtered by state when one is given.
    pub fn list_contract_signatures(&mut self, state: &str) -> Result<NilVec<ContractSignature>> {
        let mut sql = format!("SELECT {SIGNATURE_COLUMNS} FROM contract_signatures WHERE 1=1");
        let mut args: Vec<Val> = Vec::new();
        if !state.is_empty() {
            sql.push_str(" AND verdict_state = ?");
            args.push(state.into());
        }
        sql.push_str(" ORDER BY judged_at DESC");
        Ok(self.query(&sql, &args)?.iter().map(signature).collect())
    }

    pub fn increment_finding_clean_traces(&mut self, id: &str) -> Result<()> {
        let sql = "UPDATE contract_findings SET clean_traces = clean_traces + 1, updated_at = ? WHERE id = ?";
        self.exec(sql, args![now_ms(), id]).map(drop)
    }

    /// The switcher versions of a model in trusted traces.
    pub fn list_trusted_switcher_versions(&mut self, model: &str) -> Result<NilVec<String>> {
        let sql = "SELECT switcher_version FROM contract_traces WHERE model = ? AND trusted = 1 AND switcher_version != ''";
        Ok(self.query(sql, args![model])?.iter().map(|row| row.str(0)).filter(|v| !v.is_empty()).collect())
    }

    /// The newest history row of a finding.
    pub fn get_last_finding_history(&mut self, finding_id: &str) -> Result<Option<ContractFindingHistory>> {
        let sql = format!("SELECT {HISTORY_COLUMNS} FROM contract_finding_history WHERE finding_id = ? ORDER BY at DESC, id DESC LIMIT 1");
        Ok(self.query_row(&sql, args![finding_id])?.map(|row| history(&row)))
    }

    pub fn increment_contract_counter(&mut self, name: &str, delta: i64) -> Result<()> {
        let sql = "INSERT INTO contract_counters (name, count, updated_at) VALUES (?, ?, ?)
		ON CONFLICT(name) DO UPDATE SET count = contract_counters.count + excluded.count, updated_at = excluded.updated_at";
        self.exec(sql, args![name, delta, now_ms()]).map(drop)
    }

    /// The value of a counter; 0 for one that does not exist or cannot be read.
    pub fn get_contract_counter(&mut self, name: &str) -> Result<i64> {
        let row = self.query_row("SELECT count FROM contract_counters WHERE name = ?", args![name]);
        Ok(row.ok().flatten().map_or(0, |row| row.int(0)))
    }

    /// The history of a finding, oldest first.
    pub fn list_finding_history(&mut self, finding_id: &str) -> Result<NilVec<ContractFindingHistory>> {
        let sql = format!("SELECT {HISTORY_COLUMNS} FROM contract_finding_history WHERE finding_id = ? ORDER BY at ASC, id ASC");
        Ok(self.query(&sql, args![finding_id])?.iter().map(history).collect())
    }

    /// The most recent traces.
    pub fn list_recent_traces(&mut self, limit: i64) -> Result<NilVec<ContractTrace>> {
        let limit = if limit <= 0 || limit > 500 { 100 } else { limit };
        let sql = format!("SELECT {TRACE_COLUMNS} FROM contract_traces ORDER BY created DESC LIMIT ?");
        Ok(self.query(&sql, args![limit])?.iter().map(trace).collect())
    }

    /// Approves a proposed verdict, or rejects it as `lost`. Another action changes nothing.
    pub fn review_signature_verdict(
        &mut self,
        model: &str,
        client: &str,
        direction: &str,
        path: &str,
        value_type: &str,
        action: &str,
    ) -> Result<ContractSignature> {
        let mut sig = self.get_contract_signature(model, client, direction, path, value_type)?.ok_or_else(|| DbError::new(NO_ROWS))?;
        let change = match action {
            "approve" => "verdict_state = 'approved'",
            "reject" => {
                sig.verdict = "lost".into();
                "verdict = 'lost', verdict_state = 'approved'"
            }
            _ => return Ok(sig),
        };
        sig.verdict_state = "approved".into();
        let sql = format!("UPDATE contract_signatures SET {change}, judged_at = ?\n\t\t\tWHERE {SIGNATURE_KEY}");
        self.exec(&sql, args![now_ms(), model, client, direction, path, value_type])?;
        Ok(sig)
    }
}
