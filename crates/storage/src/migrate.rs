//! Forward-only versioned migration runner with embedded SQL.

use std::sync::atomic::{AtomicU64, Ordering};

use rusqlite::Connection;

use crate::error::{Result, StorageError};

/// Counts the work a schema upgrade has done so far (a tick every few ten thousand SQLite
/// instructions and one per applied migration). It only ever grows: a caller that wants to know
/// whether a long upgrade is still going compares two readings.
static PROGRESS: AtomicU64 = AtomicU64::new(0);

/// SQLite instructions between two ticks of [`progress`]: a few milliseconds of work.
const TICK_EVERY_OPS: i32 = 50_000;

/// How much work opening the database has done so far (see [`PROGRESS`]). Unchanged between two
/// readings means the upgrade is not advancing, a single long statement included.
#[must_use]
pub fn progress() -> u64 {
    PROGRESS.load(Ordering::Relaxed)
}

/// Run `work` on `conn` (a backup copy, the migrations) with the progress counter ticking.
pub(crate) fn with_progress<T>(
    conn: &mut Connection,
    work: impl FnOnce(&mut Connection) -> T,
) -> T {
    // (A connection that refuses the handler only loses the progress signal.)
    let _ = conn.progress_handler(
        TICK_EVERY_OPS,
        Some(|| {
            PROGRESS.fetch_add(1, Ordering::Relaxed);
            false
        }),
    );
    let out = work(conn);
    let _ = conn.progress_handler(0, None::<fn() -> bool>);
    out
}

/// Embedded migrations, ordered by their explicit numeric prefix.
/// 0007 is message exposure (PR #89); 0008..0012 are reserved by other open drafts.
/// The ledger allows those migrations to be integrated later without being
/// skipped just because this build has already applied 0013.
const MIGRATIONS: &[(&str, &str)] = &[
    ("0001_init", include_str!("../migrations/0001_init.sql")),
    (
        "0002_event_index",
        include_str!("../migrations/0002_event_index.sql"),
    ),
    (
        "0003_subagents",
        include_str!("../migrations/0003_subagents.sql"),
    ),
    (
        "0004_computer_target",
        include_str!("../migrations/0004_computer_target.sql"),
    ),
    (
        "0005_computer_identity",
        include_str!("../migrations/0005_computer_identity.sql"),
    ),
    (
        "0006_bot_skill_assignment",
        include_str!("../migrations/0006_bot_skill_assignment.sql"),
    ),
    (
        "0007_message_exposure",
        include_str!("../migrations/0007_message_exposure.sql"),
    ),
    (
        "0013_bot_version",
        include_str!("../migrations/0013_bot_version.sql"),
    ),
    (
        "0014_file_provenance",
        include_str!("../migrations/0014_file_provenance.sql"),
    ),
    (
        "0015_message_source",
        include_str!("../migrations/0015_message_source.sql"),
    ),
    (
        "0016_trusted_folders",
        include_str!("../migrations/0016_trusted_folders.sql"),
    ),
    (
        "0017_chat_flags",
        include_str!("../migrations/0017_chat_flags.sql"),
    ),
    (
        "0018_message_superseded",
        include_str!("../migrations/0018_message_superseded.sql"),
    ),
    (
        "0019_chat_search",
        include_str!("../migrations/0019_chat_search.sql"),
    ),
    (
        "0020_bot_spend_limits",
        include_str!("../migrations/0020_bot_spend_limits.sql"),
    ),
    (
        "0021_incoming_webhooks",
        include_str!("../migrations/0021_incoming_webhooks.sql"),
    ),
    (
        "0022_incoming_webhook_seen",
        include_str!("../migrations/0022_incoming_webhook_seen.sql"),
    ),
    (
        "0023_bot_workspaces",
        include_str!("../migrations/0023_bot_workspaces.sql"),
    ),
    (
        "0024_chat_summaries",
        include_str!("../migrations/0024_chat_summaries.sql"),
    ),
    (
        "0025_bot_delete_cleanup",
        include_str!("../migrations/0025_bot_delete_cleanup.sql"),
    ),
    (
        "0026_hot_path_indexes",
        include_str!("../migrations/0026_hot_path_indexes.sql"),
    ),
    (
        "0027_audit_run_action",
        include_str!("../migrations/0027_audit_run_action.sql"),
    ),
];

/// Highest schema version this build supports.
///
/// # Panics
/// Panics if the embedded migration list is empty or its last numeric prefix is invalid.
#[must_use]
pub fn latest_version() -> u32 {
    migration_version(MIGRATIONS.last().expect("migrations exist").0)
}

/// Current schema version of the database (0 for an empty DB).
///
/// # Errors
/// Returns an error on SQLite failure.
pub fn current_version(conn: &Connection) -> Result<u32> {
    Ok(conn.query_row("PRAGMA user_version", [], |r| r.get(0))?)
}

/// Apply all pending migrations, each in its own transaction.  Returns the
/// number applied.
///
/// # Errors
/// Fails on SQL errors or if the DB is newer than this build.
pub fn migrate(conn: &mut Connection) -> Result<u32> {
    with_progress(conn, |conn| migrate_list(conn, MIGRATIONS))
}

fn migration_version(name: &str) -> u32 {
    name.split('_')
        .next()
        .expect("migration prefix")
        .parse()
        .expect("numeric migration prefix")
}

fn migrate_list(conn: &mut Connection, migrations: &[(&str, &str)]) -> Result<u32> {
    let current = current_version(conn)?;
    let latest = migration_version(migrations.last().expect("migrations exist").0);
    if current > latest {
        return Err(StorageError::SchemaTooNew {
            found: current,
            supported: latest,
        });
    }
    // Bootstrap once from legacy contiguous user_version. After this, record
    // actual applied IDs, never fill holes using the high-water mark.
    {
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let has_ledger: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='storage_migrations')",
            [], |r| r.get(0),
        )?;
        if !has_ledger {
            let legacy = current_version(&tx)?;
            if legacy >= 13 {
                return Err(StorageError::Conflict(
                    "sparse schema is missing its migration ledger".into(),
                ));
            }
            tx.execute_batch("CREATE TABLE storage_migrations (version INTEGER PRIMARY KEY)")?;
            for version in 1..=legacy {
                tx.execute(
                    "INSERT INTO storage_migrations (version) VALUES (?1)",
                    [version],
                )?;
            }
        }
        tx.commit()?;
    }
    let mut applied = 0;
    for (name, sql) in migrations {
        let version = migration_version(name);
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let exists: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM storage_migrations WHERE version=?1)",
            [version],
            |r| r.get(0),
        )?;
        if exists {
            continue;
        }
        tx.execute_batch(sql)?;
        tx.execute(
            "INSERT INTO storage_migrations (version) VALUES (?1)",
            [version],
        )?;
        tx.pragma_update(None, "user_version", current_version(&tx)?.max(version))?;
        tx.commit()?;
        PROGRESS.fetch_add(1, Ordering::Relaxed);
        applied += 1;
    }
    Ok(applied)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Other tests tick the same counter, so only growth can be asserted.
    fn ticks_during(conn: &mut Connection, work: impl FnOnce(&mut Connection)) -> u64 {
        let before = progress();
        with_progress(conn, work);
        progress() - before
    }

    #[test]
    fn one_long_statement_keeps_the_progress_counter_moving() {
        // A migration is one `execute_batch`: the counter must tick inside it, or a slow
        // migration would look like a stalled start.
        let mut conn = Connection::open_in_memory().unwrap();
        let ticks = ticks_during(&mut conn, |conn| {
            conn.execute_batch(
                "CREATE TABLE big (n INTEGER PRIMARY KEY, v TEXT);
                 WITH RECURSIVE c(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM c WHERE n < 300000)
                 INSERT INTO big SELECT n, hex(randomblob(8)) FROM c;
                 CREATE INDEX big_v ON big (v);",
            )
            .unwrap();
        });
        assert!(ticks >= 10, "{ticks} ticks");
    }

    #[test]
    fn the_pre_upgrade_copy_ticks_the_counter_too() {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = Connection::open(dir.path().join("bot.db")).unwrap();
        conn.execute_batch(
            "CREATE TABLE big (n INTEGER PRIMARY KEY, v TEXT);
             WITH RECURSIVE c(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM c WHERE n < 200000)
             INSERT INTO big SELECT n, hex(randomblob(16)) FROM c;",
        )
        .unwrap();
        let copy = dir.path().join("copy.db");
        let ticks = ticks_during(&mut conn, |conn| {
            conn.execute("VACUUM INTO ?1", [copy.to_string_lossy().as_ref()])
                .unwrap();
        });
        assert!(ticks >= 1, "{ticks} ticks");
    }

    #[test]
    fn every_applied_migration_counts_as_progress() {
        let mut conn = Connection::open_in_memory().unwrap();
        let before = progress();
        let applied = migrate(&mut conn).unwrap();
        assert!(progress() - before >= u64::from(applied));
    }

    fn tables(conn: &Connection) -> Vec<String> {
        let mut st = conn
            .prepare("SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%' ORDER BY name")
            .unwrap();
        st.query_map([], |r| r.get(0))
            .unwrap()
            .map(std::result::Result::unwrap)
            .collect()
    }

    #[test]
    fn migrates_empty_db_and_is_idempotent() {
        let mut conn = Connection::open_in_memory().unwrap();
        assert_eq!(current_version(&conn).unwrap(), 0);
        assert_eq!(latest_version(), 27);
        assert_eq!(migrate(&mut conn).unwrap(), 22);
        assert_eq!(current_version(&conn).unwrap(), 27);
        assert_eq!(migrate(&mut conn).unwrap(), 0);
        assert_eq!(
            tables(&conn),
            [
                "approvals",
                "audit_log",
                "bot_delete_cleanup",
                "bot_skill_assignment",
                "bot_skill_assignment_state",
                "bot_spend_limits",
                "bot_workspaces",
                "bots",
                "chat_messages_fts",
                "chat_messages_fts_config",
                "chat_messages_fts_content",
                "chat_messages_fts_data",
                "chat_messages_fts_docsize",
                "chat_messages_fts_idx",
                "chat_summaries",
                "chats",
                "event_index",
                "file_provenance",
                "incoming_webhook_seen",
                "incoming_webhooks",
                "messages",
                "run_steps",
                "runs",
                "storage_migrations",
                "trusted_folders",
                "users",
                "workspace_settings"
            ]
        );
    }

    #[test]
    fn pre_058_paused_run_survives_upgrade_with_null_target_and_pause_clock() {
        let mut conn = Connection::open_in_memory().unwrap();
        for (_, sql) in &MIGRATIONS[..3] {
            conn.execute_batch(sql).unwrap();
        }
        conn.execute_batch(
            "PRAGMA user_version = 3;
            INSERT INTO users (id,name,created_at_ms) VALUES ('user','u',100);
            INSERT INTO bots (id,user_id,name,created_at_ms) VALUES ('bot','user','b',100);
            INSERT INTO runs (id,user_id,bot_id,kind,state,created_at_ms,updated_at_ms)
            VALUES ('run','user','bot','turn','paused',100,200);",
        )
        .unwrap();
        migrate(&mut conn).unwrap();
        let row: (String, Option<String>, Option<String>, i64) = conn
            .query_row(
                "SELECT state,computer_target,computer_node,paused_at_ms FROM runs WHERE id='run'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert_eq!(row, ("paused".into(), None, None, 200));
    }

    #[test]
    fn fresh_database_ends_at_latest_version() {
        let mut conn = Connection::open_in_memory().unwrap();
        migrate(&mut conn).unwrap();
        assert_eq!(latest_version(), 27);
        assert_eq!(current_version(&conn).unwrap(), 27);
        assert_eq!(MIGRATIONS[5].0, "0006_bot_skill_assignment");
        assert_eq!(MIGRATIONS[6].0, "0007_message_exposure");
        assert_eq!(MIGRATIONS[7].0, "0013_bot_version");
        let cols: Vec<String> = conn
            .prepare("SELECT name FROM pragma_table_info('messages')")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(std::result::Result::unwrap)
            .collect();
        for c in ["exposure_untrusted", "exposure_private", "exposure_sources"] {
            assert!(cols.iter().any(|x| x == c), "missing column {c}");
        }
    }

    #[test]
    fn main_v5_upgrades_by_the_skill_assignment_exposure_and_bot_version_migrations() {
        let mut conn = Connection::open_in_memory().unwrap();
        for (_, sql) in &MIGRATIONS[..5] {
            conn.execute_batch(sql).unwrap();
        }
        conn.execute_batch("PRAGMA user_version = 5;
            INSERT INTO users (id,name,created_at_ms) VALUES ('user','u',100);
            INSERT INTO bots (id,user_id,name,created_at_ms) VALUES ('bot','user','b',100);
            INSERT INTO runs (id,user_id,bot_id,kind,state,created_at_ms,updated_at_ms,computer_target,computer_node)
            VALUES ('run','user','bot','turn','paused',100,200,'pc','pc-A');").unwrap();
        assert!(
            !tables(&conn)
                .iter()
                .any(|t| t.starts_with("bot_skill_assignment"))
        );
        assert_eq!(migrate(&mut conn).unwrap(), 17);
        assert_eq!(current_version(&conn).unwrap(), 27);
        // An existing bot starts at version 1.
        let v: i64 = conn
            .query_row("SELECT version FROM bots WHERE id='bot'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(v, 1);
        assert_eq!(migrate(&mut conn).unwrap(), 0);
        for table in ["bot_skill_assignment", "bot_skill_assignment_state"] {
            assert!(tables(&conn).contains(&table.to_owned()));
        }
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM bot_skill_assignment", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(count, 0); // Existing bots retain the all-skills default.
        let target: (String, String) = conn
            .query_row(
                "SELECT computer_target,computer_node FROM runs WHERE id='run'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(target, ("pc".into(), "pc-A".into()));
        let generation: i64 = conn
            .query_row(
                "SELECT generation FROM bot_skill_assignment_state WHERE id=1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(generation, 1);
        let triggers: i64 = conn.query_row("SELECT COUNT(*) FROM sqlite_master WHERE type='trigger' AND tbl_name='bot_skill_assignment'", [], |r| r.get(0)).unwrap();
        assert_eq!(triggers, 6);
    }

    #[test]
    fn database_already_at_0013_still_gets_message_exposure() {
        let mut conn = Connection::open_in_memory().unwrap();
        // What a build without 0007 produced: 0001..0006 and 0013 applied.
        let mut without_exposure = MIGRATIONS[..6].to_vec();
        without_exposure.push(MIGRATIONS[7]);
        assert_eq!(migrate_list(&mut conn, &without_exposure).unwrap(), 7);
        assert_eq!(current_version(&conn).unwrap(), 13);
        assert_eq!(migrate(&mut conn).unwrap(), 15);
        conn.prepare("SELECT exposure_untrusted,exposure_private,exposure_sources FROM messages")
            .unwrap();
        assert_eq!(migrate(&mut conn).unwrap(), 0);
    }

    #[test]
    fn chat_summaries_upgrade_from_0023_cascade_and_an_older_build_refuses_them() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.pragma_update(None, "foreign_keys", "ON").unwrap();
        let before = &MIGRATIONS[..MIGRATIONS.len() - 4];
        assert_eq!(before.last().unwrap().0, "0023_bot_workspaces");
        migrate_list(&mut conn, before).unwrap();
        assert!(!tables(&conn).contains(&"chat_summaries".to_owned()));
        assert_eq!(migrate(&mut conn).unwrap(), 4);
        assert_eq!(current_version(&conn).unwrap(), 27);
        conn.execute_batch(
            "INSERT INTO users (id, name, created_at_ms) VALUES ('u', 'u', 0);
             INSERT INTO bots (id, user_id, name, created_at_ms) VALUES ('b', 'u', 'b', 0);
             INSERT INTO chats (id, user_id, bot_id, title, created_at_ms) VALUES ('c1', 'u', 'b', 't', 0), ('c2', 'u', 'b', 't', 0);
             INSERT INTO chat_summaries (chat_id, user_id, content, covered_until_ms, covered_until_id, covered_messages, rounds, first_message_ms, model, created_at_ms, updated_at_ms)
             VALUES ('c1', 'u', 's', 0, 'm', 1, 1, 0, 'p/m', 0, 0), ('c2', 'u', 's', 0, 'm', 1, 1, 0, 'p/m', 0, 0);",
        )
        .unwrap();
        let rows = |conn: &Connection| -> i64 {
            conn.query_row("SELECT count(*) FROM chat_summaries", [], |r| r.get(0))
                .unwrap()
        };
        // The row goes with its chat, whoever deletes it.
        conn.execute("DELETE FROM chats WHERE id = 'c1'", [])
            .unwrap();
        assert_eq!(rows(&conn), 1);
        conn.execute("DELETE FROM chats WHERE user_id = 'u'", [])
            .unwrap();
        assert_eq!(rows(&conn), 0);
        // A build without 0024 does not open this database (no half-known table under it).
        assert!(matches!(
            migrate_list(&mut conn, before),
            Err(StorageError::SchemaTooNew {
                found: 27,
                supported: 23
            })
        ));
    }

    #[test]
    fn indexes_upgrade_an_existing_0025_database() {
        let mut conn = Connection::open_in_memory().unwrap();
        let before = &MIGRATIONS[..MIGRATIONS.len() - 2];
        assert_eq!(before.last().unwrap().0, "0025_bot_delete_cleanup");
        migrate_list(&mut conn, before).unwrap();
        assert_eq!(current_version(&conn).unwrap(), 25);
        assert_eq!(migrate(&mut conn).unwrap(), 2);
        assert_eq!(current_version(&conn).unwrap(), 27);
        assert_eq!(migrate(&mut conn).unwrap(), 0);
    }

    #[test]
    fn rejects_newer_schema() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA user_version = 999").unwrap();
        assert!(matches!(
            migrate(&mut conn),
            Err(StorageError::SchemaTooNew { found: 999, .. })
        ));
    }
}
