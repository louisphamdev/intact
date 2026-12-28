//! The daily cleanup of the contract tables: five steps, each in a transaction of its own.

use std::collections::{HashMap, HashSet};

use jiff::Timestamp;

use crate::args;
use crate::db::{Db, DbError, Result};

/// Runs a step in a transaction. A step goes on after some errors; it adds those to `errors` itself.
fn step(db: &mut Db, number: u32, errors: &mut Vec<String>, work: impl FnOnce(&mut Db, &mut Vec<String>) -> Result<()>) {
    let mut ran = false;
    let mut failed = false;
    let result = db.tx(|db| {
        ran = true;
        work(db, errors).inspect_err(|_| failed = true)
    });
    if let Err(e) = result {
        let what = match (ran, failed) {
            (false, _) => "begin",
            (true, true) => "exec",
            (true, false) => "commit",
        };
        errors.push(format!("prune step {number} {what}: {e}"));
    }
}

/// Deletes the untrusted and the old shapes, and keeps 200 trusted traces for each subject and direction.
fn prune_shapes(db: &mut Db, errors: &mut Vec<String>, exempt: &HashSet<String>, day_ago: i64, month_ago: i64) {
    let mut report = |what: String, e: DbError| errors.push(format!("prune step 1 {what}: {e}"));

    let sql = "DELETE FROM contract_shapes WHERE trace_id IN (
			SELECT id FROM contract_traces WHERE trusted = 0 AND created < ?
		)";
    if let Err(e) = db.exec(sql, args![day_ago]) {
        report("untrusted".into(), e);
    }

    match db.query("SELECT DISTINCT trace_id FROM contract_shapes WHERE created_at < ?", args![month_ago]) {
        Err(e) => report("query 30d shapes".into(), e),
        Ok(rows) => {
            for trace in rows.iter().map(|row| row.str(0)).filter(|t| !exempt.contains(t)) {
                if let Err(e) = db.exec("DELETE FROM contract_shapes WHERE trace_id = ?", args![&trace]) {
                    report(format!("delete 30d trace {trace}"), e);
                }
            }
        }
    }

    // The subject is the model, or the tool of a golden trace.
    let sql = "SELECT DISTINCT COALESCE(NULLIF(t.model, ''), t.tool) as subject, s.direction
			FROM contract_shapes s
			JOIN contract_traces t ON s.trace_id = t.id
			WHERE t.trusted = 1 AND COALESCE(NULLIF(t.model, ''), t.tool) != ''";
    let subjects = match db.query(sql, &[]) {
        Err(e) => return report("query subjects".into(), e),
        Ok(rows) => rows,
    };
    for row in subjects {
        let (subject, direction) = (row.str(0), row.str(1));
        let sql = "SELECT count(*) FROM contract_shapes s
					JOIN contract_traces t ON s.trace_id = t.id
					WHERE COALESCE(NULLIF(t.model, ''), t.tool) = ? AND s.direction = ? AND t.trusted = 1";
        let count = db.query_row(sql, args![&subject, &direction]).ok().flatten().map_or(0, |row| row.int(0));
        if count <= 200 {
            continue;
        }
        let sql = "SELECT s.trace_id, count(*) as num_shapes FROM contract_shapes s
						JOIN contract_traces t ON s.trace_id = t.id
						WHERE COALESCE(NULLIF(t.model, ''), t.tool) = ? AND s.direction = ? AND t.trusted = 1
						GROUP BY s.trace_id
						ORDER BY min(s.created_at) ASC";
        let traces = match db.query(sql, args![&subject, &direction]) {
            Err(e) => {
                report(format!("excess query for {subject}"), e);
                continue;
            }
            Ok(rows) => rows,
        };
        let mut deleted = 0;
        let mut doomed = Vec::new();
        for row in traces {
            let trace = row.str(0);
            if !exempt.contains(&trace) {
                doomed.push(trace);
                deleted += row.int(1);
                if deleted >= count - 200 {
                    break;
                }
            }
        }
        for trace in doomed {
            if let Err(e) = db.exec("DELETE FROM contract_shapes WHERE trace_id = ? AND direction = ?", args![&trace, &direction]) {
                report(format!("delete shapes {trace}"), e);
            }
        }
    }
}

impl Db {
    /// The daily cleanup. The errors of the steps come back together, and one failed step does not stop the rest.
    pub fn prune_contracts(&mut self, now: Timestamp, current_reducer_version: i64) -> Result<()> {
        let now_ms = now.as_millisecond();
        let days_ago = |days: i64| now_ms.saturating_sub(days * 86_400_000);
        let mut errors = Vec::new();

        // The shapes of the traces that open findings point to stay, at most 20 for each model.
        let mut exempt = HashSet::new();
        let sql = "SELECT model, exempt_trace FROM contract_findings
		WHERE status = 'open' AND exempt_trace != '' ORDER BY model, updated_at DESC";
        let mut counts = HashMap::new();
        for row in self.query(sql, &[]).unwrap_or_default() {
            let count = counts.entry(row.str(0)).or_insert(0);
            if *count < 20 {
                exempt.insert(row.str(1));
                *count += 1;
            }
        }

        step(self, 1, &mut errors, |db, errors| {
            prune_shapes(db, errors, &exempt, days_ago(1), days_ago(30));
            Ok(())
        });

        step(self, 2, &mut errors, |db, _| {
            let sql = "DELETE FROM contract_traces
			WHERE status IN ('expired', 'lost', 'failed', 'aborted', 'dropped', 'revoked', 'done')
			AND created < ?
			AND id NOT IN (SELECT trace_id FROM contract_shapes)";
            db.exec(sql, args![days_ago(30)]).map(drop)
        });

        // The last 50 history rows of each finding stay.
        step(self, 3, &mut errors, |db, _| {
            let sql = "DELETE FROM contract_finding_history WHERE id NOT IN (
			SELECT id FROM (
				SELECT id, ROW_NUMBER() OVER (PARTITION BY finding_id ORDER BY at DESC) as rn
				FROM contract_finding_history
			) WHERE rn <= 50
		)";
            db.exec(sql, &[]).map(drop)
        });

        // An open finding with no new trace in 90 days expires.
        step(self, 4, &mut errors, |db, _| {
            let sql = "SELECT id FROM contract_findings WHERE status = 'open' AND updated_at < ?";
            for row in db.query(sql, args![days_ago(90)])? {
                let id = row.str(0);
                let sql = "UPDATE contract_findings SET status = 'expired', updated_at = ?
					WHERE id = ? AND status = 'open'";
                if db.exec(sql, args![now_ms, &id])? > 0 {
                    let sql = "INSERT INTO contract_finding_history (finding_id, at, who, old_status, new_status, note)
						VALUES (?, ?, 'system', 'open', 'expired', 'expired by retention policy')";
                    db.exec(sql, args![&id, now_ms])?;
                }
            }
            Ok(())
        });

        step(self, 5, &mut errors, |db, _| {
            db.exec("DELETE FROM contract_learned WHERE reducer_version != ?", args![current_reducer_version]).map(drop)
        });

        if errors.is_empty() { Ok(()) } else { Err(DbError::new(errors.join("\n"))) }
    }
}
