use intact_core::gojson;
use serde::Serialize;

use crate::args;
use crate::db::{Db, DbError, Result, Row};
use crate::{ERR_NOT_FOUND, ERR_PROFILE_EXISTS, connection::new_id, now, string_list};

/// A named group of one provider's accounts. A call that names the profile ("<provider>-<name>/<model>") is
/// served by the members alone; every other call of the provider keeps all of its accounts.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Profile {
    pub id: String,
    pub provider: String,
    pub name: String,
    /// Connection ids in the order they were added. A member that is gone or off does not serve.
    pub members: Vec<String>,
    /// The model ids the profile serves, when it has its own list; empty means all of its provider's. The
    /// level variants ("-high", …) of a listed model are served with it.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<String>,
    #[serde(rename = "createdAt")]
    pub created_at: String,
    #[serde(rename = "updatedAt")]
    pub updated_at: String,
}

/// The fields that a caller wants to change; `None` keeps the stored value.
#[derive(Debug, Clone, Default)]
pub struct ProfileUpdate {
    pub name: Option<String>,
    pub members: Option<Vec<String>>,
    pub models: Option<Vec<String>>,
}

pub(crate) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS profiles (
	id         TEXT PRIMARY KEY,
	provider   TEXT NOT NULL,
	name       TEXT NOT NULL,
	members    TEXT NOT NULL DEFAULT '[]',
	models     TEXT NOT NULL DEFAULT '',
	created_at TEXT NOT NULL,
	updated_at TEXT NOT NULL,
	UNIQUE (provider, name)
);";

fn profile(row: &Row) -> Profile {
    Profile {
        id: row.str(0),
        provider: row.str(1),
        name: row.str(2),
        members: string_list(&row.str(3)).unwrap_or_default(),
        models: string_list(&row.str(4)).unwrap_or_default(),
        created_at: row.str(5),
        updated_at: row.str(6),
    }
}

/// An empty list is stored as "": the profile has no list of its own.
fn encode_models(models: &[String]) -> String {
    if models.is_empty() { String::new() } else { gojson::marshal_string(models) }
}

fn refused(e: DbError, action: &str) -> DbError {
    if e.is_unique_violation() { DbError::new(ERR_PROFILE_EXISTS) } else { e.at(action) }
}

impl Db {
    pub(crate) fn migrate_profiles(&mut self) -> Result<()> {
        if !self.columns("profiles")?.iter().any(|c| c == "models") {
            let sql = "ALTER TABLE profiles ADD COLUMN models TEXT NOT NULL DEFAULT ''";
            self.exec(sql, &[]).map_err(|e| e.at("alter profiles add models"))?;
        }
        Ok(())
    }

    /// An empty model list means "serve everything that the provider does".
    pub fn create_profile(&mut self, provider: &str, name: &str, members: &[String], models: &[String]) -> Result<Profile> {
        let (id, now) = (new_id(), now());
        let sql = "INSERT INTO profiles (id, provider, name, members, models, created_at, updated_at)
		 VALUES (?, ?, ?, ?, ?, ?, ?)";
        let args = args![&id, provider, name, gojson::marshal_string(members), encode_models(models), &now, &now];
        self.exec(sql, args).map_err(|e| refused(e, "insert profile"))?;
        Ok(Profile {
            id,
            provider: provider.into(),
            name: name.into(),
            members: members.to_vec(),
            models: models.to_vec(),
            created_at: now.clone(),
            updated_at: now,
        })
    }

    /// Every profile, oldest first.
    pub fn list_profiles(&mut self) -> Result<Vec<Profile>> {
        let sql = "SELECT id, provider, name, members, models, created_at, updated_at FROM profiles ORDER BY created_at ASC";
        Ok(self.query(sql, &[]).map_err(|e| e.at("query profiles"))?.iter().map(profile).collect())
    }

    /// An empty members or models list sets that empty value, and an empty name keeps the name.
    pub fn update_profile(&mut self, id: &str, change: ProfileUpdate) -> Result<Profile> {
        let mut p = self.profile(id)?;
        if let Some(name) = change.name.filter(|name| !name.is_empty()) {
            p.name = name;
        }
        if let Some(members) = change.members {
            p.members = members;
        }
        if let Some(models) = change.models {
            p.models = models;
        }
        p.updated_at = now();
        let sql = "UPDATE profiles SET name = ?, members = ?, models = ?, updated_at = ? WHERE id = ?";
        let args = args![&p.name, gojson::marshal_string(&p.members), encode_models(&p.models), &p.updated_at, id];
        match self.exec(sql, args).map_err(|e| refused(e, "update profile"))? {
            0 => Err(DbError::new(ERR_NOT_FOUND)),
            _ => Ok(p),
        }
    }

    pub fn profile(&mut self, id: &str) -> Result<Profile> {
        let sql = "SELECT id, provider, name, members, models, created_at, updated_at FROM profiles WHERE id = ?";
        let row = self.query_row(sql, args![id]).map_err(|e| e.at("read profile"))?;
        row.map(|row| profile(&row)).ok_or_else(|| DbError::new(ERR_NOT_FOUND))
    }

    pub fn delete_profile(&mut self, id: &str) -> Result<()> {
        self.change_one("DELETE FROM profiles WHERE id = ?", args![id], "delete profile", ERR_NOT_FOUND)
    }
}
