//! `intact migrate-db`: copies every table of a SQLite database into a PostgreSQL one.

use crate::db::{self, Db, Val};

const USAGE: &str = "usage: intact migrate-db -from <sqlite file> -to postgres://user@host:5432/db";

/// Both sides are opened as a store first, so they carry the same schema. The target may hold only what
/// that writes, unless `force`; it is emptied and filled in one transaction, and the row counts of every
/// table must match before the call reports success. The report goes to the standard output.
pub fn migrate_db(from: &str, to: &str, force: bool) -> Result<(), String> {
    if from.is_empty() || db::is_postgres_dsn(from) || !db::is_postgres_dsn(to) {
        return Err(USAGE.into());
    }
    let mut src = Db::open_store(from).map_err(|e| format!("open source: {e}"))?;
    let mut dst = Db::open_store(to).map_err(|e| format!("open target: {e}"))?;

    let sql = "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name";
    let tables = names(&mut src, sql).map_err(|e| format!("list source tables: {e}"))?;
    if !force {
        for table in ["connections", "api_keys", "usage_daily"] {
            let n = count(&mut dst, table).map_err(|e| format!("check target {table}: {e}"))?;
            if n > 0 {
                return Err(format!("target table {table} already has {n} rows; use -force to replace it"));
            }
        }
    }
    let mut failed = None;
    let copied = dst.tx(|dst| {
        copy_tables(&mut src, dst, &tables, force).map_err(|message| {
            failed = Some(message.clone());
            db::DbError::new(message)
        })
    });
    match copied {
        Ok(copied) => println!("migrate-db complete: {copied} tables"),
        Err(e) => return Err(failed.unwrap_or_else(|| format!("commit: {e}"))),
    }
    Ok(())
}

fn copy_tables(src: &mut Db, dst: &mut Db, tables: &[String], force: bool) -> Result<usize, String> {
    let mut copied = Vec::new();
    for t in tables {
        let present = dst.query_row("SELECT to_regclass(?) IS NOT NULL", &[t.into()]).map_err(|e| format!("look up target {t}: {e}"))?;
        // A table that an older version made and the current schema no longer has.
        if !present.is_some_and(|row| row.bool(0)) {
            let n = count(src, t).map_err(|e| e.to_string())?;
            if n > 0 && !force {
                return Err(format!("source table {t} has {n} rows and no target table; use -force to leave it behind"));
            }
            println!("{t:<28} skipped: not in the current schema ({n} rows)");
            continue;
        }
        let columns =
            names(src, &format!("SELECT name FROM pragma_table_info('{t}') ORDER BY cid")).map_err(|e| format!("columns of {t}: {e}"))?;
        dst.exec(&format!("DELETE FROM {t}"), &[]).map_err(|e| format!("empty target {t} (missing in PostgreSQL schema?): {e}"))?;
        copied.push((t, copy_table(src, dst, t, &columns)?));
        if columns.iter().any(|c| c == "id") {
            let sql = format!("SELECT pg_get_serial_sequence('{t}', 'id') IS NOT NULL");
            let identity = dst.query_row(&sql, &[]).map_err(|e| format!("identity of {t}: {e}"))?;
            if identity.is_some_and(|row| row.bool(0)) {
                let sql = format!("SELECT setval(pg_get_serial_sequence('{t}', 'id'), COALESCE(MAX(id), 0) + 1, false) FROM {t}");
                dst.query(&sql, &[]).map_err(|e| format!("reset id sequence of {t}: {e}"))?;
            }
        }
    }
    for (t, copied) in &copied {
        let n = count(dst, t).map_err(|e| e.to_string())?;
        if n != *copied {
            return Err(format!("table {t}: copied {copied} rows, target counts {n}"));
        }
        println!("{t:<28} {n:>8} rows");
    }
    Ok(copied.len())
}

fn copy_table(src: &mut Db, dst: &mut Db, table: &str, columns: &[String]) -> Result<i64, String> {
    let list = columns.join(", ");
    let rows = src.query(&format!("SELECT {list} FROM {table}"), &[]).map_err(|e| format!("read {table}: {e}"))?;
    let insert = format!("INSERT INTO {table} ({list}) VALUES ({})", vec!["?"; columns.len()].join(", "));
    let mut n = 0;
    for mut row in rows {
        for value in &mut row.0 {
            // The Go build copies every blob as text.
            if let Val::Blob(b) = value {
                *value = Val::Text(String::from_utf8_lossy(b).into_owned());
            }
        }
        dst.exec(&insert, &row.0).map_err(|e| format!("insert into {table}, row {}: {e}", n + 1))?;
        n += 1;
    }
    Ok(n)
}

fn names(db: &mut Db, sql: &str) -> db::Result<Vec<String>> {
    Ok(db.query(sql, &[])?.iter().map(|row| row.str(0)).collect())
}

fn count(db: &mut Db, table: &str) -> db::Result<i64> {
    Ok(db.query_row(&format!("SELECT COUNT(*) FROM {table}"), &[])?.map_or(0, |row| row.int(0)))
}
