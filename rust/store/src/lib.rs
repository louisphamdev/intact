//! The provider credentials, the usage counters and the logs, in SQLite or in PostgreSQL.
//!
//! The statements are blocking code on [`Db`], one method for each method of the Go store. The server runs
//! them on two threads of their own: `store.run(|db| db.list_connections()).await`.

pub mod db;

mod apikey;
mod connection;
mod contract;
mod contract_prune;
mod drift;
mod errors;
mod filter;
mod migratedb;
mod models;
mod notify;
mod oauth;
mod pending;
mod profile;
mod providerdef;
mod settings;
mod store;
mod usage;
mod values;

use std::sync::mpsc;

use intact_core::log;
use tokio::sync::oneshot;

pub use apikey::{APIKey, KeyUsageRow};
pub use connection::Connection;
pub use contract::{ContractFinding, ContractFindingHistory, ContractLearned, ContractShape, ContractSignature, ContractTrace};
pub use db::{Db, DbError, Result, Row, Val, is_postgres_dsn};
// `prune_contracts` and `APIKey::expired` take one.
pub use drift::{ShapeChange, ShapeChangeFilter, ShapeField, Verdict};
pub use errors::{ErrorFilter, ErrorVerdict, UpstreamError};
pub use filter::Filter;
pub use jiff::Timestamp;
pub use migratedb::migrate_db;
pub use models::ProviderModel;
pub use notify::NotifyChannel;
pub use oauth::OAuthCreds;
pub use pending::{PENDING_LOGIN_TTL, PendingLogin};
pub use profile::{Profile, ProfileUpdate};
pub use usage::UsageRow;
pub use values::{NilVec, parse_rfc3339};
pub(crate) use values::{now, now_ms, string_list, string_map};

/// The messages of the errors that a caller tells apart: compare `DbError::message` with them.
pub const ERR_NOT_FOUND: &str = "connection not found";
pub const ERR_KEY_NOT_FOUND: &str = "api key not found";
pub const ERR_FILTER_NOT_FOUND: &str = "filter not found";
pub const ERR_PROFILE_EXISTS: &str = "profile already exists";
pub const NO_ROWS: &str = "sql: no rows in result set";

type Job = Box<dyn FnOnce(&mut Db) + Send>;

#[derive(Clone)]
pub struct Store {
    main: mpsc::Sender<Job>,
    slow: mpsc::Sender<Job>,
}

fn worker(name: &str, mut db: Db) -> std::io::Result<mpsc::Sender<Job>> {
    let (sender, jobs) = mpsc::channel::<Job>();
    std::thread::Builder::new().name(name.into()).spawn(move || {
        for job in jobs {
            // A panic is the bug of one job. It must not take the store away from the rest.
            if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| job(&mut db))).is_err() {
                log!("store: a statement panicked");
            }
        }
    })?;
    Ok(sender)
}

impl Store {
    /// Opens the database and brings its schema up to date.
    pub fn open(path: &str) -> Result<Self> {
        // The PostgreSQL client runs an event loop of its own, which cannot start on a thread that has one.
        let open = || {
            let db = Db::open_store(path)?;
            // A database in memory belongs to its connection.
            let slow = if path == ":memory:" || path.starts_with("file:") { None } else { Some(Db::open(path)?) };
            Ok::<_, DbError>((db, slow))
        };
        let (db, slow) = std::thread::scope(|s| s.spawn(open).join()).expect("opening the store panicked")?;
        let started = |sender: std::io::Result<_>| sender.map_err(|e| DbError::new(format!("start the store thread: {e}")));
        let main = started(worker("store", db))?;
        let slow = slow.map_or_else(|| Ok(main.clone()), |db| started(worker("store-slow", db)))?;
        Ok(Self { main, slow })
    }

    /// Runs statements for a request.
    pub async fn run<T: Send + 'static>(&self, work: impl FnOnce(&mut Db) -> T + Send + 'static) -> T {
        send(&self.main, work).await
    }

    /// The same for the work that no request waits for: contract analysis, reviews and pruning.
    pub async fn run_slow<T: Send + 'static>(&self, work: impl FnOnce(&mut Db) -> T + Send + 'static) -> T {
        send(&self.slow, work).await
    }

    /// Starts a statement and does not wait for it.
    pub fn start(&self, work: impl FnOnce(&mut Db) + Send + 'static) {
        let _ = self.main.send(Box::new(work));
    }

    /// The same on the thread of `run_slow`, which runs its jobs in the order they came.
    pub fn start_slow(&self, work: impl FnOnce(&mut Db) + Send + 'static) {
        let _ = self.slow.send(Box::new(work));
    }
}

async fn send<T: Send + 'static>(to: &mpsc::Sender<Job>, work: impl FnOnce(&mut Db) -> T + Send + 'static) -> T {
    let (done, result) = oneshot::channel();
    let _ = to.send(Box::new(move |db| {
        let _ = done.send(work(db));
    }));
    result.await.expect("a statement of the store panicked")
}
