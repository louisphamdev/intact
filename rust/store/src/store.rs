//! The schema, and the upgrade of a database that an older build wrote.

use std::path::Path;

use crate::db::{self, Db, DbError, Result};
use crate::{apikey, contract, drift, errors, filter, models, notify, pending, profile, providerdef};

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS connections (
	id          TEXT PRIMARY KEY,
	provider    TEXT NOT NULL,
	label       TEXT NOT NULL,
	secret      TEXT NOT NULL,
	is_active   INTEGER NOT NULL DEFAULT 1,
	created_at  TEXT NOT NULL,
	updated_at  TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS usage_daily (
	day           TEXT NOT NULL,
	connection_id TEXT NOT NULL,
	model         TEXT NOT NULL,
	input_tokens  INTEGER NOT NULL DEFAULT 0,
	output_tokens INTEGER NOT NULL DEFAULT 0,
	cached_tokens INTEGER NOT NULL DEFAULT 0,
	requests      INTEGER NOT NULL DEFAULT 0,
	PRIMARY KEY (day, connection_id, model)
);";

impl Db {
    /// Opens the database at `path` and brings its schema up to date.
    pub fn open_store(path: &str) -> Result<Self> {
        let mut db = Self::open(path)?;
        db.migrate()?;
        if db::is_file(path) {
            for sidecar in [format!("{path}-wal"), format!("{path}-shm")] {
                let sidecar = Path::new(&sidecar);
                if sidecar.exists() {
                    db::owner_only(sidecar).map_err(|e| DbError::new(format!("chmod database sidecar: {e}")))?;
                }
            }
        }
        Ok(db)
    }

    pub fn migrate(&mut self) -> Result<()> {
        self.apply(SCHEMA, "apply schema")?;
        self.apply(models::SCHEMA, "apply models schema")?;
        self.migrate_models()?;
        self.apply(errors::SCHEMA, "apply errors schema")?;
        self.migrate_errors()?;
        self.apply(errors::VERDICTS_SCHEMA, "apply error verdicts schema")?;
        self.migrate_verdicts()?;
        self.apply(notify::SCHEMA, "apply notify schema")?;
        self.apply(providerdef::SCHEMA, "apply provider defs schema")?;
        self.apply(pending::SCHEMA, "apply pending schema")?;
        self.apply(drift::SCHEMA, "apply drift schema")?;
        self.migrate_drift()?;
        self.apply(apikey::SCHEMA, "apply api key schema")?;
        self.apply(contract::SCHEMA, "apply contract schema")?;
        self.apply(filter::SCHEMA, "apply filter schema")?;
        self.apply(profile::SCHEMA, "apply profiles schema")?;
        self.migrate_profiles()?;
        self.migrate_api_keys().map_err(|e| e.at("migrate api keys"))?;
        self.migrate_oauth()?;
        self.migrate_usage_cached()?;
        self.migrate_contract().map_err(|e| e.at("migrate contract"))?;
        self.seed_filters().map_err(|e| e.at("seed filters"))
    }

    fn apply(&mut self, schema: &str, action: &str) -> Result<()> {
        self.exec(schema, &[]).map(drop).map_err(|e| e.at(action))
    }

    /// The names of the columns that a table has.
    pub(crate) fn columns(&mut self, table: &str) -> Result<Vec<String>> {
        let query = self.table_info(table);
        Ok(self.query(&query, &[])?.iter().map(|row| row.str(1)).collect())
    }

    /// Runs an `ADD COLUMN` that fails when the column is there already. True means that it was added.
    pub(crate) fn add_column(&mut self, table: &str, column: &str, action: &str) -> Result<bool> {
        match self.exec(&format!("ALTER TABLE {table} ADD COLUMN {column}"), &[]) {
            Ok(_) => Ok(true),
            Err(e) if e.is_duplicate_column() => Ok(false),
            Err(e) => Err(e.at(action)),
        }
    }
}
