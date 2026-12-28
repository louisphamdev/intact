use crate::NO_ROWS;
use crate::args;
use crate::db::{Db, DbError, Result};

/// What one connection needs to refresh its access token. It is empty for a plain API-key connection.
#[derive(Debug, Clone, Default)]
pub struct OAuthCreds {
    pub refresh_token: String,
    pub token_url: String,
    pub client_id: String,
    pub client_secret: String,
    /// RFC 3339; empty means unknown.
    pub expires_at: String,
}

/// The columns that the connections table of an older database has not got.
const COLUMNS: [&str; 8] = [
    "refresh_token TEXT NOT NULL DEFAULT ''",
    "token_url     TEXT NOT NULL DEFAULT ''",
    "client_id     TEXT NOT NULL DEFAULT ''",
    "client_secret TEXT NOT NULL DEFAULT ''",
    "expires_at    TEXT NOT NULL DEFAULT ''",
    // Overrides the provider's upstream for one connection.
    "base_url      TEXT NOT NULL DEFAULT ''",
    // Provider-specific values that are not secret, as a JSON object.
    "meta          TEXT NOT NULL DEFAULT '{}'",
    // An active connection that serves only when every other active one of its provider failed.
    "standby       INTEGER NOT NULL DEFAULT 0",
];

impl Db {
    pub(crate) fn migrate_oauth(&mut self) -> Result<()> {
        let have = self.columns("connections").map_err(|e| e.at("read table info"))?;
        for column in COLUMNS {
            let name = column.split(' ').next().unwrap_or(column);
            if !have.iter().any(|h| h == name) {
                let sql = format!("ALTER TABLE connections ADD COLUMN {column}");
                self.exec(&sql, &[]).map_err(|e| e.at(&format!("add column {name}")))?;
            }
        }
        Ok(())
    }

    /// The refresh configuration of a connection.
    pub fn oauth(&mut self, id: &str) -> Result<OAuthCreds> {
        let sql = "SELECT refresh_token, token_url, client_id, client_secret, expires_at
		 FROM connections WHERE id = ?";
        let row =
            self.query_row(sql, args![id]).and_then(|row| row.ok_or_else(|| DbError::new(NO_ROWS))).map_err(|e| e.at("read oauth"))?;
        Ok(OAuthCreds {
            refresh_token: row.str(0),
            token_url: row.str(1),
            client_id: row.str(2),
            client_secret: row.str(3),
            expires_at: row.str(4),
        })
    }

    pub fn set_oauth(&mut self, id: &str, c: &OAuthCreds) -> Result<()> {
        let sql = "UPDATE connections SET refresh_token=?, token_url=?, client_id=?,
		 client_secret=?, expires_at=? WHERE id=?";
        let args = args![&c.refresh_token, &c.token_url, &c.client_id, &c.client_secret, &c.expires_at, id];
        self.exec(sql, args).map(drop).map_err(|e| e.at("set oauth"))
    }

    /// Replaces the access token and its expiry after a refresh. The rest of the configuration stays.
    pub fn update_access_token(&mut self, id: &str, access_token: &str, expires_at: &str) -> Result<()> {
        let sql = "UPDATE connections SET secret=?, expires_at=? WHERE id=?";
        self.exec(sql, args![access_token, expires_at, id]).map(drop).map_err(|e| e.at("update access token"))
    }

    /// The same with a rotated refresh token. An empty one keeps the current one.
    pub fn update_after_refresh(&mut self, id: &str, access_token: &str, refresh_token: &str, expires_at: &str) -> Result<()> {
        if refresh_token.is_empty() {
            return self.update_access_token(id, access_token, expires_at);
        }
        let sql = "UPDATE connections SET secret=?, refresh_token=?, expires_at=? WHERE id=?";
        self.exec(sql, args![access_token, refresh_token, expires_at, id]).map(drop).map_err(|e| e.at("update after refresh"))
    }
}
