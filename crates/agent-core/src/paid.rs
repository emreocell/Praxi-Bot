//! Paid calls a tool makes to an outside web service (Firecrawl Cloud), counted
//! like model calls.
//!
//! The loop puts a [`RunMeter`] in the tool context. Before the call the meter
//! checks the bot's limits (and those of the bot that asked, for a helper run)
//! and the installation's monthly limit against a conservative estimate, holding
//! it in the same in-flight totals model calls use, so parallel calls cannot all
//! slip under a cap. When the ticket ends it writes an ordinary `usage` ledger
//! row (`ledger_version` 1, purpose `web_service`, `cost_usd` = the price), so
//! month-to-date spend, the per-bot period usage and the Usage page include it,
//! and only then releases the hold.

use std::sync::Arc;
use std::time::Instant;

use protocol::{BotId, RunId, UserId};
use serde_json::{Value, json};
use tool_registry::{PaidCall, PaidCallMeter, PaidCallTicket};
use uuid::Uuid;

use crate::bot_limits::{BOT_LIMIT_REACHED, Reservation, load_limits};
use crate::shared::{RunCtx, STEP_TOOLS, Shared};
use crate::usage::{
    CallPurpose, admit_bot, admit_spend, paid_settlement_alerts, release_reservation,
};

/// What a refused paid call tells the bot.
const SKIPPED: &str = "The paid web call was not made.";

/// The meter of one run.
pub(crate) struct RunMeter {
    sh: Arc<Shared>,
    ctx: Arc<RunCtx>,
}

impl std::fmt::Debug for RunMeter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RunMeter")
    }
}

impl RunMeter {
    pub(crate) fn new(sh: Arc<Shared>, ctx: Arc<RunCtx>) -> Self {
        Self { sh, ctx }
    }

    /// Limits of one bot against `est` USD; `None` when the bot has no limit.
    fn check_bot(&self, bot: BotId, est: f64, model: &str) -> Result<Option<Reservation>, String> {
        let limits = load_limits(&self.sh.storage, bot).map_err(|e| {
            format!(
                "[{BOT_LIMIT_REACHED} period=unknown metric=unknown resets_ms=0] Bot spending \
                 limits could not be checked ({e}), so the call was not made."
            )
        })?;
        if !limits.any() {
            return Ok(None);
        }
        admit_bot(
            &self.sh,
            &self.ctx,
            bot,
            &limits,
            Some(est),
            0,
            ("service", model),
            SKIPPED,
        )
        .map(Some)
        .inspect_err(|_| paid_settlement_alerts(&self.sh, &self.ctx))
    }
}

impl PaidCallMeter for RunMeter {
    fn begin(&self, call: &PaidCall) -> Result<Box<dyn PaidCallTicket>, String> {
        let (sh, ctx) = (&self.sh, &*self.ctx);
        let model = format!("{}/{}", call.service, call.operation);
        let estimate = if call.estimate_usd.is_finite() {
            call.estimate_usd.max(0.0)
        } else {
            0.0
        };
        let steps = sh
            .storage
            .list_steps(ctx.run_id)
            .map_err(|_| "usage ledger unavailable".to_owned())?;
        let mut detail = json!({
            "ledger_version": 1, "call_id": Uuid::now_v7(),
            "purpose": CallPurpose::WebService, "model": model, "calls": 1,
            "step_n": steps.last().map_or(0, |s| s.idx),
            "tool_rounds": steps.iter().filter(|s| s.name == STEP_TOOLS).count(),
            "tokens": null, "prompt_tokens": null, "completion_tokens": null,
            "cached_tokens": null, "cost_usd": null,
            "service": call.service, "operation": call.operation,
            "estimate_credits": call.estimate_credits,
        });
        let mut bot_reservation = None;
        let mut caller_reservation = None;
        let mut reserved_usd = 0.0;
        // A free call (self-hosted, no price set) is recorded but never refused.
        if estimate > 0.0 {
            detail["limit_estimate_usd"] = json!(estimate);
            bot_reservation = self.check_bot(ctx.bot_id, estimate, &model)?;
            // A helper bot's call also counts toward the limits of the bot that
            // asked, exactly like its model calls.
            if let Some(link) = ctx.delegation() {
                detail["delegation_id"] = json!(link.delegation_id);
                detail["charged_also_to_bot"] = json!(link.caller_bot_id.0.to_string());
                match self.check_bot(link.caller_bot_id, estimate, &model) {
                    Ok(r) => caller_reservation = r,
                    Err(e) => {
                        sh.spend.bot.release(bot_reservation);
                        return Err(e);
                    }
                }
            }
            if let Some(limit) = *sh.spend.limit.read() {
                match admit_spend(
                    sh,
                    ctx,
                    limit,
                    estimate,
                    ("service", &model),
                    (SKIPPED, "paid web calls"),
                ) {
                    Ok(v) => reserved_usd = v,
                    Err(e) => {
                        sh.spend.bot.release(bot_reservation);
                        sh.spend.bot.release(caller_reservation);
                        paid_settlement_alerts(sh, ctx);
                        return Err(e);
                    }
                }
            }
        }
        // The started row is also a durable conservative charge. Ledger totals
        // count it until the matching completed usage row is written.
        detail["paid_pending"] = json!(true);
        detail["cost_usd"] = json!(estimate);
        detail["tokens"] = json!({"prompt_tokens": 0, "completion_tokens": 0});
        if sh
            .audit_usage_record(ctx.user_id, ctx.run_id, "llm.call_started", &detail)
            .is_err()
        {
            release_reservation(sh, reserved_usd);
            sh.spend.bot.release(bot_reservation);
            sh.spend.bot.release(caller_reservation);
            return Err("usage ledger unavailable".to_owned());
        }
        detail["paid_pending"] = json!(false);
        Ok(Box::new(Ticket {
            sh: Arc::clone(sh),
            ctx: Arc::clone(&self.ctx),
            run: ctx.run_id,
            user: ctx.user_id,
            detail,
            estimate,
            started: Instant::now(),
            reserved_usd,
            bot_reservation,
            caller_reservation,
            billed: None,
            credits: None,
        }))
    }
}

struct Ticket {
    sh: Arc<Shared>,
    ctx: Arc<RunCtx>,
    run: RunId,
    user: UserId,
    detail: Value,
    estimate: f64,
    started: Instant,
    reserved_usd: f64,
    bot_reservation: Option<Reservation>,
    caller_reservation: Option<Reservation>,
    /// `Some` once settled or released; otherwise the estimate stands.
    billed: Option<f64>,
    credits: Option<u64>,
}

impl PaidCallTicket for Ticket {
    fn settle(&mut self, usd: f64, credits: Option<u64>) {
        self.billed = Some(if usd.is_finite() {
            usd.clamp(0.0, self.estimate)
        } else {
            self.estimate
        });
        self.credits = credits;
        self.detail["cost_source"] = json!(if credits.is_some() {
            "service_reported"
        } else {
            "estimate"
        });
    }

    fn release(&mut self) {
        self.billed = Some(0.0);
        self.credits = Some(0);
        self.detail["cost_source"] = json!("not_billed");
    }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        let cost = self.billed.unwrap_or(self.estimate);
        if self.billed.is_none() {
            // Dropped without an answer (timeout, cancellation, transport error):
            // whether the service billed it is unknown, so the estimate counts.
            self.detail["cost_source"] = json!("estimate");
        }
        self.detail["cost_usd"] = json!(cost);
        if let Some(c) = self.credits {
            self.detail["credits"] = json!(c);
        }
        // The service reports credits, not tokens: a zero token record keeps the
        // row out of the "no usage reported" counts, its price is `cost_usd`.
        self.detail["tokens"] = json!({"prompt_tokens": 0, "completion_tokens": 0});
        self.detail["prompt_tokens"] = json!(0);
        self.detail["completion_tokens"] = json!(0);
        self.detail["latency_ms"] =
            json!(u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX));
        let recorded = self
            .sh
            .audit_usage_record(self.user, self.run, "usage", &self.detail)
            .is_ok();
        // The durable started row counts when settlement fails. The in-flight
        // holds can be released after either the completion or pending row exists.
        release_reservation(&self.sh, self.reserved_usd);
        self.sh.spend.bot.release(self.bot_reservation);
        self.sh.spend.bot.release(self.caller_reservation);
        if recorded {
            paid_settlement_alerts(&self.sh, &self.ctx);
        }
    }
}
