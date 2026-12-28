use intact_core::{gojson, util};
use jiff::Timestamp;
use serde::Serialize;

use crate::args;
use crate::db::{Db, DbError, Result, Row};
use crate::{ERR_KEY_NOT_FOUND, connection::new_id, now, parse_rfc3339, string_list};

/// A token a client sends to /v1, /api and /mcp. `key` is filled only when the full value is asked for.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct APIKey {
    pub id: String,
    pub name: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub key: String,
    pub masked: String,
    pub enabled: bool,
    pub trusted: bool,
    /// The "<provider>/<model>" ids the key may call. `None` or empty means every model.
    pub models: Option<Vec<String>>,
    /// RFC 3339 in UTC; empty means that the key never expires.
    #[serde(rename = "expiresAt")]
    pub expires_at: String,
    /// The most requests in any 60 seconds; 0 means no cap.
    pub rpm: i64,
    #[serde(rename = "lastUsed")]
    pub last_used: String,
    #[serde(rename = "createdAt")]
    pub created_at: String,
}

impl APIKey {
    pub fn expired(&self, now: Timestamp) -> bool {
        !self.expires_at.is_empty() && parse_rfc3339(&self.expires_at).is_none_or(|end| now >= end)
    }
}

/// The total of one day for an API key and model.
#[derive(Debug, Clone, Default, Serialize)]
pub struct KeyUsageRow {
    pub day: String,
    pub model: String,
    #[serde(rename = "inputTokens")]
    pub input_tokens: i64,
    #[serde(rename = "outputTokens")]
    pub output_tokens: i64,
    #[serde(rename = "cachedTokens")]
    pub cached_tokens: i64,
    pub requests: i64,
}

pub(crate) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS api_keys (
	id         TEXT PRIMARY KEY,
	name       TEXT NOT NULL,
	key        TEXT NOT NULL UNIQUE,
	enabled    INTEGER NOT NULL DEFAULT 1,
	trusted    INTEGER NOT NULL DEFAULT 0,
	models     TEXT NOT NULL DEFAULT '',
	created_at TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS usage_key_daily (
	day           TEXT NOT NULL,
	key_id        TEXT NOT NULL,
	model         TEXT NOT NULL,
	input_tokens  INTEGER NOT NULL DEFAULT 0,
	output_tokens INTEGER NOT NULL DEFAULT 0,
	cached_tokens INTEGER NOT NULL DEFAULT 0,
	requests      INTEGER NOT NULL DEFAULT 0,
	PRIMARY KEY (day, key_id, model)
);";

fn mask(key: &str) -> String {
    let bytes = key.as_bytes();
    if bytes.len() < 16 {
        return "••••".into();
    }
    format!("{}••••••••{}", String::from_utf8_lossy(&bytes[..10]), String::from_utf8_lossy(&bytes[bytes.len() - 4..]))
}

/// An empty list is stored as "", which means every model.
fn encode_models(models: &[String]) -> String {
    let mut out: Vec<&str> = Vec::new();
    for model in models.iter().map(|m| m.trim()) {
        if !model.is_empty() && !out.contains(&model) {
            out.push(model);
        }
    }
    if out.is_empty() { String::new() } else { gojson::marshal_string(&out) }
}

/// "" and a list that does not parse both mean every model: only `encode_models` writes the column.
fn parse_models(stored: &str) -> Option<Vec<String>> {
    string_list(stored)
}

impl Db {
    pub(crate) fn migrate_api_keys(&mut self) -> Result<()> {
        let have = self.columns("api_keys")?;
        for (name, definition) in [
            ("trusted", "INTEGER NOT NULL DEFAULT 0"),
            ("models", "TEXT NOT NULL DEFAULT ''"),
            ("expires_at", "TEXT NOT NULL DEFAULT ''"),
            ("rpm", "INTEGER NOT NULL DEFAULT 0"),
            ("last_used", "TEXT NOT NULL DEFAULT ''"),
        ] {
            if !have.iter().any(|h| h == name) {
                let sql = format!("ALTER TABLE api_keys ADD COLUMN {name} {definition}");
                self.exec(&sql, &[]).map_err(|e| e.at(&format!("alter api_keys add {name}")))?;
            }
        }
        Ok(())
    }

    /// Makes a new random key and returns it in full. An empty model list lets the key call every model.
    pub fn create_api_key(&mut self, name: &str, models: &[String]) -> Result<APIKey> {
        let encoded = encode_models(models);
        let key = format!("sk-intact-{}", util::random_hex::<24>());
        let k = APIKey {
            id: new_id(),
            name: name.into(),
            masked: mask(&key),
            key,
            enabled: true,
            models: parse_models(&encoded),
            created_at: now(),
            ..APIKey::default()
        };
        let sql = "INSERT INTO api_keys (id, name, key, enabled, trusted, models, created_at) VALUES (?, ?, ?, 1, 0, ?, ?)";
        self.exec(sql, args![&k.id, &k.name, &k.key, encoded, &k.created_at]).map_err(|e| e.at("insert api key"))?;
        Ok(k)
    }

    /// Every key, newest first, masked.
    pub fn list_api_keys(&mut self) -> Result<Vec<APIKey>> {
        let sql =
            "SELECT id, name, key, enabled, trusted, models, expires_at, rpm, last_used, created_at FROM api_keys ORDER BY created_at DESC";
        let rows = self.query(sql, &[]).map_err(|e| e.at("query api keys"))?;
        let key = |row: &Row| APIKey {
            id: row.str(0),
            name: row.str(1),
            key: String::new(),
            masked: mask(&row.str(2)),
            enabled: row.bool(3),
            trusted: row.bool(4),
            models: parse_models(&row.str(5)),
            expires_at: row.str(6),
            rpm: row.int(7),
            last_used: row.str(8),
            created_at: row.str(9),
        };
        Ok(rows.iter().map(key).collect())
    }

    /// One key in full.
    pub fn reveal_api_key(&mut self, id: &str) -> Result<String> {
        let row = self.query_row("SELECT key FROM api_keys WHERE id = ?", args![id])?;
        row.map(|row| row.str(0)).ok_or_else(|| DbError::new(ERR_KEY_NOT_FOUND))
    }

    pub fn set_api_key_enabled(&mut self, id: &str, on: bool) -> Result<()> {
        self.change_one("UPDATE api_keys SET enabled = ? WHERE id = ?", args![on, id], "set api key", ERR_KEY_NOT_FOUND)
    }

    /// Replaces the models a key may call; an empty list allows all.
    pub fn set_api_key_models(&mut self, id: &str, models: &[String]) -> Result<()> {
        let sql = "UPDATE api_keys SET models = ? WHERE id = ?";
        self.change_one(sql, args![encode_models(models), id], "set api key models", ERR_KEY_NOT_FOUND)
    }

    /// Removes a key and its usage.
    pub fn delete_api_key(&mut self, id: &str) -> Result<()> {
        let _ = self.exec("DELETE FROM usage_key_daily WHERE key_id = ?", args![id]);
        self.change_one("DELETE FROM api_keys WHERE id = ?", args![id], "delete api key", ERR_KEY_NOT_FOUND)
    }

    pub fn valid_api_key(&mut self, key: &str) -> bool {
        !key.is_empty() && matches!(self.query_row("SELECT 1 FROM api_keys WHERE key = ? AND enabled = 1", args![key]), Ok(Some(_)))
    }

    /// Turns the trusted flag on or off. The open traces of a revoked key move to `revoked`.
    pub fn set_api_key_trusted(&mut self, id: &str, trusted: bool) -> Result<()> {
        let sql = "UPDATE api_keys SET trusted = ? WHERE id = ?";
        self.change_one(sql, args![trusted, id], "set api key trusted", ERR_KEY_NOT_FOUND)?;
        if !trusted {
            let _ = self.exec("UPDATE contract_traces SET status = 'revoked' WHERE key_id = ? AND status = 'open'", args![id]);
        }
        Ok(())
    }

    pub fn is_key_trusted(&mut self, id: &str) -> bool {
        !id.is_empty()
            && matches!(self.query_row("SELECT trusted FROM api_keys WHERE id = ? AND enabled = 1", args![id]), Ok(Some(row)) if row.bool(0))
    }

    /// The id, the name and the trusted flag of the enabled key with this token.
    pub fn api_key_info_by_token(&mut self, token: &str) -> Option<(String, String, bool)> {
        if token.is_empty() {
            return None;
        }
        let row = self.query_row("SELECT id, name, trusted FROM api_keys WHERE key = ? AND enabled = 1", args![token]).ok()??;
        Some((row.str(0), row.str(1), row.bool(2)))
    }

    /// The enabled key with this token, with its model list and limits, without the token itself.
    pub fn api_key_by_token(&mut self, token: &str) -> Option<APIKey> {
        if token.is_empty() {
            return None;
        }
        let sql = "SELECT id, name, models, expires_at, rpm FROM api_keys WHERE key = ? AND enabled = 1";
        let row = self.query_row(sql, args![token]).ok()??;
        Some(APIKey {
            id: row.str(0),
            name: row.str(1),
            enabled: true,
            models: parse_models(&row.str(2)),
            expires_at: row.str(3),
            rpm: row.int(4),
            ..APIKey::default()
        })
    }

    /// Stores a key's expiry (RFC 3339, or "" for none) and its requests per minute (0 for no cap).
    pub fn set_api_key_limits(&mut self, id: &str, expires_at: &str, rpm: i64) -> Result<()> {
        let sql = "UPDATE api_keys SET expires_at = ?, rpm = ? WHERE id = ?";
        self.change_one(sql, args![expires_at, rpm, id], "set api key limits", ERR_KEY_NOT_FOUND)
    }

    /// Adds one request to the daily counter of a key and records when the key was last used.
    pub fn add_key_usage(&mut self, day: &str, key_id: &str, model: &str, input: i64, output: i64, cached: i64) -> Result<()> {
        let sql = "INSERT INTO usage_key_daily (day, key_id, model, input_tokens, output_tokens, cached_tokens, requests)
		 VALUES (?, ?, ?, ?, ?, ?, 1)
		 ON CONFLICT(day, key_id, model) DO UPDATE SET
		   input_tokens  = usage_key_daily.input_tokens  + excluded.input_tokens,
		   output_tokens = usage_key_daily.output_tokens + excluded.output_tokens,
		   cached_tokens = usage_key_daily.cached_tokens + excluded.cached_tokens,
		   requests      = usage_key_daily.requests + 1";
        self.exec(sql, args![day, key_id, model, input, output, cached]).map_err(|e| e.at("add key usage"))?;
        self.exec("UPDATE api_keys SET last_used = ? WHERE id = ?", args![now(), key_id]).map(drop)
    }

    /// The daily counters of a key from day `since` on, newest day first.
    pub fn key_usage(&mut self, key_id: &str, since: &str) -> Result<Vec<KeyUsageRow>> {
        let sql = "SELECT day, model, input_tokens, output_tokens, cached_tokens, requests FROM usage_key_daily
		 WHERE key_id = ? AND day >= ? ORDER BY day DESC, model";
        let rows = self.query(sql, args![key_id, since]).map_err(|e| e.at("query key usage"))?;
        let usage = |row: &Row| KeyUsageRow {
            day: row.str(0),
            model: row.str(1),
            input_tokens: row.int(2),
            output_tokens: row.int(3),
            cached_tokens: row.int(4),
            requests: row.int(5),
        };
        Ok(rows.iter().map(usage).collect())
    }
}
