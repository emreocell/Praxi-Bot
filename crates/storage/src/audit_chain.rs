//! Tamper evidence for `audit_log`.
//!
//! The table is append-only through schema triggers, but whoever can write the
//! database file can drop those triggers, edit or delete rows, and put the
//! triggers back. Every row therefore carries a SHA-256 over its content and the
//! hash of the row before it (`prev_hash`), and `audit_head` stores the newest
//! hash. [`verify`] walks the chain and reports edited rows, broken links, rows
//! without a hash, and a removed tail.
//!
//! The chain is not keyed: it catches clumsy and partial tampering, not someone
//! who rewrites the whole log and the head consistently. It travels with the
//! database in a backup, so a restored log still verifies.

use rusqlite::{Connection, OptionalExtension, params};
use serde_json::json;
use sha2::{Digest, Sha256};

use crate::error::Result;

/// `prev_hash` of the first chained row.
pub const GENESIS: &str = "0000000000000000000000000000000000000000000000000000000000000000";
/// Most edited-row ids a report lists.
const MAX_LISTED: usize = 20;

/// The two append-only triggers, as the migration creates them (whitespace is
/// compared collapsed).
const TRIGGERS: [(&str, &str); 2] = [
    (
        "audit_log_no_update",
        "CREATE TRIGGER audit_log_no_update BEFORE UPDATE ON audit_log BEGIN SELECT RAISE(ABORT, 'audit_log is append-only'); END;",
    ),
    (
        "audit_log_no_delete",
        "CREATE TRIGGER audit_log_no_delete BEFORE DELETE ON audit_log BEGIN SELECT RAISE(ABORT, 'audit_log is append-only'); END;",
    ),
];

/// SQLite keeps a trigger's text without its closing `;`; compare without it.
fn collapse(sql: &str) -> String {
    sql.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .trim_end_matches(';')
        .to_owned()
}

/// The fields one audit row's hash covers.
struct Fields<'a> {
    id: i64,
    user_id: &'a str,
    run_id: Option<&'a str>,
    actor: &'a str,
    action: &'a str,
    detail_json: &'a str,
    ts_ms: i64,
}

fn row_hash(prev: &str, f: &Fields<'_>) -> String {
    // A JSON array is an unambiguous encoding: no field can bleed into the next.
    let canonical = json!([
        "praxi-audit-v1",
        prev,
        f.id,
        f.user_id,
        f.run_id,
        f.actor,
        f.action,
        f.detail_json,
        f.ts_ms
    ])
    .to_string();
    format!("{:x}", Sha256::digest(canonical.as_bytes()))
}

/// The highest id ever issued: `AUTOINCREMENT` never reuses one, so this stays
/// above the newest row after rows were removed from the end.
fn issued(conn: &Connection) -> rusqlite::Result<i64> {
    let seq: i64 = conn
        .query_row(
            "SELECT seq FROM sqlite_sequence WHERE name = 'audit_log'",
            [],
            |r| r.get(0),
        )
        .optional()?
        .unwrap_or(0);
    let max: i64 = conn.query_row("SELECT COALESCE(MAX(id), 0) FROM audit_log", [], |r| {
        r.get(0)
    })?;
    Ok(seq.max(max))
}

/// Append one chained audit row; returns its id. Every writer of `audit_log`
/// goes through here (inside the caller's transaction when it has one).
pub(crate) fn insert(
    conn: &Connection,
    user_id: &str,
    run_id: Option<&str>,
    actor: &str,
    action: &str,
    detail_json: &str,
    ts_ms: i64,
) -> Result<i64> {
    conn.execute_batch("SAVEPOINT audit_append")?;
    let appended = (|| -> rusqlite::Result<i64> {
        let head: Option<(String, i64)> = conn
            .query_row(
                "SELECT last_hash, chain_start_id FROM audit_head WHERE id = 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let id = issued(conn)? + 1;
        // The head, not the newest row: a tail removed behind the triggers must
        // stay visible as a broken link after the next write.
        let (prev, start) = match head {
            Some(head) => head,
            None => (
                conn.query_row(
                    "SELECT hash FROM audit_log WHERE hash IS NOT NULL ORDER BY id DESC LIMIT 1",
                    [],
                    |r| r.get(0),
                )
                .optional()?
                .unwrap_or_else(|| GENESIS.to_owned()),
                id,
            ),
        };
        let hash = row_hash(
            &prev,
            &Fields {
                id,
                user_id,
                run_id,
                actor,
                action,
                detail_json,
                ts_ms,
            },
        );
        conn.execute(
            "INSERT INTO audit_log (id, user_id, run_id, actor, action, detail_json, ts_ms, prev_hash, hash) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                id,
                user_id,
                run_id,
                actor,
                action,
                detail_json,
                ts_ms,
                prev,
                hash
            ],
        )?;
        conn.execute(
            "INSERT INTO audit_head (id, last_id, last_hash, chain_start_id) VALUES (1, ?1, ?2, ?3) \
             ON CONFLICT(id) DO UPDATE SET last_id = excluded.last_id, last_hash = excluded.last_hash",
            params![id, hash, start],
        )?;
        Ok(id)
    })();
    match appended {
        Ok(id) => {
            conn.execute_batch("RELEASE audit_append")?;
            Ok(id)
        }
        Err(error) => {
            let _ = conn.execute_batch("ROLLBACK TO audit_append; RELEASE audit_append");
            Err(error.into())
        }
    }
}

fn trigger_is_original(conn: &Connection, name: &str, canonical: &str) -> Result<bool> {
    let stored: Option<String> = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type = 'trigger' AND name = ?1 AND tbl_name = 'audit_log'",
            [name],
            |r| r.get(0),
        )
        .optional()?;
    Ok(stored.is_some_and(|sql| collapse(&sql) == collapse(canonical)))
}

/// Recreate an append-only trigger that is missing or whose body was changed.
/// Returns the names it had to put back (empty when nothing was wrong).
pub(crate) fn ensure_triggers(conn: &Connection) -> Result<Vec<&'static str>> {
    let mut repaired = Vec::new();
    for (name, canonical) in TRIGGERS {
        if trigger_is_original(conn, name, canonical)? {
            continue;
        }
        conn.execute_batch(&format!("DROP TRIGGER IF EXISTS {name}; {canonical}"))?;
        repaired.push(name);
    }
    Ok(repaired)
}

/// What [`verify`] found. Counts only; the daemon words them for the owner.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AuditVerification {
    /// Rows stored.
    pub entries: i64,
    /// First row id present.
    pub first_id: Option<i64>,
    /// Last row id present.
    pub last_id: Option<i64>,
    /// Ids that were issued but are not there (inside the log or at its end).
    pub missing: i64,
    /// Both append-only triggers exist with their original body.
    pub append_only_rules: bool,
    /// Rows that carry a hash.
    pub chained: i64,
    /// Rows written before the hash chain existed (not protected by it).
    pub legacy: i64,
    /// Ids of rows whose content no longer matches their hash (first few).
    pub edited_ids: Vec<i64>,
    /// How many rows that is in all.
    pub edited: i64,
    /// Rows whose `prev_hash` is not the hash of the chained row before them.
    pub broken_links: i64,
    /// Rows without a hash inside the chained part of the log.
    pub unchained: i64,
    /// The stored head is present and is the newest row, and no id was
    /// issued after the newest row.
    pub tail_intact: bool,
}

impl AuditVerification {
    /// The hash chain is whole: nothing edited, unlinked or unhashed, and the
    /// tail is where the head says it is.
    #[must_use]
    pub fn chain_intact(&self) -> bool {
        self.edited == 0 && self.broken_links == 0 && self.unchained == 0 && self.tail_intact
    }
}

struct Row {
    id: i64,
    user_id: String,
    run_id: Option<String>,
    actor: String,
    action: String,
    detail_json: String,
    ts_ms: i64,
    prev_hash: Option<String>,
    hash: Option<String>,
}

/// Walk the whole log once.
pub(crate) fn verify(conn: &Connection) -> Result<AuditVerification> {
    let mut report = AuditVerification {
        append_only_rules: true,
        ..AuditVerification::default()
    };
    for (name, canonical) in TRIGGERS {
        report.append_only_rules &= trigger_is_original(conn, name, canonical)?;
    }
    // A dropped head table is a finding, not an error.
    let head: Option<(i64, String, i64)> = conn
        .query_row(
            "SELECT last_id, last_hash, chain_start_id FROM audit_head WHERE id = 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()
        .unwrap_or(None);
    let issued = issued(conn)?;
    let mut stmt = conn.prepare(
        "SELECT id, user_id, run_id, actor, action, detail_json, ts_ms, prev_hash, hash FROM audit_log ORDER BY id",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok(Row {
            id: r.get(0)?,
            user_id: r.get(1)?,
            run_id: r.get(2)?,
            actor: r.get(3)?,
            action: r.get(4)?,
            detail_json: r.get(5)?,
            ts_ms: r.get(6)?,
            prev_hash: r.get(7)?,
            hash: r.get(8)?,
        })
    })?;
    let start = head.as_ref().map(|(_, _, start)| *start);
    let mut previous: Option<String> = None;
    let mut newest: Option<(i64, Option<String>)> = None;
    for row in rows {
        let row = row?;
        report.entries += 1;
        report.first_id.get_or_insert(row.id);
        report.last_id = Some(row.id);
        newest = Some((row.id, row.hash.clone()));
        let Some(hash) = row.hash.as_deref() else {
            // Before the chain began a missing hash is normal; after, it is a row
            // somebody added behind the daemon's back.
            if previous.is_some() || start.is_some_and(|start| row.id >= start) {
                report.unchained += 1;
            } else {
                report.legacy += 1;
            }
            continue;
        };
        report.chained += 1;
        let claimed_prev = row.prev_hash.as_deref().unwrap_or_default();
        let content = row_hash(
            claimed_prev,
            &Fields {
                id: row.id,
                user_id: &row.user_id,
                run_id: row.run_id.as_deref(),
                actor: &row.actor,
                action: &row.action,
                detail_json: &row.detail_json,
                ts_ms: row.ts_ms,
            },
        );
        if content != hash {
            report.edited += 1;
            if report.edited_ids.len() < MAX_LISTED {
                report.edited_ids.push(row.id);
            }
        }
        if claimed_prev != previous.as_deref().unwrap_or(GENESIS) {
            report.broken_links += 1;
        }
        previous = Some(hash.to_owned());
    }
    report.missing = match report.first_id {
        Some(first) => (issued - first + 1 - report.entries).max(0),
        None => issued,
    };
    report.tail_intact = match (&head, &newest) {
        (Some((id, hash, _)), Some((last, last_hash))) => {
            id == last && last_hash.as_deref() == Some(hash.as_str()) && issued == *last
        }
        (Some(_), None) => false,
        // No head: fine only while no row was ever chained and nothing was removed.
        (None, _) => report.chained == 0 && report.missing == 0,
    };
    Ok(report)
}

#[cfg(test)]
#[path = "audit_chain_tests.rs"]
mod tests;
