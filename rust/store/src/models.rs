use std::collections::{BTreeSet, HashSet};

use intact_core::util;
use serde::Serialize;

use crate::args;
use crate::db::{Db, Result, Row};
use crate::now;

/// A model that a provider lists, with the operator's switch and the last test result.
#[derive(Debug, Clone, Default, Serialize)]
pub struct ProviderModel {
    pub provider: String,
    pub model: String,
    pub active: bool,
    pub stale: bool,
    #[serde(rename = "firstSeen")]
    pub first_seen: String,
    #[serde(rename = "lastSeen")]
    pub last_seen: String,
    #[serde(rename = "testAt", skip_serializing_if = "String::is_empty")]
    pub test_at: String,
    #[serde(rename = "testOk")]
    pub test_ok: bool,
    #[serde(rename = "testMs", skip_serializing_if = "is_zero")]
    pub test_ms: i64,
    #[serde(rename = "testMsg", skip_serializing_if = "String::is_empty")]
    pub test_msg: String,
    /// The account that answered the last test.
    #[serde(rename = "testConn", skip_serializing_if = "String::is_empty")]
    pub test_conn: String,
}

fn is_zero(n: &i64) -> bool {
    *n == 0
}

pub(crate) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS provider_models (
	provider   TEXT NOT NULL,
	model      TEXT NOT NULL,
	active     INTEGER NOT NULL DEFAULT 1,
	stale      INTEGER NOT NULL DEFAULT 0,
	first_seen TEXT NOT NULL,
	last_seen  TEXT NOT NULL,
	test_at    TEXT NOT NULL DEFAULT '',
	test_ok    INTEGER NOT NULL DEFAULT 0,
	test_ms    INTEGER NOT NULL DEFAULT 0,
	test_msg   TEXT NOT NULL DEFAULT '',
	PRIMARY KEY (provider, model)
);";

impl Db {
    pub(crate) fn migrate_models(&mut self) -> Result<()> {
        self.add_column("provider_models", "test_conn TEXT NOT NULL DEFAULT ''", "add column test_conn").map(drop)
    }

    /// Records the models that a provider listed and returns the ones seen for the first time. A new model
    /// starts on when `start_on` says so. With `live` (the provider answered with its list), a stored model
    /// that the list misses is deleted; a fallback list deletes nothing.
    pub fn sync_models(
        &mut self,
        provider: &str,
        ids: &[String],
        live: bool,
        start_on: Option<&dyn Fn(&str) -> bool>,
    ) -> Result<Vec<String>> {
        // Read before the transaction: a read that turns into a write inside one fails with
        // SQLITE_BUSY_SNAPSHOT when another connection wrote meanwhile.
        let rows = self.query("SELECT model FROM provider_models WHERE provider = ?", args![provider]).map_err(|e| e.at("query models"))?;
        let mut known: BTreeSet<String> = rows.iter().map(|row| row.str(0)).collect();
        self.tx(|db| {
            let now = now();
            let mut listed = HashSet::new();
            let mut added = Vec::new();
            for id in ids {
                listed.insert(id.as_str());
                if known.contains(id) {
                    let sql = "UPDATE provider_models SET stale = 0, last_seen = ? WHERE provider = ? AND model = ?";
                    db.exec(sql, args![&now, provider, id]).map_err(|e| e.at("sync model"))?;
                    continue;
                }
                let on = start_on.is_none_or(|start| start(id));
                let sql = "INSERT INTO provider_models (provider, model, active, stale, first_seen, last_seen)
			VALUES (?, ?, ?, 0, ?, ?) ON CONFLICT(provider, model) DO NOTHING";
                db.exec(sql, args![provider, id, on, &now, &now]).map_err(|e| e.at("sync model"))?;
                known.insert(id.clone());
                added.push(id.clone());
            }
            if live {
                for model in known.iter().filter(|m| !listed.contains(m.as_str())) {
                    let sql = "DELETE FROM provider_models WHERE provider = ? AND model = ?";
                    db.exec(sql, args![provider, model]).map_err(|e| e.at("drop model"))?;
                }
            }
            Ok(added)
        })
    }

    /// A provider's stored models by name.
    pub fn list_models(&mut self, provider: &str) -> Result<Vec<ProviderModel>> {
        let sql = "SELECT provider, model, active, stale, first_seen, last_seen, test_at, test_ok, test_ms, test_msg, test_conn
		FROM provider_models WHERE provider = ? ORDER BY model";
        let rows = self.query(sql, args![provider]).map_err(|e| e.at("query models"))?;
        let model = |row: &Row| ProviderModel {
            provider: row.str(0),
            model: row.str(1),
            active: row.bool(2),
            stale: row.bool(3),
            first_seen: row.str(4),
            last_seen: row.str(5),
            test_at: row.str(6),
            test_ok: row.bool(7),
            test_ms: row.int(8),
            test_msg: row.str(9),
            test_conn: row.str(10),
        };
        Ok(rows.iter().map(model).collect())
    }

    /// The models of a provider that the operator switched off.
    pub fn inactive_models(&mut self, provider: &str) -> BTreeSet<String> {
        let rows = self.query("SELECT model FROM provider_models WHERE provider = ? AND active = 0", args![provider]);
        rows.unwrap_or_default().iter().map(|row| row.str(0)).collect()
    }

    /// Gives provider `to` the model rows of `from`, switches and test results included. A row that `to`
    /// already holds is kept.
    pub fn copy_models(&mut self, from: &str, to: &str) -> Result<()> {
        let sql = "INSERT INTO provider_models
		(provider, model, active, stale, first_seen, last_seen, test_at, test_ok, test_ms, test_msg, test_conn)
		SELECT CAST(? AS TEXT), model, active, stale, first_seen, last_seen, test_at, test_ok, test_ms, test_msg, ''
		FROM provider_models WHERE provider = ? ON CONFLICT DO NOTHING";
        self.exec(sql, args![to, from]).map(drop).map_err(|e| e.at("copy models"))
    }

    pub fn set_models_active(&mut self, provider: &str, models: &[String], active: bool) -> Result<u64> {
        let mut n = 0;
        for model in models {
            n += self.exec("UPDATE provider_models SET active = ? WHERE provider = ? AND model = ?", args![active, provider, model])?;
        }
        Ok(n)
    }

    /// Forgets models; a model that the provider still lists comes back on the next fetch.
    pub fn delete_models(&mut self, provider: &str, models: &[String]) -> Result<u64> {
        let mut n = 0;
        for model in models {
            n += self.exec("DELETE FROM provider_models WHERE provider = ? AND model = ?", args![provider, model])?;
        }
        Ok(n)
    }

    /// Stores the result of a test call.
    pub fn record_model_test(&mut self, provider: &str, model: &str, ok: bool, ms: i64, message: &str, conn: &str) -> Result<()> {
        let sql = "UPDATE provider_models SET test_at = ?, test_ok = ?, test_ms = ?, test_msg = ?, test_conn = ? WHERE provider = ? AND model = ?";
        self.exec(sql, args![now(), ok, ms, util::head(message, 300), conn, provider, model]).map(drop)
    }
}
