//! Parked live hand-overs: a CAPTCHA a mission session left for the owner on the live page,
//! and the deadline of every other step only the owner can do on the site.
//!
//! One row per tool call (`call_id`). While a row is open the bot's whole browser is locked
//! (the daemon's hub holds the lock and lets go only after the row is settled here). The row,
//! not a timer in memory, keeps the item parked: it outlives the session and a restart, and
//! its deadline is absolute.
//!
//! * An owner answer takes a bounded lease fenced by a token ([`MissionStore::claim_live_handover`]).
//!   Only the holder of the current token settles the row, in one transaction that checks the
//!   deadline ([`MissionStore::finish_live_handover`]); an answer whose lease ran out or was
//!   taken over changes nothing.
//! * The supervisor fails rows past their deadline whose lease is not held, and lets go of rows
//!   nothing waits on any more (the owner settled the item by hand, the mission ended).
//! * After a restart no page survives: every open row fails its item (never requeued as if the
//!   owner had answered, attempts untouched).
//! * Settled rows stay, so the per-item, per-mission and daily budgets hold across restarts;
//!   over a budget the item fails instead of asking the owner again.
//!
//! A code or a phone / SMS check is parked `live_only` without a row (no page is kept for it):
//! the item carries `live_until_ms` and fails when it runs out ([`MissionStore::expire_live_items`]).

use rusqlite::{OptionalExtension, Row, Transaction, params};
use serde_json::json;

use super::{MissionStore, bump, check_text, event, transition_in};
use crate::error::Result;
use crate::model::{ItemStatus, MAX_TEXT_CHARS, MissionState};

/// How long one owner answer may hold a hand-over while it checks the page. A check reads the
/// page a few times, each waiting at most 45 s for the browser.
pub const HANDOVER_LEASE_MS: i64 = 5 * 60 * 1000;

/// Hand-overs one item may ask the owner for, ever (a site that shows a CAPTCHA again after
/// the owner solved one twice is given up).
pub const MAX_HANDOVERS_PER_ITEM: u32 = 2;

/// Hand-overs one mission may ask the owner for, ever.
pub const MAX_HANDOVERS_PER_MISSION: u32 = 6;

/// Hand-overs all missions together may ask the owner for in 24 hours.
pub const MAX_HANDOVERS_PER_DAY: u32 = 12;

/// How long a step only the owner can do on the site waits when no page is kept for it (a code,
/// a phone or SMS check): then the item fails.
pub const LIVE_STEP_MS: i64 = 8 * 3_600_000;

const DAY_MS: i64 = 24 * 3_600_000;

/// What the item says when it ran out.
const TIMED_OUT: &str = "a CAPTCHA nobody finished on the page in time";

const COLS: &str = "call_id, mission_id, item_key, bot_id, run_id, kind, expires_at_ms";

/// One parked hand-over.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParkedHandover {
    /// The `browser_handover` tool call the owner's card answers.
    pub call_id: String,
    /// Mission.
    pub mission_id: String,
    /// The item parked as blocked (`live_only`).
    pub item: String,
    /// The bot whose browser is locked for the page.
    pub bot_id: String,
    /// The session run that asked.
    pub run_id: String,
    /// `captcha`.
    pub kind: String,
    /// The absolute deadline: after it the item fails.
    pub expires_at_ms: i64,
}

fn parked_of(row: &Row<'_>) -> rusqlite::Result<ParkedHandover> {
    Ok(ParkedHandover {
        call_id: row.get(0)?,
        mission_id: row.get(1)?,
        item: row.get(2)?,
        bot_id: row.get(3)?,
        run_id: row.get(4)?,
        kind: row.get(5)?,
        expires_at_ms: row.get(6)?,
    })
}

/// What [`MissionStore::park_live_handover`] needs.
#[derive(Debug, Clone)]
pub struct NewHandover<'a> {
    /// Tool call id.
    pub call_id: &'a str,
    /// Bot id.
    pub bot_id: &'a str,
    /// Session run id.
    pub run_id: &'a str,
    /// `captcha`.
    pub kind: &'a str,
    /// Blocked reason the owner reads.
    pub reason: &'a str,
    /// The absolute deadline.
    pub expires_at_ms: i64,
}

/// What [`MissionStore::park_live_handover`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Park {
    /// The item with this key is parked and the row written.
    Parked(String),
    /// No single item is `doing`: nothing was changed.
    NoSoleItem,
    /// The mission already has `cap` hand-overs waiting: nothing was changed.
    OverCap,
    /// A budget is used up: the item with this key failed (`why` is its error), nobody is asked.
    Exhausted {
        /// The item that failed.
        item: String,
        /// Its error.
        why: String,
    },
}

/// A claimed hand-over: the row and the fencing token of this claim.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Claim {
    /// The row.
    pub handover: ParkedHandover,
    /// Pass back to [`MissionStore::finish_live_handover`] / [`MissionStore::unclaim_live_handover`].
    pub token: i64,
}

/// What [`MissionStore::finish_live_handover`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Settle {
    /// Solved: the item is back to `todo` for the next session.
    Released(ParkedHandover),
    /// The owner gave up: the item failed.
    Failed(ParkedHandover),
    /// The deadline passed before the answer settled: the item failed as timed out.
    Expired(ParkedHandover),
    /// This claim no longer holds the row (its lease ran out and another answer or the expiry
    /// took it, or it is settled): nothing changed.
    Lost,
}

impl Settle {
    /// The row, when this answer settled it.
    #[must_use]
    pub fn handover(&self) -> Option<&ParkedHandover> {
        match self {
            Self::Released(h) | Self::Failed(h) | Self::Expired(h) => Some(h),
            Self::Lost => None,
        }
    }
}

/// What [`MissionStore::unclaim_live_handover`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unclaim {
    /// The row waits again for the next answer.
    Restored,
    /// It ran out while it was claimed: the item failed and the row is settled.
    Expired(ParkedHandover),
    /// This claim no longer holds the row: nothing changed.
    Lost,
}

/// The open row under `call_id` whose lease `token` still holds at `now`.
fn leased_in(
    tx: &Transaction<'_>,
    call_id: &str,
    token: i64,
    now: i64,
) -> Result<Option<ParkedHandover>> {
    Ok(tx
        .query_row(
            &format!(
                "SELECT {COLS} FROM mission_handovers WHERE call_id = ?1 AND settled_at_ms IS NULL \
                 AND lease_token = ?2 AND lease_until_ms > ?3"
            ),
            params![call_id, token, now],
            parked_of,
        )
        .optional()?)
}

fn settle_row(tx: &Transaction<'_>, call_id: &str, outcome: &str, now: i64) -> Result<()> {
    tx.execute(
        "UPDATE mission_handovers SET settled_at_ms = ?2, outcome = ?3, lease_until_ms = NULL \
         WHERE call_id = ?1",
        params![call_id, now, outcome],
    )?;
    Ok(())
}

/// A mission that waits only for the owner runs again (a session then finishes it, or goes on).
fn resume_in(tx: &Transaction<'_>, id: &str, why: &str, now: i64) -> Result<bool> {
    let state: String = tx.query_row("SELECT state FROM missions WHERE id = ?1", [id], |r| {
        r.get(0)
    })?;
    if matches!(
        MissionState::parse(&state),
        Some(MissionState::Blocked | MissionState::Waiting)
    ) {
        transition_in(tx, id, MissionState::Running, Some(why), now)?;
        return Ok(true);
    }
    Ok(false)
}

/// Fail `key` of `mission` when it is still parked live. Returns whether it changed.
fn fail_item_in(
    tx: &Transaction<'_>,
    mission: &str,
    key: &str,
    error: &str,
    by: &str,
    now: i64,
) -> Result<bool> {
    let error = check_text("error", error, MAX_TEXT_CHARS)?;
    let n = tx.execute(
        "UPDATE mission_items SET status = 'failed', last_error = ?3, blocked_reason = NULL, live_only = 0, live_until_ms = NULL, updated_at_ms = ?4 \
         WHERE mission_id = ?1 AND key = ?2 AND status = 'blocked' AND live_only = 1",
        params![mission, key, error, now],
    )?;
    if n == 0 {
        return Ok(false);
    }
    event(
        tx,
        mission,
        now,
        "item",
        Some(key),
        &json!({"from": "blocked", "to": "failed", "by": by}),
    )?;
    bump(tx, mission, now)?;
    resume_in(tx, mission, "a step left for the owner ran out", now)?;
    Ok(true)
}

/// Settle `h` with `outcome` and fail its item.
fn fail_in(
    tx: &Transaction<'_>,
    h: &ParkedHandover,
    outcome: &str,
    error: &str,
    now: i64,
) -> Result<()> {
    settle_row(tx, &h.call_id, outcome, now)?;
    fail_item_in(tx, &h.mission_id, &h.item, error, outcome, now)?;
    Ok(())
}

/// Settle `h` as solved: its item goes back to `todo` with `note` for the next session (with a
/// fresh attempt budget, like any owner answer) and a mission waiting for the owner runs again.
fn release_in(tx: &Transaction<'_>, h: &ParkedHandover, note: &str, now: i64) -> Result<()> {
    settle_row(tx, &h.call_id, "solved", now)?;
    let note = check_text("answer", note, MAX_TEXT_CHARS)?;
    let n = tx.execute(
        "UPDATE mission_items SET status = 'todo', owner_answer = ?3, blocked_reason = NULL, live_only = 0, live_until_ms = NULL, attempts = 0, cuts = 0, updated_at_ms = ?4 \
         WHERE mission_id = ?1 AND key = ?2 AND status = 'blocked' AND live_only = 1",
        params![h.mission_id, h.item, note, now],
    )?;
    if n == 0 {
        return Ok(());
    }
    event(
        tx,
        &h.mission_id,
        now,
        "item",
        Some(&h.item),
        &json!({"from": "blocked", "to": "todo", "by": "owner_live"}),
    )?;
    bump(tx, &h.mission_id, now)?;
    resume_in(tx, &h.mission_id, "the owner finished on the page", now)?;
    Ok(())
}

fn count(tx: &Transaction<'_>, sql: &str, p: impl rusqlite::Params) -> Result<u32> {
    Ok(tx.query_row(sql, p, |r| r.get(0))?)
}

/// Why `key` of mission `id` may not ask the owner again: its item, its mission or the day
/// used up the hand-over budget. Counted from the ledger, so it holds across restarts; the day
/// from `handover_asks`, so it also holds when a mission or a bot is deleted.
fn used_up(tx: &Transaction<'_>, id: &str, key: &str, now: i64) -> Result<Option<String>> {
    let per_item = count(
        tx,
        "SELECT COUNT(*) FROM mission_handovers WHERE mission_id = ?1 AND item_key = ?2",
        params![id, key],
    )?;
    let per_mission = count(
        tx,
        "SELECT COUNT(*) FROM mission_handovers WHERE mission_id = ?1",
        [id],
    )?;
    // Counted from the anonymous asks, which outlive the delete of a mission or a bot.
    let today = count(
        tx,
        "SELECT COUNT(*) FROM handover_asks WHERE created_at_ms > ?1",
        [now - DAY_MS],
    )?;
    let why = if per_item >= MAX_HANDOVERS_PER_ITEM {
        Some(format!(
            "the owner was asked {per_item} times to solve a CAPTCHA for this item already"
        ))
    } else if per_mission >= MAX_HANDOVERS_PER_MISSION {
        Some(format!(
            "this mission asked the owner {per_mission} times to solve a CAPTCHA already"
        ))
    } else if today >= MAX_HANDOVERS_PER_DAY {
        Some(format!(
            "the owner was asked {today} times today to solve a CAPTCHA already"
        ))
    } else {
        None
    };
    Ok(why)
}

impl MissionStore {
    /// A CAPTCHA stopped the item the session is on (the only one `doing`): park it as blocked
    /// `live_only` until the absolute deadline and record the hand-over, in one transaction.
    /// Refused without a change when the mission already has `cap` hand-overs open. When the
    /// item, the mission or the day used up its hand-over budget the item fails instead
    /// ([`Park::Exhausted`]): the owner is not asked again.
    ///
    /// # Errors
    /// Invalid reason, SQLite failure.
    pub fn park_live_handover(
        &self,
        id: &str,
        new: &NewHandover<'_>,
        cap: u32,
        now: i64,
    ) -> Result<Park> {
        let reason = check_text("blocked reason", new.reason, MAX_TEXT_CHARS)?;
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let open = count(
            &tx,
            "SELECT COUNT(*) FROM mission_handovers WHERE mission_id = ?1 AND settled_at_ms IS NULL",
            [id],
        )?;
        if open >= cap {
            return Ok(Park::OverCap);
        }
        let doing: Vec<String> = {
            let mut stmt =
                tx.prepare("SELECT key FROM mission_items WHERE mission_id = ?1 AND status = ?2")?;
            stmt.query_map(params![id, ItemStatus::Doing.as_str()], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?
        };
        let [key] = doing.as_slice() else {
            return Ok(Park::NoSoleItem);
        };
        let exhausted = used_up(&tx, id, key, now)?;
        if let Some(why) = exhausted {
            let why = format!("{reason}; {why}");
            let error = check_text("error", &why, MAX_TEXT_CHARS)?;
            tx.execute(
                "UPDATE mission_items SET status = 'failed', last_error = ?3, updated_at_ms = ?4 \
                 WHERE mission_id = ?1 AND key = ?2",
                params![id, key, error, now],
            )?;
            super::waits::consume_item_wakes(&tx, id, key, now)?;
            event(
                &tx,
                id,
                now,
                "item",
                Some(key),
                &json!({"from": "doing", "to": "failed", "by": "handover_budget"}),
            )?;
            bump(&tx, id, now)?;
            tx.commit()?;
            return Ok(Park::Exhausted {
                item: key.clone(),
                why: error,
            });
        }
        tx.execute(
            "UPDATE mission_items SET status = 'blocked', blocked_reason = ?3, live_only = 1, live_until_ms = ?5, updated_at_ms = ?4 \
             WHERE mission_id = ?1 AND key = ?2",
            params![id, key, reason, now, new.expires_at_ms],
        )?;
        super::waits::consume_item_wakes(&tx, id, key, now)?;
        event(
            &tx,
            id,
            now,
            "item",
            Some(key),
            &json!({"from": "doing", "to": "blocked", "reason": reason, "by": "handover"}),
        )?;
        bump(&tx, id, now)?;
        tx.execute(
            "INSERT INTO mission_handovers (call_id, mission_id, item_key, bot_id, run_id, kind, created_at_ms, expires_at_ms) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                new.call_id,
                id,
                key,
                new.bot_id,
                new.run_id,
                new.kind,
                now,
                new.expires_at_ms
            ],
        )?;
        tx.execute(
            "INSERT INTO handover_asks (created_at_ms) VALUES (?1)",
            [now],
        )?;
        // Kept well past the 24-hour window the budget counts, then forgotten.
        tx.execute(
            "DELETE FROM handover_asks WHERE created_at_ms <= ?1",
            [now.saturating_sub(2 * DAY_MS)],
        )?;
        tx.commit()?;
        Ok(Park::Parked(key.clone()))
    }

    /// The open hand-over under `call_id` (claimed or not).
    ///
    /// # Errors
    /// SQLite failure.
    pub fn live_handover(&self, call_id: &str) -> Result<Option<ParkedHandover>> {
        let conn = self.conn();
        Ok(conn
            .query_row(
                &format!(
                    "SELECT {COLS} FROM mission_handovers WHERE call_id = ?1 AND settled_at_ms IS NULL"
                ),
                [call_id],
                parked_of,
            )
            .optional()?)
    }

    /// Call ids of every open hand-over: the pages whose browsers stay locked.
    ///
    /// # Errors
    /// SQLite failure.
    pub fn open_live_handovers(&self) -> Result<Vec<String>> {
        let conn = self.conn();
        let mut stmt =
            conn.prepare("SELECT call_id FROM mission_handovers WHERE settled_at_ms IS NULL")?;
        let ids = stmt
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(ids)
    }

    /// Which of `call_ids` the ledger has settled: their browsers may be let go. An id the
    /// ledger does not know is not returned.
    ///
    /// # Errors
    /// SQLite failure.
    pub fn settled_live_handovers(&self, call_ids: &[String]) -> Result<Vec<String>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT 1 FROM mission_handovers WHERE call_id = ?1 AND settled_at_ms IS NOT NULL",
        )?;
        let mut out = Vec::new();
        for id in call_ids {
            if stmt.exists([id])? {
                out.push(id.clone());
            }
        }
        Ok(out)
    }

    /// Take the hand-over for one owner answer: a lease of [`HANDOVER_LEASE_MS`], granted only
    /// before the deadline and while no other lease holds. Every claim gets a new token; settle
    /// with [`Self::finish_live_handover`] or give it back with [`Self::unclaim_live_handover`].
    ///
    /// # Errors
    /// SQLite failure.
    pub fn claim_live_handover(&self, call_id: &str, now: i64) -> Result<Option<Claim>> {
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let n = tx.execute(
            "UPDATE mission_handovers SET lease_token = lease_token + 1, lease_until_ms = ?2 + ?3 \
             WHERE call_id = ?1 AND settled_at_ms IS NULL AND expires_at_ms > ?2 \
             AND (lease_until_ms IS NULL OR lease_until_ms <= ?2)",
            params![call_id, now, HANDOVER_LEASE_MS],
        )?;
        let claim = if n > 0 {
            tx.query_row(
                &format!("SELECT {COLS}, lease_token FROM mission_handovers WHERE call_id = ?1"),
                [call_id],
                |r| {
                    Ok(Claim {
                        handover: parked_of(r)?,
                        token: r.get(7)?,
                    })
                },
            )
            .optional()?
        } else {
            None
        };
        tx.commit()?;
        Ok(claim)
    }

    /// An answer failed (the check is still on the page): the hand-over waits again, unless it
    /// ran out meanwhile, in which case the item fails now.
    ///
    /// # Errors
    /// SQLite failure.
    pub fn unclaim_live_handover(&self, call_id: &str, token: i64, now: i64) -> Result<Unclaim> {
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let Some(h) = leased_in(&tx, call_id, token, now)? else {
            return Ok(Unclaim::Lost);
        };
        let out = if h.expires_at_ms <= now {
            fail_in(&tx, &h, "expired", TIMED_OUT, now)?;
            Unclaim::Expired(h)
        } else {
            tx.execute(
                "UPDATE mission_handovers SET lease_until_ms = NULL WHERE call_id = ?1",
                [call_id],
            )?;
            Unclaim::Restored
        };
        tx.commit()?;
        Ok(out)
    }

    /// Settle a claimed hand-over, in one transaction that checks the lease and the deadline:
    /// `solved` puts the item back to `todo` with `note` for the next session, otherwise the item
    /// fails with `note`. Past the deadline the item fails as timed out whatever the answer. A
    /// claim whose lease no longer holds changes nothing ([`Settle::Lost`]).
    ///
    /// # Errors
    /// Invalid note, SQLite failure.
    pub fn finish_live_handover(
        &self,
        call_id: &str,
        token: i64,
        solved: bool,
        note: &str,
        now: i64,
    ) -> Result<Settle> {
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let Some(h) = leased_in(&tx, call_id, token, now)? else {
            return Ok(Settle::Lost);
        };
        let out = if h.expires_at_ms <= now {
            fail_in(&tx, &h, "expired", TIMED_OUT, now)?;
            Settle::Expired(h)
        } else if solved {
            release_in(&tx, &h, note, now)?;
            Settle::Released(h)
        } else {
            fail_in(&tx, &h, "cancelled", note, now)?;
            Settle::Failed(h)
        };
        tx.commit()?;
        Ok(out)
    }

    /// The supervisor's expiry: every open hand-over past its deadline whose lease is not held
    /// fails its item. A held lease ends at most [`HANDOVER_LEASE_MS`] after it was taken, and
    /// its own settlement checks the deadline. Returns what expired.
    ///
    /// # Errors
    /// SQLite failure.
    pub fn expire_live_handovers(&self, now: i64) -> Result<Vec<ParkedHandover>> {
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let due: Vec<ParkedHandover> = {
            let mut stmt = tx.prepare(&format!(
                "SELECT {COLS} FROM mission_handovers WHERE settled_at_ms IS NULL \
                 AND expires_at_ms <= ?1 AND (lease_until_ms IS NULL OR lease_until_ms <= ?1)"
            ))?;
            stmt.query_map([now], parked_of)?
                .collect::<rusqlite::Result<_>>()?
        };
        for h in &due {
            fail_in(&tx, h, "expired", TIMED_OUT, now)?;
        }
        tx.commit()?;
        Ok(due)
    }

    /// Hand-overs nothing waits on any more: the owner settled the item by hand (skipped it,
    /// reopened it) or the mission ended. Each such open row whose lease is not held is settled
    /// (`orphan`) and returned; the item is left as the owner set it.
    ///
    /// # Errors
    /// SQLite failure.
    pub fn settle_orphan_live_handovers(&self, now: i64) -> Result<Vec<ParkedHandover>> {
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let orphans: Vec<ParkedHandover> = {
            let cols = COLS
                .split(", ")
                .map(|c| format!("h.{c}"))
                .collect::<Vec<_>>()
                .join(", ");
            let mut stmt = tx.prepare(&format!(
                "SELECT {cols} FROM mission_handovers h \
                 JOIN missions m ON m.id = h.mission_id \
                 LEFT JOIN mission_items i ON i.mission_id = h.mission_id AND i.key = h.item_key \
                 WHERE h.settled_at_ms IS NULL AND (h.lease_until_ms IS NULL OR h.lease_until_ms <= ?1) AND ( \
                   m.state IN ('done', 'failed', 'cancelled') \
                   OR i.key IS NULL OR i.status != 'blocked' OR i.live_only = 0)"
            ))?;
            stmt.query_map([now], parked_of)?
                .collect::<rusqlite::Result<_>>()?
        };
        for h in &orphans {
            settle_row(&tx, &h.call_id, "orphan", now)?;
        }
        tx.commit()?;
        Ok(orphans)
    }

    /// After a restart no browser page survives, so no open hand-over can be answered: each
    /// fails its item (`restart`, or `expired` when it ran out while the daemon was down). The
    /// item is never put back as if the owner had answered, and its attempts stay. The owner can
    /// retry it by hand. Returns every row it settled.
    ///
    /// # Errors
    /// SQLite failure.
    pub fn recover_live_handovers(&self, now: i64) -> Result<Vec<ParkedHandover>> {
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let open: Vec<ParkedHandover> = {
            let mut stmt = tx.prepare(&format!(
                "SELECT {COLS} FROM mission_handovers WHERE settled_at_ms IS NULL"
            ))?;
            stmt.query_map([], parked_of)?
                .collect::<rusqlite::Result<_>>()?
        };
        for h in &open {
            if h.expires_at_ms <= now {
                fail_in(&tx, h, "expired", TIMED_OUT, now)?;
            } else {
                fail_in(
                    &tx,
                    h,
                    "restart",
                    "the page kept for the owner's CAPTCHA was lost when Praxi restarted; retry the item by hand if it is still wanted",
                    now,
                )?;
            }
        }
        tx.commit()?;
        Ok(open)
    }

    /// Steps only the owner can do on the site that ran out: every item parked `live_only`
    /// past its `live_until_ms` without an open hand-over row (a code, a phone or SMS check)
    /// fails. Returns the missions it touched.
    ///
    /// # Errors
    /// SQLite failure.
    pub fn expire_live_items(&self, now: i64) -> Result<Vec<String>> {
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let due: Vec<(String, String)> = {
            let mut stmt = tx.prepare(
                "SELECT i.mission_id, i.key FROM mission_items i JOIN missions m ON m.id = i.mission_id \
                 WHERE i.status = 'blocked' AND i.live_only = 1 AND i.live_until_ms <= ?1 \
                 AND m.state NOT IN ('done', 'failed', 'cancelled') \
                 AND NOT EXISTS (SELECT 1 FROM mission_handovers h WHERE h.mission_id = i.mission_id \
                   AND h.item_key = i.key AND h.settled_at_ms IS NULL)",
            )?;
            stmt.query_map([now], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<_>>()?
        };
        let mut touched = Vec::new();
        for (mission, key) in &due {
            if fail_item_in(
                &tx,
                mission,
                key,
                "nobody finished this step on the site in time",
                "live_timeout",
                now,
            )? && !touched.contains(mission)
            {
                touched.push(mission.clone());
            }
        }
        tx.commit()?;
        Ok(touched)
    }

    /// Delete hand-overs of ended missions SETTLED more than `max_age_ms` ago (the budgets of a
    /// running mission keep their rows). The age counts from the settlement, never from the
    /// creation: a row settled a moment ago stays whenever it was parked. `held` are the call
    /// ids the daemon still locks a browser for: their rows stay whatever their age, since a
    /// deleted row could never be found settled again and its lock would never be let go.
    ///
    /// # Errors
    /// SQLite failure.
    pub fn prune_live_handovers(
        &self,
        now: i64,
        max_age_ms: i64,
        held: &[String],
    ) -> Result<usize> {
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let old: Vec<String> = {
            let mut stmt = tx.prepare(
                "SELECT call_id FROM mission_handovers WHERE settled_at_ms IS NOT NULL AND settled_at_ms < ?1 \
                 AND mission_id IN (SELECT id FROM missions WHERE state IN ('done', 'failed', 'cancelled'))",
            )?;
            stmt.query_map([now.saturating_sub(max_age_ms.max(DAY_MS))], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?
        };
        let mut n = 0;
        for id in old.iter().filter(|id| !held.contains(id)) {
            n += tx.execute("DELETE FROM mission_handovers WHERE call_id = ?1", [id])?;
        }
        tx.commit()?;
        Ok(n)
    }
}
