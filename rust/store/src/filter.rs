use intact_core::{gojson, util};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::args;
use crate::db::{Db, DbError, Result, Row};
use crate::{ERR_FILTER_NOT_FOUND, connection::new_id};

/// One rule that removes something from a request before it leaves for a provider. Provider "*" applies it
/// to every provider. The kinds are described in the filter module of `intact_parts`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Filter {
    #[serde(deserialize_with = "gojson::null_is_zero")]
    pub id: String,
    #[serde(deserialize_with = "gojson::null_is_zero")]
    pub provider: String,
    #[serde(deserialize_with = "gojson::null_is_zero")]
    pub kind: String,
    #[serde(deserialize_with = "gojson::null_is_zero")]
    pub pattern: String,
    #[serde(deserialize_with = "gojson::null_is_zero")]
    pub note: String,
    #[serde(deserialize_with = "gojson::null_is_zero")]
    pub enabled: bool,
}

pub(crate) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS filters (
	id         TEXT PRIMARY KEY,
	provider   TEXT NOT NULL DEFAULT '*',
	kind       TEXT NOT NULL,
	pattern    TEXT NOT NULL,
	note       TEXT NOT NULL DEFAULT '',
	enabled    INTEGER NOT NULL DEFAULT 1,
	created_at TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS settings (
	key   TEXT PRIMARY KEY,
	value TEXT NOT NULL
);";

/// The fixes first found against real providers: (provider, kind, pattern, note). They are written once, on
/// the first open, and can then be edited or deleted.
const DEFAULT_FILTERS: [(&str, &str, &str, &str); 5] = [
    ("*", "schema", "encrypted", "Cursor/MCP tool schemas; strict providers reject it"),
    ("*", "schema", "cache_control", "not a JSON Schema keyword"),
    ("*", "schema", "$id", "JSON Schema meta keyword some providers reject"),
    ("*", "schema", "example", "non-standard annotation"),
    (
        "antigravity",
        "system",
        "^x-anthropic-billing-header:.*$",
        "Claude Code fingerprint; Antigravity answers a false 429 when it sees it",
    ),
];

impl Db {
    pub(crate) fn seed_filters(&mut self) -> Result<()> {
        let row = self.query_row("SELECT COUNT(*) FROM settings WHERE key = 'filters_seeded'", &[]).map_err(|e| e.at("read settings"))?;
        if row.is_some_and(|row| row.int(0) > 0) {
            return Ok(());
        }
        for (provider, kind, pattern, note) in DEFAULT_FILTERS {
            let [provider, kind, pattern, note] = [provider, kind, pattern, note].map(String::from);
            self.save_filter(Filter { id: String::new(), provider, kind, pattern, note, enabled: true })?;
        }
        self.exec("INSERT INTO settings (key, value) VALUES ('filters_seeded', '1')", &[]).map(drop)
    }

    /// Every filter, oldest first.
    pub fn list_filters(&mut self) -> Result<Vec<Filter>> {
        let sql = "SELECT id, provider, kind, pattern, note, enabled FROM filters ORDER BY created_at, id";
        let rows = self.query(sql, &[]).map_err(|e| e.at("query filters"))?;
        let filter = |row: &Row| Filter {
            id: row.str(0),
            provider: row.str(1),
            kind: row.str(2),
            pattern: row.str(3),
            note: row.str(4),
            enabled: row.bool(5),
        };
        Ok(rows.iter().map(filter).collect())
    }

    /// Creates a filter when `f.id` is empty, or replaces the one with that id.
    pub fn save_filter(&mut self, mut f: Filter) -> Result<Filter> {
        if f.provider.is_empty() {
            f.provider = "*".into();
        }
        if f.id.is_empty() {
            f.id = new_id();
            let sql = "INSERT INTO filters (id, provider, kind, pattern, note, enabled, created_at) VALUES (?, ?, ?, ?, ?, ?, ?)";
            let created = util::rfc3339_nano(Timestamp::now());
            self.exec(sql, args![&f.id, &f.provider, &f.kind, &f.pattern, &f.note, f.enabled, created])
                .map_err(|e| e.at("insert filter"))?;
            return Ok(f);
        }
        let sql = "UPDATE filters SET provider = ?, kind = ?, pattern = ?, note = ?, enabled = ? WHERE id = ?";
        let args = args![&f.provider, &f.kind, &f.pattern, &f.note, f.enabled, &f.id];
        match self.exec(sql, args).map_err(|e| e.at("update filter"))? {
            0 => Err(DbError::new(ERR_FILTER_NOT_FOUND)),
            _ => Ok(f),
        }
    }

    pub fn delete_filter(&mut self, id: &str) -> Result<()> {
        self.change_one("DELETE FROM filters WHERE id = ?", args![id], "delete filter", ERR_FILTER_NOT_FOUND)
    }
}
