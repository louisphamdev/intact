use std::collections::BTreeMap;

use intact_core::{gojson, util};
use serde::Serialize;

use crate::args;
use crate::db::{Db, DbError, Result, Val};
use crate::{ERR_NOT_FOUND, now, string_map};

/// An account without its credential: whatever holds this type can be logged or serialized.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Connection {
    pub id: String,
    pub provider: String,
    pub label: String,
    #[serde(rename = "isActive")]
    pub is_active: bool,
    /// An active connection that is tried only after every other active one of its provider.
    pub standby: bool,
    /// When set, replaces the provider's upstream for this connection.
    #[serde(rename = "baseUrl")]
    pub base_url: String,
    /// Provider-specific values that are not secret.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub meta: BTreeMap<String, String>,
}

pub(crate) fn new_id() -> String {
    util::random_hex::<16>()
}

impl Db {
    /// Stores a credential and returns the record without it.
    pub fn create_connection(&mut self, provider: &str, label: &str, secret: &str) -> Result<Connection> {
        let (id, now) = (new_id(), now());
        let sql = "INSERT INTO connections (id, provider, label, secret, is_active, created_at, updated_at)
		 VALUES (?, ?, ?, ?, 1, ?, ?)";
        self.exec(sql, args![&id, provider, label, secret, &now, &now]).map_err(|e| e.at("insert connection"))?;
        Ok(Connection { id, provider: provider.into(), label: label.into(), is_active: true, ..Connection::default() })
    }

    /// Every connection, newest first, without secrets.
    pub fn list_connections(&mut self) -> Result<Vec<Connection>> {
        let sql = "SELECT id, provider, label, is_active, standby, base_url, meta FROM connections ORDER BY created_at DESC";
        let rows = self.query(sql, &[]).map_err(|e| e.at("query connections"))?;
        Ok(rows
            .iter()
            .map(|row| Connection {
                id: row.str(0),
                provider: row.str(1),
                label: row.str(2),
                is_active: row.bool(3),
                standby: row.bool(4),
                base_url: row.str(5),
                meta: string_map(&row.str(6)).unwrap_or_default(),
            })
            .collect())
    }

    /// The credential of one connection. Callers must not log it.
    pub fn secret(&mut self, id: &str) -> Result<String> {
        let row = self.query_row("SELECT secret FROM connections WHERE id = ?", args![id]).map_err(|e| e.at("read secret"))?;
        row.map(|row| row.str(0)).ok_or_else(|| DbError::new(ERR_NOT_FOUND))
    }

    pub fn delete_connection(&mut self, id: &str) -> Result<()> {
        self.change_one("DELETE FROM connections WHERE id = ?", args![id], "delete connection", ERR_NOT_FOUND)
    }

    pub fn set_label(&mut self, id: &str, label: &str) -> Result<()> {
        let sql = "UPDATE connections SET label = ?, updated_at = ? WHERE id = ?";
        self.change_one(sql, args![label, now(), id], "set label", ERR_NOT_FOUND)
    }

    /// Moves a connection to another provider. The caller checks that both reach the same upstream.
    pub fn set_provider(&mut self, id: &str, provider: &str) -> Result<()> {
        let sql = "UPDATE connections SET provider = ?, updated_at = ? WHERE id = ?";
        self.change_one(sql, args![provider, now(), id], "set provider", ERR_NOT_FOUND)
    }

    /// Merges values into the metadata of a connection.
    pub fn set_meta(&mut self, id: &str, values: &BTreeMap<String, String>) -> Result<()> {
        let patch = gojson::marshal_string(values);
        // One statement merges inside the database, so concurrent callers cannot drop each other's keys.
        let sql = if self.is_pg() {
            "UPDATE connections
		 SET meta = ((CASE WHEN meta IS NULL OR meta = '' THEN '{}' ELSE meta END)::jsonb || ?::jsonb)::text
		 WHERE id = ?"
        } else {
            "UPDATE connections
		 SET meta = json_patch(CASE WHEN meta IS NULL OR meta = '' THEN '{}' ELSE meta END, ?)
		 WHERE id = ?"
        };
        self.change_one(sql, args![patch, id], "set meta", ERR_NOT_FOUND)
    }

    pub fn set_base_url(&mut self, id: &str, base_url: &str) -> Result<()> {
        let sql = "UPDATE connections SET base_url = ?, updated_at = ? WHERE id = ?";
        self.change_one(sql, args![base_url, now(), id], "set base url", ERR_NOT_FOUND)
    }

    /// An inactive connection keeps its credential and is skipped.
    pub fn set_active(&mut self, id: &str, active: bool) -> Result<()> {
        let sql = "UPDATE connections SET is_active = ?, updated_at = ? WHERE id = ?";
        self.change_one(sql, args![active, now(), id], "set active", ERR_NOT_FOUND)
    }

    pub fn set_standby(&mut self, id: &str, standby: bool) -> Result<()> {
        let sql = "UPDATE connections SET standby = ?, updated_at = ? WHERE id = ?";
        self.change_one(sql, args![standby, now(), id], "set standby", ERR_NOT_FOUND)
    }

    /// A statement that must change a row: `missing` is the error when it changes none.
    pub(crate) fn change_one(&mut self, sql: &str, args: &[Val], action: &str, missing: &str) -> Result<()> {
        match self.exec(sql, args).map_err(|e| e.at(action))? {
            0 => Err(DbError::new(missing)),
            _ => Ok(()),
        }
    }
}
