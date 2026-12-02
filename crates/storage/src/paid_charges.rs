//! Paid web calls whose settlement never reached the usage ledger.
//!
//! A paid call writes an `llm.call_started` row with `paid_pending: true` and its
//! estimate before the call, and a `usage` row with the same `call_id` after it.
//! When that second write is lost (a failed write, a process exit) the estimate
//! keeps counting toward month-to-date spend and the bot's limits until its window
//! ends. After checking the service's own records, the owner can clear it: a
//! compensating `usage` row with `cost_usd: 0` and `cost_source: "reconciled"`
//! completes the call. Nothing is edited or deleted; the audit log only grows.

use protocol::{BotId, RunId, UserId};
use rusqlite::{OptionalExtension, TransactionBehavior, params};
use serde_json::{Value, json};

use crate::db::{Storage, now_ms};
use crate::error::Result;

/// Pending paid rows of a user without a completing `usage` row. A call whose run
/// is still running or waiting for approval may still settle, so it is left out.
const PENDING_SQL: &str = "SELECT a.id, a.run_id, r.bot_id, a.detail_json, a.ts_ms FROM audit_log a LEFT JOIN runs r ON r.id = a.run_id WHERE a.user_id = ?1 AND a.action = 'llm.call_started' AND json_extract(a.detail_json, '$.paid_pending') = 1 AND json_extract(a.detail_json, '$.ledger_version') = 1 AND COALESCE(r.state, '') NOT IN ('running', 'waiting_approval') AND NOT EXISTS (SELECT 1 FROM audit_log completed WHERE completed.user_id = a.user_id AND completed.run_id = a.run_id AND completed.action = 'usage' AND json_extract(completed.detail_json, '$.call_id') = json_extract(a.detail_json, '$.call_id'))";

/// A paid call still counted at its estimate.
#[derive(Debug, Clone, PartialEq)]
pub struct PendingPaidCharge {
    /// Id of the `llm.call_started` audit row.
    pub audit_id: i64,
    /// Run that made the call.
    pub run_id: RunId,
    /// Bot of that run; `None` when the run no longer exists.
    pub bot_id: Option<BotId>,
    /// The call's ledger id.
    pub call_id: String,
    /// `service/operation`, e.g. `firecrawl/search`.
    pub model: String,
    /// The estimate that still counts (USD).
    pub estimate_usd: f64,
    /// When the call started (Unix ms).
    pub ts_ms: i64,
}

/// Outcome of [`Storage::reconcile_paid_charge`].
#[derive(Debug, Clone, PartialEq)]
pub enum PaidReconcile {
    /// The compensating row was written; the charge no longer counts.
    Cleared(PendingPaidCharge),
    /// No pending paid call of this user has that id.
    NotFound,
    /// The call is already settled or reconciled; nothing was written.
    Settled,
    /// The call's run is still running or waiting for approval and may settle itself.
    RunActive,
}

fn charge(
    audit_id: i64,
    run: &str,
    bot: Option<&str>,
    detail: &Value,
    ts_ms: i64,
) -> Option<PendingPaidCharge> {
    Some(PendingPaidCharge {
        audit_id,
        run_id: RunId(run.parse().ok()?),
        bot_id: bot.and_then(|b| b.parse().ok()).map(BotId),
        call_id: detail["call_id"].as_str()?.to_owned(),
        model: detail["model"].as_str().unwrap_or_default().to_owned(),
        estimate_usd: detail["cost_usd"].as_f64().unwrap_or(0.0).max(0.0),
        ts_ms,
    })
}

impl Storage {
    /// The user's paid calls whose estimate still counts because no settlement
    /// row was written, oldest first.
    ///
    /// # Errors
    /// Fails on a database error.
    pub fn list_pending_paid_charges(&self, user_id: UserId) -> Result<Vec<PendingPaidCharge>> {
        let conn = self.conn();
        let mut st = conn.prepare(&format!("{PENDING_SQL} ORDER BY a.id"))?;
        let rows = st.query_map([user_id.to_string()], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, i64>(4)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (id, run, bot, detail, ts) = row?;
            let detail: Value = serde_json::from_str(&detail)?;
            out.extend(charge(id, &run, bot.as_deref(), &detail, ts));
        }
        Ok(out)
    }

    /// Clear one pending paid charge the owner verified was not billed: append a
    /// `usage` row for the same user, run and `call_id` with `cost_usd: 0` and
    /// `cost_source: "reconciled"`. The check and the write share one immediate
    /// transaction, so a call is reconciled at most once. A model call, an unknown
    /// id, another user's call or a settled call writes nothing.
    ///
    /// # Errors
    /// Fails on a database error.
    pub fn reconcile_paid_charge(
        &self,
        user_id: UserId,
        call_id: &str,
        actor: &str,
    ) -> Result<PaidReconcile> {
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let user = user_id.to_string();
        let started = tx
            .query_row(
                "SELECT a.id, a.run_id, r.bot_id, r.state, a.detail_json, a.ts_ms FROM audit_log a LEFT JOIN runs r ON r.id = a.run_id WHERE a.user_id = ?1 AND a.action = 'llm.call_started' AND a.run_id IS NOT NULL AND json_extract(a.detail_json, '$.paid_pending') = 1 AND json_extract(a.detail_json, '$.ledger_version') = 1 AND json_extract(a.detail_json, '$.call_id') = ?2 ORDER BY a.id LIMIT 1",
                params![user, call_id],
                |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, Option<String>>(2)?,
                        r.get::<_, Option<String>>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, i64>(5)?,
                    ))
                },
            )
            .optional()?;
        let Some((id, run, bot, state, detail, ts)) = started else {
            return Ok(PaidReconcile::NotFound);
        };
        let settled: bool = tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM audit_log WHERE user_id = ?1 AND run_id = ?2 AND action = 'usage' AND json_extract(detail_json, '$.call_id') = ?3)",
            params![user, run, call_id],
            |r| r.get(0),
        )?;
        if settled {
            return Ok(PaidReconcile::Settled);
        }
        if matches!(state.as_deref(), Some("running" | "waiting_approval")) {
            return Ok(PaidReconcile::RunActive);
        }
        let mut detail: Value = serde_json::from_str(&detail)?;
        let Some(found) = charge(id, &run, bot.as_deref(), &detail, ts) else {
            return Ok(PaidReconcile::NotFound);
        };
        detail["paid_pending"] = json!(false);
        detail["reconciled_estimate_usd"] = json!(found.estimate_usd);
        detail["cost_usd"] = json!(0.0);
        detail["cost_source"] = json!("reconciled");
        detail["tokens"] = json!({"prompt_tokens": 0, "completion_tokens": 0});
        detail["prompt_tokens"] = json!(0);
        detail["completion_tokens"] = json!(0);
        tx.execute(
            "INSERT INTO audit_log (user_id, run_id, actor, action, detail_json, ts_ms) VALUES (?1, ?2, ?3, 'usage', ?4, ?5)",
            params![user, run, actor, serde_json::to_string(&detail)?, now_ms()],
        )?;
        tx.commit()?;
        Ok(PaidReconcile::Cleared(found))
    }
}

#[cfg(test)]
mod tests {
    use protocol::ChatId;
    use uuid::Uuid;

    use super::*;
    use crate::records::{Bot, Chat, Run, User};

    struct Fx {
        user: UserId,
        bot: BotId,
        chat: ChatId,
    }

    fn setup(st: &Storage) -> Fx {
        let user = User {
            id: UserId::new(),
            name: "owner".into(),
            created_at_ms: 1,
        };
        st.insert_user(&user).unwrap();
        let bot = Bot {
            id: BotId::new(),
            user_id: user.id,
            name: "b".into(),
            config: json!({}),
            created_at_ms: 1,
        };
        st.insert_bot(&bot).unwrap();
        let chat = Chat {
            id: ChatId::new(),
            user_id: user.id,
            bot_id: bot.id,
            title: "t".into(),
            created_at_ms: 1,
        };
        st.insert_chat(&chat).unwrap();
        Fx {
            user: user.id,
            bot: bot.id,
            chat: chat.id,
        }
    }

    fn run(st: &Storage, f: &Fx, state: &str) -> RunId {
        let r = Run {
            id: RunId::new(),
            user_id: f.user,
            bot_id: f.bot,
            chat_id: Some(f.chat),
            kind: "turn".into(),
            state: state.into(),
            error: None,
            created_at_ms: 1,
            updated_at_ms: 1,
            parent_run_id: None,
            spec: None,
            computer_target: None,
            computer_node: None,
            computer_node_name: None,
            paused_at_ms: None,
            pause_reason: None,
        };
        st.insert_run(&r).unwrap();
        r.id
    }

    /// The started row `RunMeter::begin` writes for a paid call; returns its call id.
    fn paid_started(st: &Storage, user: UserId, run: RunId, estimate: f64) -> String {
        let call_id = Uuid::now_v7().to_string();
        st.append_audit(
            user,
            Some(run),
            "bot",
            "llm.call_started",
            &json!({"ledger_version": 1, "call_id": call_id, "purpose": "web_service",
                "model": "firecrawl/search", "calls": 1, "step_n": 1, "tool_rounds": 1,
                "tokens": {"prompt_tokens": 0, "completion_tokens": 0},
                "prompt_tokens": null, "completion_tokens": null, "cached_tokens": null,
                "cost_usd": estimate, "limit_estimate_usd": estimate, "paid_pending": true}),
        )
        .unwrap();
        call_id
    }

    fn totals(st: &Storage, f: &Fx) -> (f64, f64) {
        (
            st.usage_totals_since(f.user, 0).unwrap().0,
            st.bot_usage_since(f.user, f.bot, 0).unwrap().0,
        )
    }

    fn close(a: (f64, f64), b: (f64, f64)) -> bool {
        (a.0 - b.0).abs() < 1e-9 && (a.1 - b.1).abs() < 1e-9
    }

    #[test]
    fn reconcile_clears_spend_and_bot_totals_and_survives_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let (f, call) = {
            let st = Storage::open(dir.path()).unwrap();
            let f = setup(&st);
            let r = run(&st, &f, "failed");
            let call = paid_started(&st, f.user, r, 0.02);
            paid_started(&st, f.user, r, 0.01);
            assert!(close(totals(&st, &f), (0.03, 0.03)));
            (f, call)
        };
        // The pending charge survives a restart before reconciliation.
        let st = Storage::open(dir.path()).unwrap();
        assert!(close(totals(&st, &f), (0.03, 0.03)));
        let pending = st.list_pending_paid_charges(f.user).unwrap();
        assert_eq!(pending.len(), 2);
        assert_eq!(pending[0].call_id, call);
        assert_eq!(pending[0].bot_id, Some(f.bot));
        let before = st.list_audit(f.user).unwrap();

        let PaidReconcile::Cleared(cleared) =
            st.reconcile_paid_charge(f.user, &call, "user").unwrap()
        else {
            panic!("not cleared");
        };
        assert_eq!(cleared, pending[0]);
        assert!(close(totals(&st, &f), (0.01, 0.01)));
        assert_eq!(st.list_pending_paid_charges(f.user).unwrap().len(), 1);

        // Only one row was appended; the earlier rows are unchanged.
        let after = st.list_audit(f.user).unwrap();
        assert_eq!(after.len(), before.len() + 1);
        assert_eq!(after[..before.len()], before[..]);
        let row = after.last().unwrap();
        assert_eq!(row.action, "usage");
        assert_eq!(row.run_id, Some(cleared.run_id));
        assert_eq!(row.detail["call_id"], call.as_str());
        assert_eq!(row.detail["cost_usd"], 0.0);
        assert_eq!(row.detail["cost_source"], "reconciled");
        assert_eq!(row.detail["reconciled_estimate_usd"], 0.02);
        assert_eq!(row.detail["ledger_version"], 1);
        assert_eq!(row.detail["purpose"], "web_service");
        drop(st);

        let st = Storage::open(dir.path()).unwrap();
        assert!(close(totals(&st, &f), (0.01, 0.01)));
        assert_eq!(
            st.reconcile_paid_charge(f.user, &call, "user").unwrap(),
            PaidReconcile::Settled
        );
        assert_eq!(st.list_audit(f.user).unwrap().len(), after.len());
    }

    #[test]
    fn reconcile_refuses_what_is_not_an_open_pending_paid_charge() {
        let st = Storage::open_in_memory(std::env::temp_dir()).unwrap();
        let f = setup(&st);
        let other = setup(&st);
        let r = run(&st, &f, "succeeded");
        let rows =
            || st.list_audit(f.user).unwrap().len() + st.list_audit(other.user).unwrap().len();

        // A model call's started row is not a paid charge.
        let model_call = Uuid::now_v7().to_string();
        st.append_audit(
            f.user,
            Some(r),
            "bot",
            "llm.call_started",
            &json!({"ledger_version": 1, "call_id": model_call, "purpose": "executor",
                "model": "openai/gpt-4o", "step_n": 1, "tokens": null, "limit_estimate_usd": 0.5}),
        )
        .unwrap();
        // A paid call that settled normally.
        let settled = paid_started(&st, f.user, r, 0.02);
        st.append_audit(
            f.user,
            Some(r),
            "bot",
            "usage",
            &json!({"ledger_version": 1, "call_id": settled, "purpose": "web_service",
                "model": "firecrawl/search", "step_n": 1, "cost_usd": 0.01,
                "cost_source": "service_reported", "paid_pending": false}),
        )
        .unwrap();
        // Another user's pending charge.
        let other_run = run(&st, &other, "failed");
        let foreign = paid_started(&st, other.user, other_run, 0.02);
        // A charge whose run is still going may settle itself.
        let live = paid_started(&st, f.user, run(&st, &f, "running"), 0.02);

        let n = rows();
        for (id, want) in [
            (Uuid::now_v7().to_string(), PaidReconcile::NotFound),
            (model_call, PaidReconcile::NotFound),
            (foreign.clone(), PaidReconcile::NotFound),
            (settled, PaidReconcile::Settled),
            (live, PaidReconcile::RunActive),
        ] {
            assert_eq!(
                st.reconcile_paid_charge(f.user, &id, "user").unwrap(),
                want,
                "{id}"
            );
        }
        assert_eq!(rows(), n, "a refused reconcile wrote a row");
        assert_eq!(st.list_pending_paid_charges(f.user).unwrap(), Vec::new());
        let theirs = st.list_pending_paid_charges(other.user).unwrap();
        assert_eq!(theirs.len(), 1);
        assert_eq!(theirs[0].call_id, foreign);
    }
}
