use protocol::UserId;
use rusqlite::Connection;
use serde_json::json;

use crate::{Storage, User};

struct Fx {
    dir: tempfile::TempDir,
    st: Storage,
    user: UserId,
}

fn fx() -> Fx {
    let dir = tempfile::tempdir().unwrap();
    let st = Storage::open(dir.path()).unwrap();
    let user = UserId::new();
    st.insert_user(&User {
        id: user,
        name: "owner".into(),
        created_at_ms: 1,
    })
    .unwrap();
    Fx { dir, st, user }
}

impl Fx {
    fn append(&self, n: usize) {
        for i in 0..n {
            self.st
                .append_audit(self.user, None, "user", "test.event", &json!({"n": i}))
                .unwrap();
        }
    }

    /// A second connection to the same file, as someone editing it behind the daemon.
    fn outsider(&self) -> Connection {
        Connection::open(self.dir.path().join("bot.db")).unwrap()
    }

    fn drop_triggers(&self) -> Connection {
        let conn = self.outsider();
        conn.execute_batch("DROP TRIGGER audit_log_no_update; DROP TRIGGER audit_log_no_delete;")
            .unwrap();
        conn
    }

    fn reopen(self) -> Self {
        let Fx { dir, st, user } = self;
        drop(st);
        let st = Storage::open(dir.path()).unwrap();
        Fx { dir, st, user }
    }
}

#[test]
fn an_untouched_log_verifies() {
    let f = fx();
    let empty = f.st.audit_verify().unwrap();
    assert!(empty.chain_intact() && empty.append_only_rules);
    assert_eq!((empty.entries, empty.chained, empty.missing), (0, 0, 0));
    f.append(3);
    let v = f.st.audit_verify().unwrap();
    assert!(v.chain_intact() && v.append_only_rules, "{v:?}");
    assert_eq!((v.entries, v.chained, v.legacy, v.missing), (3, 3, 0, 0));
}

#[test]
fn an_edited_row_is_found_even_after_the_triggers_were_put_back() {
    let f = fx();
    f.append(4);
    let conn = f.drop_triggers();
    conn.execute(
        "UPDATE audit_log SET detail_json = '{\"n\":99}' WHERE id = 2",
        [],
    )
    .unwrap();
    drop(conn);
    // A restart recreates the triggers, so the rules alone look fine again.
    let f = f.reopen();
    let v = f.st.audit_verify().unwrap();
    assert!(v.append_only_rules);
    assert_eq!((v.edited, v.edited_ids.clone()), (1, vec![2]), "{v:?}");
    assert!(!v.chain_intact());
}

#[test]
fn a_removed_last_row_is_found_with_and_without_a_restart() {
    let f = fx();
    f.append(3);
    let conn = f.drop_triggers();
    conn.execute("DELETE FROM audit_log WHERE id = 3", [])
        .unwrap();
    drop(conn);
    let v = f.st.audit_verify().unwrap();
    assert!(!v.append_only_rules);
    assert!(!v.tail_intact, "{v:?}");
    assert_eq!(v.missing, 1);
    assert_eq!(v.entries, 2);
    assert!(!v.chain_intact());
    // After a restart the rules are back and the daemon has noted it; the
    // removed row is still a gap and the next row does not link to the one before.
    let f = f.reopen();
    let v = f.st.audit_verify().unwrap();
    assert!(v.append_only_rules);
    assert_eq!(v.missing, 1);
    assert!(v.broken_links >= 1, "{v:?}");
    assert!(!v.chain_intact());
}

#[test]
fn a_removed_middle_row_and_a_removed_head_are_found() {
    let f = fx();
    f.append(4);
    let conn = f.drop_triggers();
    conn.execute("DELETE FROM audit_log WHERE id = 2", [])
        .unwrap();
    let v = f.st.audit_verify().unwrap();
    assert_eq!(v.missing, 1);
    assert_eq!(v.broken_links, 1);
    assert!(!v.chain_intact());

    let g = fx();
    g.append(2);
    g.outsider().execute("DELETE FROM audit_head", []).unwrap();
    let v = g.st.audit_verify().unwrap();
    assert!(!v.tail_intact && !v.chain_intact(), "{v:?}");
}

#[test]
fn a_row_added_behind_the_daemon_is_not_trusted() {
    let f = fx();
    f.append(2);
    f.outsider()
        .execute(
            "INSERT INTO audit_log (user_id, run_id, actor, action, detail_json, ts_ms) \
             VALUES (?1, NULL, 'user', 'forged', '{}', 5)",
            [f.user.to_string()],
        )
        .unwrap();
    let v = f.st.audit_verify().unwrap();
    assert_eq!(v.unchained, 1, "{v:?}");
    assert!(!v.chain_intact());
}

#[test]
fn rows_from_before_the_chain_are_legacy_not_a_problem() {
    let dir = tempfile::tempdir().unwrap();
    let st = Storage::open(dir.path()).unwrap();
    let user = UserId::new();
    st.insert_user(&User {
        id: user,
        name: "owner".into(),
        created_at_ms: 1,
    })
    .unwrap();
    let conn = Connection::open(dir.path().join("bot.db")).unwrap();
    for i in 0..2 {
        conn.execute(
            "INSERT INTO audit_log (user_id, run_id, actor, action, detail_json, ts_ms) \
             VALUES (?1, NULL, 'user', 'old.event', '{}', ?2)",
            rusqlite::params![user.to_string(), i],
        )
        .unwrap();
    }
    st.append_audit(user, None, "user", "new.event", &json!({}))
        .unwrap();
    let v = st.audit_verify().unwrap();
    assert!(v.chain_intact(), "{v:?}");
    assert_eq!((v.legacy, v.chained, v.missing), (2, 1, 0));
}

#[test]
fn missing_or_changed_triggers_are_recreated_on_start_and_reported() {
    let f = fx();
    f.append(1);
    let conn = f.outsider();
    conn.execute_batch(
        "DROP TRIGGER audit_log_no_update; DROP TRIGGER audit_log_no_delete; \
         CREATE TRIGGER audit_log_no_delete BEFORE DELETE ON audit_log WHEN 0 \
         BEGIN SELECT RAISE(ABORT, 'audit_log is append-only'); END;",
    )
    .unwrap();
    drop(conn);
    assert!(!f.st.audit_verify().unwrap().append_only_rules);
    let f = f.reopen();
    let v = f.st.audit_verify().unwrap();
    assert!(v.append_only_rules && v.chain_intact(), "{v:?}");
    assert!(f.st.raw_execute("DELETE FROM audit_log").is_err());
    assert!(
        f.st.raw_execute("UPDATE audit_log SET actor = 'x'")
            .is_err()
    );
    // The repair left a trace in the log itself.
    let trace: Vec<_> =
        f.st.list_audit(f.user)
            .unwrap()
            .into_iter()
            .filter(|e| e.action == "audit.protection_restored")
            .collect();
    assert_eq!(trace.len(), 1);
    assert_eq!(trace[0].actor, "system");
    assert_eq!(
        trace[0].detail["triggers"],
        json!(["audit_log_no_update", "audit_log_no_delete"])
    );
    // A normal restart repairs nothing and adds nothing.
    let f = f.reopen();
    assert_eq!(f.st.list_audit(f.user).unwrap().len(), 2);
}
