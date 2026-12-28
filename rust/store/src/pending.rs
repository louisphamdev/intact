use jiff::{SignedDuration, Timestamp};

use crate::args;
use crate::db::{Db, Result};
use crate::{now, parse_rfc3339};

/// An OAuth sign-in that waits for its code. It is stored so that a restart between the sign-in page and the
/// pasted code does not lose the PKCE verifier.
#[derive(Debug, Clone, Default)]
pub struct PendingLogin {
    pub state: String,
    pub provider: String,
    pub verifier: String,
    pub label: String,
    /// Set by `take_pending_login`; `put_pending_login` stores the current time.
    pub created: Timestamp,
}

/// How long a sign-in may take.
pub const PENDING_LOGIN_TTL: SignedDuration = SignedDuration::from_mins(30);

pub(crate) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS oauth_pending (
	state      TEXT PRIMARY KEY,
	provider   TEXT NOT NULL,
	verifier   TEXT NOT NULL,
	label      TEXT NOT NULL DEFAULT '',
	created_at TEXT NOT NULL
);";

impl Db {
    /// Stores a sign-in and drops the expired ones.
    pub fn put_pending_login(&mut self, p: &PendingLogin) -> Result<()> {
        let cut = intact_core::util::rfc3339(Timestamp::now() - PENDING_LOGIN_TTL);
        let _ = self.exec("DELETE FROM oauth_pending WHERE created_at < ?", args![cut]);
        let sql = "INSERT INTO oauth_pending (state, provider, verifier, label, created_at) VALUES (?, ?, ?, ?, ?)";
        self.exec(sql, args![&p.state, &p.provider, &p.verifier, &p.label, now()]).map(drop).map_err(|e| e.at("store pending login"))
    }

    /// Returns a sign-in once and forgets it; an expired one is reported as missing.
    pub fn take_pending_login(&mut self, state: &str) -> Option<PendingLogin> {
        // One statement deletes and reads, so two requests with the same pasted code cannot both take it.
        let sql = "DELETE FROM oauth_pending WHERE state = ? RETURNING state, provider, verifier, label, created_at";
        let row = self.query_row(sql, args![state]).ok()??;
        let created = parse_rfc3339(&row.str(4))?;
        (Timestamp::now().duration_since(created) <= PENDING_LOGIN_TTL).then(|| PendingLogin {
            state: row.str(0),
            provider: row.str(1),
            verifier: row.str(2),
            label: row.str(3),
            created,
        })
    }
}
