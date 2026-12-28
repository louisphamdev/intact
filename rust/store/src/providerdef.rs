use intact_core::{gojson, util};
use intact_parts::provider::Def;
use jiff::Timestamp;

use crate::ERR_NOT_FOUND;
use crate::args;
use crate::db::{Db, Result};

pub(crate) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS provider_defs (
	id         TEXT PRIMARY KEY,
	def        TEXT NOT NULL,
	updated_at TEXT NOT NULL
);";

impl Db {
    /// Every declared provider. A row that does not parse is left out.
    pub fn provider_defs(&mut self) -> Result<Vec<Def>> {
        let rows = self.query("SELECT def FROM provider_defs ORDER BY id", &[]).map_err(|e| e.at("query provider defs"))?;
        let defs = rows.iter().filter_map(|row| gojson::parse_as::<Def>(row.str(0).as_bytes()).ok());
        Ok(defs.filter(|def| !def.id.is_empty()).collect())
    }

    /// Stores a def, replacing one with the same id.
    pub fn put_provider_def(&mut self, def: &Def) -> Result<()> {
        let sql = "INSERT INTO provider_defs (id, def, updated_at) VALUES (?, ?, ?)
		ON CONFLICT(id) DO UPDATE SET def = excluded.def, updated_at = excluded.updated_at";
        self.exec(sql, args![&def.id, gojson::marshal_string(def), util::rfc3339(Timestamp::now())]).map(drop)
    }

    pub fn delete_provider_def(&mut self, id: &str) -> Result<()> {
        match self.exec("DELETE FROM provider_defs WHERE id = ?", args![id])? {
            0 => Err(crate::DbError::new(ERR_NOT_FOUND)),
            _ => Ok(()),
        }
    }
}
