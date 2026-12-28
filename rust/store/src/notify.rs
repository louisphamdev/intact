use std::collections::BTreeMap;

use intact_core::{gojson, util};
use serde::{Deserialize, Serialize};

use crate::args;
use crate::db::{Db, Result, Row};
use crate::{now, string_list, string_map};

/// A place intact sends alerts to: a Telegram chat (or a topic of a forum group), or a webhook. `config`
/// holds the fields of the type, secrets included; the API masks them.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct NotifyChannel {
    #[serde(deserialize_with = "gojson::null_is_zero")]
    pub id: String,
    #[serde(deserialize_with = "gojson::null_is_zero")]
    pub name: String,
    /// telegram, webhook
    #[serde(rename = "type", deserialize_with = "gojson::null_is_zero")]
    pub kind: String,
    #[serde(deserialize_with = "gojson::null_is_zero")]
    pub enabled: bool,
    /// Empty: every event.
    #[serde(deserialize_with = "gojson::null_is_zero")]
    pub events: Vec<String>,
    pub config: Option<BTreeMap<String, String>>,
    #[serde(deserialize_with = "gojson::null_is_zero")]
    pub created: String,
    #[serde(rename = "lastAt", deserialize_with = "gojson::null_is_zero")]
    pub last_at: String,
    #[serde(rename = "lastError", deserialize_with = "gojson::null_is_zero")]
    pub last_err: String,
}

pub(crate) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS notify_channels (
	id       TEXT PRIMARY KEY,
	name     TEXT NOT NULL,
	type     TEXT NOT NULL,
	enabled  INTEGER NOT NULL DEFAULT 1,
	events   TEXT NOT NULL DEFAULT '[]',
	config   TEXT NOT NULL DEFAULT '{}',
	created  TEXT NOT NULL,
	last_at  TEXT NOT NULL DEFAULT '',
	last_err TEXT NOT NULL DEFAULT ''
);";

impl Db {
    /// Every channel, oldest first.
    pub fn list_notify_channels(&mut self) -> Result<Vec<NotifyChannel>> {
        let sql = "SELECT id, name, type, enabled, events, config, created, last_at, last_err FROM notify_channels ORDER BY created, id";
        let channel = |row: &Row| NotifyChannel {
            id: row.str(0),
            name: row.str(1),
            kind: row.str(2),
            enabled: row.bool(3),
            events: string_list(&row.str(4)).unwrap_or_default(),
            config: Some(string_map(&row.str(5)).unwrap_or_default()),
            created: row.str(6),
            last_at: row.str(7),
            last_err: row.str(8),
        };
        Ok(self.query(sql, &[])?.iter().map(channel).collect())
    }

    /// Creates a channel (empty id) or replaces one.
    pub fn save_notify_channel(&mut self, mut c: NotifyChannel) -> Result<NotifyChannel> {
        if c.id.is_empty() {
            c.id = util::random_hex::<6>();
            c.created = now();
        }
        let sql = "INSERT INTO notify_channels (id, name, type, enabled, events, config, created) VALUES (?,?,?,?,?,?,?)
		ON CONFLICT(id) DO UPDATE SET name=excluded.name, type=excluded.type, enabled=excluded.enabled, events=excluded.events,
		config=excluded.config";
        let (events, config) = (gojson::marshal_string(&c.events), gojson::marshal_string(&c.config));
        self.exec(sql, args![&c.id, &c.name, &c.kind, c.enabled, events, config, &c.created])?;
        Ok(c)
    }

    pub fn delete_notify_channel(&mut self, id: &str) -> Result<()> {
        self.exec("DELETE FROM notify_channels WHERE id = ?", args![id]).map(drop)
    }

    /// Records the outcome of the last send to a channel.
    pub fn note_notify_sent(&mut self, id: &str, error: &str) {
        let _ = self.exec("UPDATE notify_channels SET last_at = ?, last_err = ? WHERE id = ?", args![now(), error, id]);
    }
}
