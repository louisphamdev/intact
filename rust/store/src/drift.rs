use std::collections::BTreeMap;

use intact_core::util;
use serde::Serialize;

use crate::args;
use crate::db::{Db, Result, Row, Val};
use crate::now;

/// One field path learned for a structure key.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct ShapeField {
    pub key: String,
    pub path: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub seen: i64,
    #[serde(rename = "firstObs")]
    pub first_obs: i64,
    #[serde(rename = "lastObs")]
    pub last_obs: i64,
    pub gone: bool,
    #[serde(rename = "lastAt")]
    pub last_at: String,
    /// The code before the field-name fix learned this path. It may hold a real field name that was
    /// collapsed to "{*}", so the observer maps it instead of reporting it as removed.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub legacy: bool,
}

/// One recorded change of structure.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct ShapeChange {
    pub id: i64,
    pub at: String,
    pub direction: String,
    pub provider: String,
    pub endpoint: String,
    pub event: String,
    pub path: String,
    pub kind: String,
    #[serde(rename = "oldType")]
    pub old_type: String,
    #[serde(rename = "newType")]
    pub new_type: String,
    pub sample: String,
    pub acked: bool,
    /// Who sent a request change: the name of the API key, "env" or "internal".
    #[serde(skip_serializing_if = "String::is_empty")]
    pub client: String,
    #[serde(rename = "clientKeyId", skip_serializing_if = "String::is_empty")]
    pub client_key_id: String,
    /// The category that the reviewer gave, with its confidence; `auto_acked` marks a change that the
    /// reviewer acknowledged itself.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub verdict: String,
    #[serde(rename = "verdictConf", skip_serializing_if = "is_zero")]
    pub verdict_conf: f64,
    #[serde(rename = "verdictAt", skip_serializing_if = "String::is_empty")]
    pub verdict_at: String,
    #[serde(rename = "autoAcked", skip_serializing_if = "std::ops::Not::not")]
    pub auto_acked: bool,
    /// The model that gave the verdict, and its reason or why the change was kept. `resolved` marks a change
    /// that a resolver looked at after the decision model was unsure.
    #[serde(rename = "verdictBy", skip_serializing_if = "String::is_empty")]
    pub verdict_by: String,
    #[serde(rename = "verdictNote", skip_serializing_if = "String::is_empty")]
    pub verdict_note: String,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub resolved: bool,
}

fn is_zero(n: &f64) -> bool {
    *n == 0.0
}

/// What a reviewer decided about a change or a contract finding.
#[derive(Debug, Clone, Default)]
pub struct Verdict {
    pub cause: String,
    pub conf: f64,
    pub by: String,
    pub note: String,
    pub ack: bool,
    pub resolved: bool,
}

/// Narrows `list_shape_changes`.
#[derive(Debug, Clone, Default)]
pub struct ShapeChangeFilter {
    pub provider: String,
    pub direction: String,
    pub unacked: bool,
    pub since_id: i64,
    pub limit: i64,
}

pub(crate) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS shape_keys (
	key          TEXT PRIMARY KEY,
	observations INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS shape_fields (
	key       TEXT NOT NULL,
	path      TEXT NOT NULL,
	type      TEXT NOT NULL,
	seen      INTEGER NOT NULL DEFAULT 0,
	first_obs INTEGER NOT NULL,
	last_obs  INTEGER NOT NULL,
	gone      INTEGER NOT NULL DEFAULT 0,
	last_at   TEXT NOT NULL DEFAULT '',
	legacy    INTEGER NOT NULL DEFAULT 0,
	PRIMARY KEY (key, path)
);
CREATE TABLE IF NOT EXISTS shape_changes (
	id        INTEGER PRIMARY KEY AUTOINCREMENT,
	at        TEXT NOT NULL,
	direction TEXT NOT NULL,
	provider  TEXT NOT NULL,
	endpoint  TEXT NOT NULL,
	event     TEXT NOT NULL DEFAULT '',
	path      TEXT NOT NULL,
	kind      TEXT NOT NULL,
	old_type  TEXT NOT NULL DEFAULT '',
	new_type  TEXT NOT NULL DEFAULT '',
	sample    TEXT NOT NULL DEFAULT '',
	acked     INTEGER NOT NULL DEFAULT 0,
	client_key_id TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS shape_changes_acked ON shape_changes (acked, id);";

const CHANGE_COLUMNS: &str = "id, at, direction, provider, endpoint, event, path, kind, old_type, new_type, sample, acked,
	client, verdict, verdict_conf, verdict_at, auto_acked, verdict_by, verdict_note, resolved, client_key_id";

fn change(row: &Row) -> ShapeChange {
    ShapeChange {
        id: row.int(0),
        at: row.str(1),
        direction: row.str(2),
        provider: row.str(3),
        endpoint: row.str(4),
        event: row.str(5),
        path: row.str(6),
        kind: row.str(7),
        old_type: row.str(8),
        new_type: row.str(9),
        sample: row.str(10),
        acked: row.bool(11),
        client: row.str(12),
        verdict: row.str(13),
        verdict_conf: row.real(14),
        verdict_at: row.str(15),
        auto_acked: row.bool(16),
        verdict_by: row.str(17),
        verdict_note: row.str(18),
        resolved: row.bool(19),
        client_key_id: row.str(20),
    }
}

impl Db {
    /// Adds the columns that are newer than the tables.
    pub(crate) fn migrate_drift(&mut self) -> Result<()> {
        for column in [
            "client TEXT NOT NULL DEFAULT ''",
            "client_key_id TEXT NOT NULL DEFAULT ''",
            "verdict TEXT NOT NULL DEFAULT ''",
            "verdict_conf REAL NOT NULL DEFAULT 0",
            "verdict_at TEXT NOT NULL DEFAULT ''",
            "auto_acked INTEGER NOT NULL DEFAULT 0",
            "verdict_by TEXT NOT NULL DEFAULT ''",
            "verdict_note TEXT NOT NULL DEFAULT ''",
            "resolved INTEGER NOT NULL DEFAULT 0",
        ] {
            self.add_column("shape_changes", column, "migrate shape_changes")?;
        }
        // The column is added once, on a database that the old code wrote, so that is where the learned "{*}"
        // paths are marked.
        if self.add_column("shape_fields", "legacy INTEGER NOT NULL DEFAULT 0", "migrate shape_fields")? {
            let sql = "UPDATE shape_fields SET legacy = 1 WHERE path LIKE '%{*}%'";
            self.exec(sql, &[]).map_err(|e| e.at("mark learned shape fields"))?;
        }
        Ok(())
    }

    fn shape_changes(&mut self, sql: &str, args: &[Val]) -> Result<Vec<ShapeChange>> {
        Ok(self.query(sql, args).map_err(|e| e.at("query shape changes"))?.iter().map(change).collect())
    }

    /// The changes that no reviewer judged and nobody acknowledged, oldest first.
    pub fn unreviewed_shape_changes(&mut self, limit: i64) -> Result<Vec<ShapeChange>> {
        let sql = format!("SELECT {CHANGE_COLUMNS} FROM shape_changes WHERE verdict = '' AND acked = 0 ORDER BY id LIMIT ?");
        self.shape_changes(&sql, args![limit])
    }

    /// Records a verdict, and acknowledges the change when `v.ack` is set.
    pub fn set_shape_verdict(&mut self, id: i64, v: &Verdict) -> Result<()> {
        let sql = "UPDATE shape_changes SET verdict = ?, verdict_conf = ?, verdict_at = ?, verdict_by = ?, verdict_note = ?,
		resolved = ?, auto_acked = ?, acked = CASE WHEN ? = 1 THEN 1 ELSE acked END WHERE id = ?";
        let args = args![&v.cause, v.conf, now(), &v.by, util::head(&v.note, 500), v.resolved, v.ack, v.ack, id];
        self.exec(sql, args).map(drop)
    }

    /// The changes that a decision model judged and left open, and no resolver settled.
    pub fn unresolved_shape_changes(&mut self, limit: i64) -> Result<Vec<ShapeChange>> {
        let sql = format!(
            "SELECT {CHANGE_COLUMNS} FROM shape_changes
		WHERE acked = 0 AND verdict != '' AND resolved = 0 ORDER BY id LIMIT ?"
        );
        self.shape_changes(&sql, args![limit])
    }

    /// The changes recorded from a time on, for the context of a reviewer.
    pub fn shape_changes_since(&mut self, at: &str) -> Result<Vec<ShapeChange>> {
        let sql = format!("SELECT {CHANGE_COLUMNS} FROM shape_changes WHERE at >= ? ORDER BY id");
        self.shape_changes(&sql, args![at])
    }

    /// Every learned key with its observation count, and every field.
    pub fn load_shapes(&mut self) -> Result<(BTreeMap<String, i64>, Vec<ShapeField>)> {
        let keys = self.query("SELECT key, observations FROM shape_keys", &[]).map_err(|e| e.at("query shape keys"))?;
        let sql = "SELECT key, path, type, seen, first_obs, last_obs, gone, last_at, legacy FROM shape_fields";
        let fields = self.query(sql, &[]).map_err(|e| e.at("query shape fields"))?;
        let field = |row: &Row| ShapeField {
            key: row.str(0),
            path: row.str(1),
            kind: row.str(2),
            seen: row.int(3),
            first_obs: row.int(4),
            last_obs: row.int(5),
            gone: row.bool(6),
            last_at: row.str(7),
            legacy: row.bool(8),
        };
        Ok((keys.iter().map(|row| (row.str(0), row.int(1))).collect(), fields.iter().map(field).collect()))
    }

    /// Writes the observation counts and the fields in one transaction.
    pub fn save_shapes(&mut self, keys: &BTreeMap<String, i64>, fields: &[ShapeField]) -> Result<()> {
        self.tx(|db| {
            for (key, count) in keys {
                let sql = "INSERT INTO shape_keys (key, observations) VALUES (?, ?)
			ON CONFLICT(key) DO UPDATE SET observations = excluded.observations";
                db.exec(sql, args![key, *count]).map_err(|e| e.at("save shape key"))?;
            }
            for f in fields {
                let sql = "INSERT INTO shape_fields (key, path, type, seen, first_obs, last_obs, gone, last_at, legacy)
			VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)
			ON CONFLICT(key, path) DO UPDATE SET type = excluded.type, seen = excluded.seen,
			  last_obs = excluded.last_obs, gone = excluded.gone, last_at = excluded.last_at, legacy = excluded.legacy";
                let args = args![&f.key, &f.path, &f.kind, f.seen, f.first_obs, f.last_obs, f.gone, &f.last_at, f.legacy];
                db.exec(sql, args).map_err(|e| e.at("save shape field"))?;
            }
            Ok(())
        })
    }

    pub fn add_shape_change(&mut self, c: &ShapeChange) -> Result<()> {
        let at = if c.at.is_empty() { now() } else { c.at.clone() };
        let sql = "INSERT INTO shape_changes (at, direction, provider, endpoint, event, path, kind, old_type, new_type, sample, client, client_key_id)
		VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)";
        let args = args![
            at,
            &c.direction,
            &c.provider,
            &c.endpoint,
            &c.event,
            &c.path,
            &c.kind,
            &c.old_type,
            &c.new_type,
            &c.sample,
            &c.client,
            &c.client_key_id
        ];
        self.exec(sql, args).map(drop).map_err(|e| e.at("add shape change"))
    }

    /// The changes, newest first.
    pub fn list_shape_changes(&mut self, f: &ShapeChangeFilter) -> Result<Vec<ShapeChange>> {
        let mut sql = format!("SELECT {CHANGE_COLUMNS} FROM shape_changes WHERE id > ?");
        let mut args: Vec<Val> = vec![f.since_id.into()];
        for (column, value) in [("provider", &f.provider), ("direction", &f.direction)] {
            if !value.is_empty() {
                sql.push_str(&format!(" AND {column} = ?"));
                args.push(value.into());
            }
        }
        if f.unacked {
            sql.push_str(" AND acked = 0");
        }
        sql.push_str(" ORDER BY id DESC LIMIT ?");
        args.push(if f.limit <= 0 || f.limit > 1000 { 200 } else { f.limit }.into());
        self.shape_changes(&sql, &args)
    }

    /// Marks changes as seen: the ids given, or every change when `ids` is empty.
    pub fn ack_shape_changes(&mut self, ids: &[i64]) -> Result<u64> {
        if ids.is_empty() {
            return self.exec("UPDATE shape_changes SET acked = 1 WHERE acked = 0", &[]);
        }
        let mut n = 0;
        for id in ids {
            n += self.exec("UPDATE shape_changes SET acked = 1 WHERE id = ?", args![*id])?;
        }
        Ok(n)
    }

    /// How many changes wait for a look.
    pub fn count_unacked_shape_changes(&mut self) -> i64 {
        self.query_row("SELECT COUNT(*) FROM shape_changes WHERE acked = 0", &[]).ok().flatten().map_or(0, |row| row.int(0))
    }
}
