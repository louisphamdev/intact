use crate::args;
use crate::db::{Db, Result};

impl Db {
    /// A stored setting, or "" when none is set.
    pub fn get_setting(&mut self, key: &str) -> Result<String> {
        Ok(self.query_row("SELECT value FROM settings WHERE key = ?", args![key])?.map_or_else(String::new, |row| row.str(0)))
    }

    pub fn set_setting(&mut self, key: &str, value: &str) -> Result<()> {
        let sql = "INSERT INTO settings (key, value) VALUES (?, ?)
		ON CONFLICT(key) DO UPDATE SET value = excluded.value";
        self.exec(sql, args![key, value]).map(drop).map_err(|e| e.at("set setting"))
    }
}
