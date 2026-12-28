use serde::Serialize;

use crate::args;
use crate::db::{Db, Result, Row};

/// The token total of one day for an account and model: the only usage record that intact keeps.
#[derive(Debug, Clone, Default, Serialize)]
pub struct UsageRow {
    pub day: String,
    #[serde(rename = "connectionId")]
    pub connection_id: String,
    pub model: String,
    #[serde(rename = "inputTokens")]
    pub input_tokens: i64,
    #[serde(rename = "outputTokens")]
    pub output_tokens: i64,
    #[serde(rename = "cachedTokens")]
    pub cached_tokens: i64,
    pub requests: i64,
}

impl Db {
    /// Adds one request to the daily counter of a day, account and model. `cached` is the part of `input`
    /// that was read from the provider's cache.
    pub fn add_usage(&mut self, day: &str, connection_id: &str, model: &str, input: i64, output: i64, cached: i64) -> Result<()> {
        let sql = "INSERT INTO usage_daily (day, connection_id, model, input_tokens, output_tokens, cached_tokens, requests)
		 VALUES (?, ?, ?, ?, ?, ?, 1)
		 ON CONFLICT(day, connection_id, model) DO UPDATE SET
		   input_tokens  = usage_daily.input_tokens  + excluded.input_tokens,
		   output_tokens = usage_daily.output_tokens + excluded.output_tokens,
		   cached_tokens = usage_daily.cached_tokens + excluded.cached_tokens,
		   requests      = usage_daily.requests      + 1";
        self.exec(sql, args![day, connection_id, model, input, output, cached]).map(drop).map_err(|e| e.at("add usage"))
    }

    /// The daily counters, newest day first.
    pub fn usage(&mut self) -> Result<Vec<UsageRow>> {
        let sql = "SELECT day, connection_id, model, input_tokens, output_tokens, cached_tokens, requests
		 FROM usage_daily ORDER BY day DESC, connection_id, model";
        let usage = |row: &Row| UsageRow {
            day: row.str(0),
            connection_id: row.str(1),
            model: row.str(2),
            input_tokens: row.int(3),
            output_tokens: row.int(4),
            cached_tokens: row.int(5),
            requests: row.int(6),
        };
        Ok(self.query(sql, &[]).map_err(|e| e.at("query usage"))?.iter().map(usage).collect())
    }

    pub(crate) fn migrate_usage_cached(&mut self) -> Result<()> {
        for table in ["usage_daily", "usage_key_daily"] {
            self.add_column(table, "cached_tokens INTEGER NOT NULL DEFAULT 0", &format!("add column cached_tokens to {table}"))?;
        }
        Ok(())
    }
}
