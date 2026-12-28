use std::collections::BTreeMap;

use jiff::Timestamp;
use serde::Serialize;

use crate::args;
use crate::db::{Db, Result, Row, Val};
use crate::now;

/// One failed answer (or failed call) of a provider, kept for analysis.
#[derive(Debug, Clone, Default, Serialize)]
pub struct UpstreamError {
    pub id: i64,
    pub at: String,
    pub provider: String,
    #[serde(rename = "connectionId")]
    pub connection: String,
    pub model: String,
    pub client: String,
    /// The dashboard key that sent the request. It decides who may read the bodies.
    #[serde(rename = "clientKeyId", skip_serializing_if = "String::is_empty")]
    pub client_key_id: String,
    pub endpoint: String,
    /// 0: the call itself failed (network, timeout).
    pub status: i64,
    #[serde(rename = "latencyMs")]
    pub latency_ms: i64,
    pub class: String,
    pub signature: String,
    pub message: String,
    /// 0 to 1 of the model's quota when it was read; -1 means unknown.
    #[serde(rename = "quotaLeft")]
    pub quota_left: f64,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub headers: String,
    #[serde(rename = "respBody", skip_serializing_if = "String::is_empty")]
    pub resp_body: String,
    #[serde(rename = "reqBody", skip_serializing_if = "String::is_empty")]
    pub req_body: String,
}

/// Narrows `list_upstream_errors`.
#[derive(Debug, Clone, Default)]
pub struct ErrorFilter {
    pub provider: String,
    pub class: String,
    pub signature: String,
    pub since: String,
    pub status: i64,
    pub limit: i64,
    /// Includes the bodies.
    pub full: bool,
}

/// What the error review decided for one group of errors (a provider and a signature). The newest verdict of
/// a group is the one that counts.
#[derive(Debug, Clone, Default, Serialize)]
pub struct ErrorVerdict {
    pub id: i64,
    pub at: String,
    pub provider: String,
    pub signature: String,
    /// blacklist, disable_model, disable_account, ignore
    pub action: String,
    pub applied: bool,
    pub verified: bool,
    /// The rule, model or account acted on.
    pub detail: String,
    pub cause: String,
    /// The reason that the model gave.
    pub reason: String,
    /// What intact checked and did.
    pub note: String,
    pub by: String,
    /// The errors of the group when it was judged.
    pub errors: i64,
    #[serde(rename = "lastError")]
    pub last_error: String,
    /// The failing request was replayed before the verdict. A verdict without that is a guess.
    pub replayed: bool,
}

pub(crate) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS upstream_errors (
	id          INTEGER PRIMARY KEY AUTOINCREMENT,
	at          TEXT NOT NULL,
	provider    TEXT NOT NULL,
	connection  TEXT NOT NULL DEFAULT '',
	model       TEXT NOT NULL DEFAULT '',
	client      TEXT NOT NULL DEFAULT '',
	client_key_id TEXT NOT NULL DEFAULT '',
	endpoint    TEXT NOT NULL DEFAULT '',
	status      INTEGER NOT NULL,
	latency_ms  INTEGER NOT NULL DEFAULT 0,
	class       TEXT NOT NULL DEFAULT '',
	signature   TEXT NOT NULL DEFAULT '',
	message     TEXT NOT NULL DEFAULT '',
	quota_left  REAL NOT NULL DEFAULT -1,
	headers     TEXT NOT NULL DEFAULT '',
	resp_body   TEXT NOT NULL DEFAULT '',
	req_body    TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS upstream_errors_at ON upstream_errors (at);
CREATE INDEX IF NOT EXISTS upstream_errors_prov ON upstream_errors (provider, at);
CREATE TABLE IF NOT EXISTS upstream_error_bodies (
	provider  TEXT NOT NULL,
	signature TEXT NOT NULL,
	error_id  INTEGER NOT NULL,
	body      TEXT NOT NULL,
	PRIMARY KEY (provider, signature)
);";

pub(crate) const VERDICTS_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS error_verdicts (
	id         INTEGER PRIMARY KEY AUTOINCREMENT,
	at         TEXT NOT NULL,
	provider   TEXT NOT NULL,
	signature  TEXT NOT NULL,
	action     TEXT NOT NULL,
	applied    INTEGER NOT NULL DEFAULT 0,
	verified   INTEGER NOT NULL DEFAULT 0,
	detail     TEXT NOT NULL DEFAULT '',
	cause      TEXT NOT NULL DEFAULT '',
	reason     TEXT NOT NULL DEFAULT '',
	note       TEXT NOT NULL DEFAULT '',
	by_model   TEXT NOT NULL DEFAULT '',
	errors     INTEGER NOT NULL DEFAULT 0,
	last_error TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS error_verdicts_group ON error_verdicts (provider, signature, id);";

const VERDICT_COLUMNS: &str = "id, at, provider, signature, action, applied, verified, detail, cause, reason, note, by_model,
		errors, last_error, replayed";

fn upstream_error(row: &Row, full: bool) -> UpstreamError {
    let body = |i| if full { row.str(i) } else { String::new() };
    UpstreamError {
        id: row.int(0),
        at: row.str(1),
        provider: row.str(2),
        connection: row.str(3),
        model: row.str(4),
        client: row.str(5),
        client_key_id: row.str(6),
        endpoint: row.str(7),
        status: row.int(8),
        latency_ms: row.int(9),
        class: row.str(10),
        signature: row.str(11),
        message: row.str(12),
        quota_left: row.real(13),
        headers: row.str(14),
        resp_body: body(15),
        req_body: body(16),
    }
}

fn verdict(row: &Row) -> ErrorVerdict {
    ErrorVerdict {
        id: row.int(0),
        at: row.str(1),
        provider: row.str(2),
        signature: row.str(3),
        action: row.str(4),
        applied: row.bool(5),
        verified: row.bool(6),
        detail: row.str(7),
        cause: row.str(8),
        reason: row.str(9),
        note: row.str(10),
        by: row.str(11),
        errors: row.int(12),
        last_error: row.str(13),
        replayed: row.bool(14),
    }
}

impl Db {
    pub(crate) fn migrate_errors(&mut self) -> Result<()> {
        self.add_column("upstream_errors", "client_key_id TEXT NOT NULL DEFAULT ''", "add column client_key_id").map(drop)
    }

    pub(crate) fn migrate_verdicts(&mut self) -> Result<()> {
        self.add_column("error_verdicts", "replayed INTEGER NOT NULL DEFAULT 0", "add column replayed").map(drop)
    }

    /// Stores an error and returns its id.
    pub fn add_upstream_error(&mut self, e: &UpstreamError) -> Result<i64> {
        let at = if e.at.is_empty() { now() } else { e.at.clone() };
        // RETURNING, not the last insert id: PostgreSQL has none.
        let sql = "INSERT INTO upstream_errors (at, provider, connection, model, client, client_key_id, endpoint, status,
		latency_ms, class, signature, message, quota_left, headers, resp_body, req_body) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)
		RETURNING id";
        let args = args![
            at,
            &e.provider,
            &e.connection,
            &e.model,
            &e.client,
            &e.client_key_id,
            &e.endpoint,
            e.status,
            e.latency_ms,
            &e.class,
            &e.signature,
            &e.message,
            e.quota_left,
            &e.headers,
            &e.resp_body,
            &e.req_body
        ];
        let row = self.query_row(sql, args).map_err(|e| e.at("add upstream error"))?;
        Ok(row.map_or(0, |row| row.int(0)))
    }

    /// Records the quota read after an error, and its class.
    pub fn set_error_quota(&mut self, id: i64, left: f64, class: &str) -> Result<()> {
        self.exec("UPDATE upstream_errors SET quota_left = ?, class = ? WHERE id = ?", args![left, class, id]).map(drop)
    }

    /// The errors, newest first.
    pub fn list_upstream_errors(&mut self, f: &ErrorFilter) -> Result<Vec<UpstreamError>> {
        let mut sql = String::from(
            "SELECT id, at, provider, connection, model, client, client_key_id, endpoint, status, latency_ms, class, signature, message, quota_left, headers",
        );
        if f.full {
            sql.push_str(", resp_body, req_body");
        }
        sql.push_str(" FROM upstream_errors WHERE 1=1");
        let mut args: Vec<Val> = Vec::new();
        for (column, value) in [("provider", &f.provider), ("class", &f.class), ("signature", &f.signature)] {
            if !value.is_empty() {
                sql.push_str(&format!(" AND {column} = ?"));
                args.push(value.into());
            }
        }
        if f.status != 0 {
            sql.push_str(" AND status = ?");
            args.push(f.status.into());
        }
        if !f.since.is_empty() {
            sql.push_str(" AND at >= ?");
            args.push((&f.since).into());
        }
        sql.push_str(" ORDER BY at DESC, id DESC LIMIT ?");
        args.push(if f.limit <= 0 || f.limit > 5000 { 500 } else { f.limit }.into());
        let rows = self.query(&sql, &args).map_err(|e| e.at("query upstream errors"))?;
        Ok(rows.iter().map(|row| upstream_error(row, f.full)).collect())
    }

    /// One error with its bodies.
    pub fn get_upstream_error(&mut self, id: i64) -> Result<Option<UpstreamError>> {
        let sql = "SELECT id, at, provider, connection, model, client, client_key_id, endpoint, status, latency_ms, class,
		signature, message, quota_left, headers, resp_body, req_body FROM upstream_errors WHERE id = ?";
        Ok(self.query_row(sql, args![id])?.map(|row| upstream_error(&row, true)))
    }

    /// Keeps the errors of the last days, at most `max` rows.
    pub fn prune_upstream_errors(&mut self, days: i64, max: i64) -> Result<()> {
        let seconds = Timestamp::now().as_second().saturating_sub(days.saturating_mul(86_400));
        let cut = Timestamp::from_second(seconds).unwrap_or(if days > 0 { Timestamp::MIN } else { Timestamp::MAX });
        self.exec("DELETE FROM upstream_errors WHERE at < ?", args![intact_core::util::rfc3339(cut)])?;
        let sql = "DELETE FROM upstream_errors WHERE id <= (SELECT id FROM upstream_errors ORDER BY id DESC LIMIT 1 OFFSET ?)";
        self.exec(sql, args![max])?;
        self.exec("DELETE FROM upstream_error_bodies WHERE error_id NOT IN (SELECT id FROM upstream_errors)", &[]).map(drop)
    }

    /// Keeps the full request of a group's newest error: an error row keeps only the start of a large one.
    pub fn save_error_body(&mut self, provider: &str, signature: &str, error_id: i64, body: &str) -> Result<()> {
        let sql = "INSERT INTO upstream_error_bodies (provider, signature, error_id, body) VALUES (?, ?, ?, ?)
		ON CONFLICT (provider, signature) DO UPDATE SET error_id = excluded.error_id, body = excluded.body";
        self.exec(sql, args![provider, signature, error_id, body]).map(drop)
    }

    /// The full request kept for a group, or "".
    pub fn error_body(&mut self, provider: &str, signature: &str) -> Result<String> {
        let sql = "SELECT body FROM upstream_error_bodies WHERE provider = ? AND signature = ?";
        Ok(self.query_row(sql, args![provider, signature])?.map_or_else(String::new, |row| row.str(0)))
    }

    /// Counts a provider's errors since a time.
    pub fn count_upstream_errors_since(&mut self, provider: &str, since: &str) -> i64 {
        let sql = "SELECT COUNT(*) FROM upstream_errors WHERE provider = ? AND at >= ? AND status != 0";
        self.query_row(sql, args![provider, since]).ok().flatten().map_or(0, |row| row.int(0))
    }

    pub fn add_error_verdict(&mut self, mut v: ErrorVerdict) -> Result<ErrorVerdict> {
        if v.at.is_empty() {
            v.at = now();
        }
        let sql = "INSERT INTO error_verdicts (at, provider, signature, action, applied, verified, detail, cause, reason,
		note, by_model, errors, last_error, replayed) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?) RETURNING id";
        let args = args![
            &v.at,
            &v.provider,
            &v.signature,
            &v.action,
            v.applied,
            v.verified,
            &v.detail,
            &v.cause,
            &v.reason,
            &v.note,
            &v.by,
            v.errors,
            &v.last_error,
            v.replayed
        ];
        v.id = self.query_row(sql, args)?.map_or(0, |row| row.int(0));
        Ok(v)
    }

    /// The newest verdict of each group, keyed `provider|signature`.
    pub fn error_verdicts(&mut self) -> Result<BTreeMap<String, ErrorVerdict>> {
        let sql = format!(
            "SELECT {VERDICT_COLUMNS} FROM error_verdicts WHERE id IN (SELECT MAX(id) FROM error_verdicts GROUP BY provider, signature)"
        );
        Ok(self.query(&sql, &[])?.iter().map(verdict).map(|v| (format!("{}|{}", v.provider, v.signature), v)).collect())
    }

    /// The verdicts, newest first.
    pub fn list_error_verdicts(&mut self, limit: i64) -> Result<Vec<ErrorVerdict>> {
        let limit = if limit <= 0 || limit > 1000 { 200 } else { limit };
        let sql = format!("SELECT {VERDICT_COLUMNS} FROM error_verdicts ORDER BY id DESC LIMIT ?");
        Ok(self.query(&sql, args![limit])?.iter().map(verdict).collect())
    }
}
