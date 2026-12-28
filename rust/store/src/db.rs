//! One connection to SQLite or PostgreSQL. Every statement is written once, in the SQLite dialect.

use std::collections::HashMap;
use std::error::Error;
use std::fmt;
use std::path::Path;
use std::time::Duration;

use bytes::BytesMut;
use postgres::types::{Format, FromSql, IsNull, ToSql, Type};
use postgres::{NoTls, SimpleQueryMessage, Statement};
use rusqlite::types::ValueRef;

#[derive(Debug, Clone, PartialEq)]
pub enum Val {
    Null,
    Int(i64),
    Real(f64),
    Text(String),
    Blob(Vec<u8>),
}

macro_rules! val_from {
    ($($from:ty, $v:ident => $to:expr;)*) => { $(impl From<$from> for Val { fn from($v: $from) -> Self { $to } })* };
}
val_from! {
    i64, v => Self::Int(v);
    i32, v => Self::Int(v.into());
    u32, v => Self::Int(v.into());
    u16, v => Self::Int(v.into());
    usize, v => Self::Int(v as i64);
    u64, v => Self::Int(v as i64);
    // The flag columns are INTEGER in both engines.
    bool, v => Self::Int(v.into());
    f64, v => Self::Real(v);
    String, v => Self::Text(v);
    &String, v => Self::Text(v.clone());
    &str, v => Self::Text(v.to_owned());
    Vec<u8>, v => Self::Blob(v);
    &[u8], v => Self::Blob(v.to_vec());
}

impl<T: Into<Val>> From<Option<T>> for Val {
    fn from(v: Option<T>) -> Self {
        v.map_or(Self::Null, Into::into)
    }
}

/// The arguments of a statement: `args![id, name, 5]`.
#[macro_export]
macro_rules! args {
    ($($v:expr),* $(,)?) => { &[$($crate::db::Val::from($v)),*] as &[$crate::db::Val] };
}

/// One row. A NULL reads as the zero value; use the `opt_` forms where that differs.
#[derive(Debug, Clone)]
pub struct Row(pub Vec<Val>);

impl Row {
    pub fn is_null(&self, i: usize) -> bool {
        self.0[i] == Val::Null
    }

    pub fn str(&self, i: usize) -> String {
        match &self.0[i] {
            Val::Null => String::new(),
            Val::Int(n) => n.to_string(),
            Val::Real(n) => n.to_string(),
            Val::Text(s) => s.clone(),
            Val::Blob(b) => String::from_utf8_lossy(b).into_owned(),
        }
    }

    pub fn int(&self, i: usize) -> i64 {
        match &self.0[i] {
            Val::Null => 0,
            Val::Int(n) => *n,
            Val::Real(n) => *n as i64,
            Val::Text(s) => s.trim().parse().unwrap_or(0),
            Val::Blob(b) => String::from_utf8_lossy(b).trim().parse().unwrap_or(0),
        }
    }

    pub fn real(&self, i: usize) -> f64 {
        match &self.0[i] {
            Val::Real(n) => *n,
            Val::Text(s) => s.trim().parse().unwrap_or(0.0),
            _ => self.int(i) as f64,
        }
    }

    pub fn bool(&self, i: usize) -> bool {
        self.int(i) != 0
    }

    pub fn blob(&self, i: usize) -> Vec<u8> {
        match &self.0[i] {
            Val::Blob(b) => b.clone(),
            _ => self.str(i).into_bytes(),
        }
    }

    pub fn opt_str(&self, i: usize) -> Option<String> {
        (!self.is_null(i)).then(|| self.str(i))
    }

    pub fn opt_int(&self, i: usize) -> Option<i64> {
        (!self.is_null(i)).then(|| self.int(i))
    }

    pub fn opt_real(&self, i: usize) -> Option<f64> {
        (!self.is_null(i)).then(|| self.real(i))
    }
}

#[derive(Debug, Clone)]
pub struct DbError {
    pub message: String,
    /// The SQLSTATE of PostgreSQL.
    code: String,
}

pub type Result<T> = std::result::Result<T, DbError>;

impl DbError {
    pub fn new(message: impl Into<String>) -> Self {
        Self { message: message.into(), code: String::new() }
    }

    /// Puts the action in front of the reason, as `fmt.Errorf("action: %w", err)`.
    pub fn at(self, action: &str) -> Self {
        Self { message: format!("{action}: {}", self.message), code: self.code }
    }

    /// An ADD COLUMN for a column that exists. Migrations use it to run a backfill only on the first start.
    pub fn is_duplicate_column(&self) -> bool {
        self.code == "42701" || self.message.contains("duplicate column")
    }

    pub fn is_unique_violation(&self) -> bool {
        self.code == "23505" || self.message.contains("UNIQUE constraint failed")
    }
}

impl fmt::Display for DbError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl Error for DbError {}

impl From<rusqlite::Error> for DbError {
    fn from(e: rusqlite::Error) -> Self {
        Self::new(e.to_string())
    }
}

impl From<postgres::Error> for DbError {
    fn from(e: postgres::Error) -> Self {
        let code = e.code().map(|c| c.code().to_owned()).unwrap_or_default();
        let message =
            e.as_db_error().map_or_else(|| intact_core::net::reason(&e), |d| format!("{} (SQLSTATE {})", d.message(), d.code().code()));
        Self { message, code }
    }
}

// ---------- PostgreSQL values ----------

/// Every argument goes as text, and the server reads it as the type of its place in the statement.
impl ToSql for Val {
    fn to_sql(&self, ty: &Type, out: &mut BytesMut) -> std::result::Result<IsNull, Box<dyn Error + Sync + Send>> {
        match self {
            Self::Null => return Ok(IsNull::Yes),
            Self::Int(n) => out.extend_from_slice(n.to_string().as_bytes()),
            Self::Real(n) => out.extend_from_slice(n.to_string().as_bytes()),
            Self::Text(s) if *ty == Type::BYTEA => out.extend_from_slice(s.as_bytes()),
            // PostgreSQL refuses a NUL in a text, and the row would be lost.
            Self::Text(s) => out.extend(s.bytes().filter(|b| *b != 0)),
            Self::Blob(b) if *ty == Type::BYTEA => out.extend_from_slice(b),
            Self::Blob(b) => out.extend(String::from_utf8_lossy(b).bytes().filter(|b| *b != 0)),
        }
        Ok(IsNull::No)
    }

    fn accepts(_: &Type) -> bool {
        true
    }

    fn encode_format(&self, ty: &Type) -> Format {
        if *ty == Type::BYTEA { Format::Binary } else { Format::Text }
    }

    postgres::types::to_sql_checked!();
}

impl<'a> FromSql<'a> for Val {
    fn from_sql(ty: &Type, raw: &'a [u8]) -> std::result::Result<Self, Box<dyn Error + Sync + Send>> {
        Ok(match *ty {
            Type::INT8 => Self::Int(i64::from_sql(ty, raw)?),
            Type::INT4 => Self::Int(i32::from_sql(ty, raw)?.into()),
            Type::INT2 => Self::Int(i16::from_sql(ty, raw)?.into()),
            Type::BOOL => Self::Int(bool::from_sql(ty, raw)?.into()),
            Type::FLOAT8 => Self::Real(f64::from_sql(ty, raw)?),
            Type::FLOAT4 => Self::Real(f32::from_sql(ty, raw)?.into()),
            // SUM of a BIGINT column.
            Type::NUMERIC => numeric(raw)?,
            Type::BYTEA => Self::Blob(raw.to_vec()),
            _ => Self::Text(std::str::from_utf8(raw)?.to_owned()),
        })
    }

    fn from_sql_null(_: &Type) -> std::result::Result<Self, Box<dyn Error + Sync + Send>> {
        Ok(Self::Null)
    }

    fn accepts(_: &Type) -> bool {
        true
    }
}

/// The binary form: digits of base 10,000, the weight of the first one, the sign and the scale.
fn numeric(raw: &[u8]) -> std::result::Result<Val, Box<dyn Error + Sync + Send>> {
    let word = |i: usize| raw.get(i * 2..i * 2 + 2).map(|b| i16::from_be_bytes([b[0], b[1]])).ok_or("a short numeric");
    let (digits, weight, sign, scale) = (word(0)?, word(1)?, word(2)?, word(3)?);
    if sign as u16 >= 0xc000 {
        return Ok(Val::Real(f64::NAN));
    }
    let negative = if sign as u16 == 0x4000 { -1 } else { 1 };
    if scale == 0 && weight < 4 {
        let mut n = 0i64;
        for i in 0..=weight.max(-1) {
            n = n * 10_000 + if i < digits { i64::from(word(4 + i as usize)?) } else { 0 };
        }
        return Ok(Val::Int(n * negative));
    }
    let mut n = 0.0;
    for i in 0..digits {
        n += f64::from(word(4 + i as usize)?) * 10_000f64.powi(i32::from(weight - i));
    }
    Ok(Val::Real(n * negative as f64))
}

// ---------- the connection ----------

enum Conn {
    Sqlite(rusqlite::Connection),
    Pg(Box<Pg>),
}

struct Pg {
    client: postgres::Client,
    config: postgres::Config,
    /// The prepared statement of each source text.
    prepared: HashMap<String, Statement>,
}

/// The most statements that a connection keeps prepared. The texts are constants, but for a few filters.
const MAX_PREPARED: usize = 300;

pub struct Db {
    conn: Conn,
    /// A transaction is open, so a lost connection must not be replaced.
    in_tx: bool,
}

pub fn is_postgres_dsn(path: &str) -> bool {
    path.starts_with("postgres://") || path.starts_with("postgresql://")
}

pub fn is_file(path: &str) -> bool {
    !is_postgres_dsn(path) && path != ":memory:" && !path.starts_with("file:")
}

impl Db {
    pub fn open(path: &str) -> Result<Self> {
        let conn = if is_postgres_dsn(path) {
            let config = pg_config(path)?;
            let client = config.connect(NoTls).map_err(|e| DbError::from(e).at("connect to postgres"))?;
            Conn::Pg(Box::new(Pg { client, config, prepared: HashMap::new() }))
        } else {
            if is_file(path) {
                private_file(Path::new(path)).map_err(|e| DbError::new(format!("open database file: {e}")))?;
            }
            let conn = rusqlite::Connection::open(path)?;
            conn.busy_timeout(Duration::from_secs(5))?;
            // WAL keeps a reader from blocking the writer: the dashboard reads while requests are served.
            conn.pragma_update(None, "journal_mode", "WAL")?;
            conn.pragma_update(None, "synchronous", "NORMAL")?;
            conn.set_prepared_statement_cache_capacity(64);
            Conn::Sqlite(conn)
        };
        Ok(Self { conn, in_tx: false })
    }

    pub fn is_pg(&self) -> bool {
        matches!(self.conn, Conn::Pg(_))
    }

    /// Runs a statement and returns the number of rows it changed. Without arguments the text can hold
    /// several statements.
    pub fn exec(&mut self, sql: &str, args: &[Val]) -> Result<u64> {
        self.reconnect()?;
        match &mut self.conn {
            Conn::Sqlite(conn) if args.is_empty() => {
                conn.execute_batch(sql)?;
                Ok(conn.changes())
            }
            Conn::Sqlite(conn) => Ok(conn.prepare_cached(sql)?.execute(rusqlite::params_from_iter(args))? as u64),
            Conn::Pg(pg) if args.is_empty() => {
                let done = pg.client.simple_query(&pg_rewrite(sql))?;
                Ok(done
                    .iter()
                    .rev()
                    .find_map(|m| if let SimpleQueryMessage::CommandComplete(n) = m { Some(*n) } else { None })
                    .unwrap_or(0))
            }
            Conn::Pg(pg) => {
                let statement = pg.prepare(sql)?;
                Ok(pg.client.execute(&statement, &pg_args(args))?)
            }
        }
    }

    pub fn query(&mut self, sql: &str, args: &[Val]) -> Result<Vec<Row>> {
        self.reconnect()?;
        match &mut self.conn {
            Conn::Sqlite(conn) => {
                let mut statement = conn.prepare_cached(sql)?;
                let columns = statement.column_count();
                let mut rows = statement.query(rusqlite::params_from_iter(args))?;
                let mut out = Vec::new();
                while let Some(row) = rows.next()? {
                    let value = |i| {
                        Ok(match row.get_ref(i)? {
                            ValueRef::Null => Val::Null,
                            ValueRef::Integer(n) => Val::Int(n),
                            ValueRef::Real(n) => Val::Real(n),
                            ValueRef::Text(t) => Val::Text(String::from_utf8_lossy(t).into_owned()),
                            ValueRef::Blob(b) => Val::Blob(b.to_vec()),
                        })
                    };
                    out.push(Row((0..columns).map(value).collect::<Result<_>>()?));
                }
                Ok(out)
            }
            Conn::Pg(pg) => {
                let statement = pg.prepare(sql)?;
                let rows = pg.client.query(&statement, &pg_args(args))?;
                rows.iter().map(|row| Ok(Row((0..row.len()).map(|i| row.try_get(i)).collect::<std::result::Result<_, _>>()?))).collect()
            }
        }
    }

    /// The first row. `None` stands for `sql.ErrNoRows`.
    pub fn query_row(&mut self, sql: &str, args: &[Val]) -> Result<Option<Row>> {
        Ok(self.query(sql, args)?.into_iter().next())
    }

    /// Runs `work` in a transaction. An error rolls it back.
    pub fn tx<T>(&mut self, work: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        self.exec("BEGIN", &[])?;
        self.in_tx = true;
        let result = work(self).and_then(|value| self.exec("COMMIT", &[]).map(|_| value));
        if result.is_err() {
            let _ = self.exec("ROLLBACK", &[]);
        }
        self.in_tx = false;
        result
    }

    /// A query with the columns of `PRAGMA table_info` (cid, name, type, notnull, dflt_value, pk) for either engine.
    pub fn table_info(&self, table: &str) -> String {
        if !self.is_pg() {
            return format!("PRAGMA table_info({table})");
        }
        format!(
            "SELECT ordinal_position, column_name, data_type, CASE WHEN is_nullable = 'NO' THEN 1 ELSE 0 END, column_default, 0 \
             FROM information_schema.columns WHERE table_schema = current_schema() AND table_name = '{table}' ORDER BY ordinal_position"
        )
    }

    /// The server or the tunnel to it restarted: the next statement gets a new connection.
    fn reconnect(&mut self) -> Result<()> {
        if let Conn::Pg(pg) = &mut self.conn
            && !self.in_tx
            && pg.client.is_closed()
        {
            pg.client = pg.config.connect(NoTls).map_err(|e| DbError::from(e).at("connect to postgres"))?;
            pg.prepared.clear();
        }
        Ok(())
    }
}

fn pg_args(args: &[Val]) -> Vec<&(dyn ToSql + Sync)> {
    args.iter().map(|a| a as _).collect()
}

impl Pg {
    fn prepare(&mut self, sql: &str) -> Result<Statement> {
        if let Some(statement) = self.prepared.get(sql) {
            return Ok(statement.clone());
        }
        let statement = self.client.prepare(&pg_rewrite(sql))?;
        if self.prepared.len() >= MAX_PREPARED {
            self.prepared.clear();
        }
        self.prepared.insert(sql.to_owned(), statement.clone());
        Ok(statement)
    }
}

impl rusqlite::ToSql for Val {
    fn to_sql(&self, to: rusqlite::types::Assign<'_>) -> rusqlite::Result<()> {
        match self {
            Self::Null => to.assign_null(),
            Self::Int(n) => to.assign_int(*n),
            Self::Real(n) => to.assign_real(*n),
            Self::Text(s) => to.assign_transient_text(s),
            Self::Blob(b) => to.assign_transient_blob(b),
        }
    }
}

/// Only the owner can read the credentials in the file.
fn private_file(path: &Path) -> std::io::Result<()> {
    std::fs::OpenOptions::new().create(true).truncate(false).read(true).write(true).open(path)?;
    owner_only(path)
}

#[cfg(unix)]
pub fn owner_only(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
}

#[cfg(not(unix))]
pub fn owner_only(_: &Path) -> std::io::Result<()> {
    Ok(())
}

/// The DSN of libpq in the form the driver takes: a parameter it does not know (`search_path`) is a setting
/// of the session. The password comes from PGPASSWORD, not from the DSN, which shows in `ps`.
fn pg_config(dsn: &str) -> Result<postgres::Config> {
    const KNOWN: [&str; 12] = [
        "application_name",
        "sslmode",
        "connect_timeout",
        "keepalives",
        "keepalives_idle",
        "target_session_attrs",
        "channel_binding",
        "host",
        "port",
        "user",
        "dbname",
        "password",
    ];
    let broken = |e: &dyn fmt::Display| DbError::new(format!("parse postgres dsn: {e}"));
    let mut url = url::Url::parse(dsn).map_err(|e| broken(&e))?;
    let (known, session): (Vec<_>, Vec<_>) = url.query_pairs().into_owned().partition(|(k, _)| KNOWN.contains(&k.as_str()));
    url.set_query(None);
    if !known.is_empty() {
        url.query_pairs_mut().extend_pairs(known);
    }
    let mut config: postgres::Config = url.as_str().parse().map_err(|e: postgres::Error| broken(&intact_core::net::reason(&e)))?;
    if !session.is_empty() {
        let options: Vec<String> =
            session.iter().map(|(k, v)| if k == "options" { v.clone() } else { format!("-c {k}={}", v.replace(' ', "\\ ")) }).collect();
        config.options(&options.join(" "));
    }
    if let (None, Ok(password)) = (config.get_password(), std::env::var("PGPASSWORD")) {
        config.password(password);
    }
    if config.get_connect_timeout().is_none() {
        config.connect_timeout(Duration::from_secs(15));
    }
    Ok(config)
}

/// Turns a statement of the SQLite dialect into PostgreSQL. An INTEGER becomes a BIGINT: the columns hold
/// Unix milliseconds.
fn pg_rewrite(sql: &str) -> String {
    let sql = pg_placeholders(sql);
    let upper = sql.to_ascii_uppercase();
    let words: Vec<&str> = upper.split_whitespace().collect();
    if !words.windows(2).any(|w| matches!(w, ["CREATE" | "ALTER", "TABLE"])) {
        return sql;
    }
    let identity =
        replace_words(&sql, &["INTEGER", "PRIMARY", "KEY", "AUTOINCREMENT"], "BIGINT GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY");
    replace_words(&replace_words(&identity, &["INTEGER"], "BIGINT"), &["REAL"], "DOUBLE PRECISION")
}

/// Replaces each run of the words, whatever the case and the white space between them.
fn replace_words(sql: &str, words: &[&str], with: &str) -> String {
    let word_at = |i: usize| sql[i..].find(|c: char| !c.is_ascii_alphanumeric() && c != '_').map_or(sql.len(), |n| i + n);
    let mut out = String::with_capacity(sql.len());
    let mut i = 0;
    while i < sql.len() {
        let mut end = word_at(i);
        if end == i {
            let c = sql[i..].chars().next().expect("i is inside the text");
            out.push(c);
            i += c.len_utf8();
            continue;
        }
        let (mut at, mut matched) = (i, 0);
        for word in words {
            let stop = word_at(at);
            if !sql[at..stop].eq_ignore_ascii_case(word) {
                break;
            }
            matched += 1;
            end = if matched == words.len() { stop } else { end };
            at = stop + (sql[stop..].len() - sql[stop..].trim_start().len());
        }
        out.push_str(if matched == words.len() { with } else { &sql[i..end] });
        i = end;
    }
    out
}

/// Numbers each `?` that is outside a quoted literal or identifier.
fn pg_placeholders(sql: &str) -> String {
    let mut out = String::with_capacity(sql.len() + 8);
    let (mut n, mut quote) = (0, None);
    for c in sql.chars() {
        match (quote, c) {
            (Some(q), _) if c == q => quote = None,
            (None, '\'' | '"') => quote = Some(c),
            (None, '?') => {
                n += 1;
                out.push_str(&format!("${n}"));
                continue;
            }
            _ => {}
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_statement_is_rewritten_for_postgres() {
        assert_eq!(
            pg_rewrite("SELECT a FROM t WHERE b = ? AND c = '?' AND \"d?\" = ?"),
            "SELECT a FROM t WHERE b = $1 AND c = '?' AND \"d?\" = $2"
        );
        assert_eq!(
            pg_rewrite("create  table t (id integer primary key  autoincrement, at INTEGER, r REAL, integer_x TEXT)"),
            "create  table t (id BIGINT GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY, at BIGINT, r DOUBLE PRECISION, integer_x TEXT)"
        );
        assert_eq!(pg_rewrite("ALTER TABLE t ADD COLUMN x INTEGER PRIMARY KEY"), "ALTER TABLE t ADD COLUMN x BIGINT PRIMARY KEY");
        assert_eq!(pg_rewrite("SELECT CAST(a AS INTEGER) FROM t"), "SELECT CAST(a AS INTEGER) FROM t");
    }

    #[test]
    fn a_dsn_keeps_the_settings_of_the_session() {
        let config = pg_config("postgres://intact@127.0.0.1:5432/intact?sslmode=disable&search_path=t_1").unwrap();
        assert_eq!(
            (config.get_user(), config.get_dbname(), config.get_options()),
            (Some("intact"), Some("intact"), Some("-c search_path=t_1"))
        );
    }

    #[test]
    fn a_numeric_is_an_integer_when_it_has_no_fraction() {
        let raw = |words: &[i16]| words.iter().flat_map(|w| w.to_be_bytes()).collect::<Vec<u8>>();
        assert_eq!(numeric(&raw(&[2, 1, 0, 0, 12, 3456])).unwrap(), Val::Int(123_456));
        assert_eq!(numeric(&raw(&[1, 1, 0x4000, 0, 5])).unwrap(), Val::Int(-50_000));
        assert_eq!(numeric(&raw(&[0, 0, 0, 0])).unwrap(), Val::Int(0));
        assert_eq!(numeric(&raw(&[2, 0, 0, 1, 1, 5000])).unwrap(), Val::Real(1.5));
    }

    #[test]
    fn sqlite_keeps_values_and_rolls_back() {
        let mut db = Db::open(":memory:").unwrap();
        db.exec("CREATE TABLE t (id INTEGER PRIMARY KEY AUTOINCREMENT, a TEXT, b REAL, c INTEGER); CREATE TABLE u (x TEXT)", &[]).unwrap();
        assert_eq!(db.exec("INSERT INTO t (a, b, c) VALUES (?, ?, ?)", args!["x", 1.5, true]).unwrap(), 1);
        let failed: Result<()> = db.tx(|db| {
            db.exec("DELETE FROM t", &[])?;
            db.exec("INSERT INTO missing VALUES (?)", args![1]).map(|_| ())
        });
        assert!(failed.is_err());
        let row = db.query_row("SELECT id, a, b, c, NULL FROM t", &[]).unwrap().unwrap();
        assert_eq!((row.int(0), row.str(1), row.real(2), row.bool(3), row.opt_str(4)), (1, "x".into(), 1.5, true, None));
        assert!(db.exec("ALTER TABLE t ADD COLUMN a TEXT", &[]).unwrap_err().is_duplicate_column());
    }
}
