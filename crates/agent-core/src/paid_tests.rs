//! Paid web calls (Firecrawl Cloud) are admitted, held, recorded and released like model calls.

use std::sync::Arc;

use serde_json::json;
use tool_registry::{PaidCall, PaidCallMeter};

use crate::bot_limits::{BOT_LIMIT_REACHED, BotLimits, Period, period_usage};
use crate::paid::RunMeter;
use crate::spend::SPEND_LIMIT_REACHED;
use crate::tests::{Env, Fake, cfg, make_loop, profile, setup};
use crate::{AgentLoop, CallPurpose};

fn call(usd: f64) -> PaidCall {
    PaidCall {
        service: "firecrawl",
        operation: "search",
        estimate_usd: usd,
        estimate_credits: 2,
    }
}

fn limit_bot(env: &Env, bot: protocol::BotId, hard_usd: f64) {
    let mut limits = BotLimits::default();
    limits.daily.hard_usd = Some(hard_usd);
    env.storage
        .set_bot_spend_limits(
            env.user,
            bot,
            &serde_json::to_string(&limits).unwrap(),
            &json!({}),
        )
        .unwrap();
}

fn meter(lp: &AgentLoop, env: &Env) -> RunMeter {
    let id = lp
        .rt
        .create_run(env.user, env.bot, Some(env.chat), "turn")
        .unwrap();
    let row = env.storage.get_run(id).unwrap().unwrap();
    RunMeter::new(Arc::clone(&lp.sh), lp.sh.ctx(&row).unwrap())
}

fn loop_for(env: &Env) -> AgentLoop {
    make_loop(
        &env.storage,
        env.bot,
        &Fake::new(vec![]),
        &[],
        profile(""),
        cfg(permission_engine::Policy::full()),
    )
}

fn rows(env: &Env, action: &str) -> Vec<storage::AuditEntry> {
    env.storage
        .list_audit(env.user)
        .unwrap()
        .into_iter()
        .filter(|r| r.action == action)
        .collect()
}

fn nothing_held(lp: &AgentLoop, bot: protocol::BotId) {
    assert_eq!(lp.sh.spend.reserved.lock().calls, 0);
    assert!(lp.sh.spend.bot.reserved.lock().get(&bot).is_none());
}

#[test]
fn a_settled_call_is_a_ledger_row_that_counts_for_the_bot_and_the_month() {
    let env = setup();
    let lp = loop_for(&env);
    limit_bot(&env, env.bot, 10.0);
    lp.set_spend_limit(Some(10.0));
    let m = meter(&lp, &env);
    let mut ticket = m.begin(&call(0.01)).expect("admitted");
    // While it is in flight the estimate is held against both limits.
    assert!((lp.sh.spend.reserved.lock().usd - 0.01).abs() < 1e-12);
    assert!((lp.sh.spend.bot.reserved.lock()[&env.bot].usd - 0.01).abs() < 1e-12);
    ticket.settle(0.004, Some(2));
    drop(ticket);
    nothing_held(&lp, env.bot);

    assert_eq!(rows(&env, "llm.call_started").len(), 1);
    let usage = rows(&env, "usage");
    assert_eq!(usage.len(), 1);
    let d = &usage[0].detail;
    assert_eq!(d["ledger_version"], 1);
    assert_eq!(d["purpose"], "web_service");
    assert_eq!(d["model"], "firecrawl/search");
    assert_eq!(d["cost_usd"], 0.004);
    assert_eq!(d["credits"], 2);
    assert_eq!(d["cost_source"], "service_reported");

    // Month-to-date spend, the bot's period usage and the per-run call ledger all see it.
    let spent = lp.spend_status(env.user).unwrap();
    assert!((spent.spent_usd - 0.004).abs() < 1e-12);
    assert_eq!(spent.unpriced_calls, 0);
    let day = period_usage(
        &env.storage,
        env.user,
        env.bot,
        Period::Daily,
        storage::now_ms(),
    )
    .unwrap();
    assert!((day.usd - 0.004).abs() < 1e-12);
    assert_eq!(day.unreported_calls, 0);
    let audit = env.storage.list_audit(env.user).unwrap();
    let ledger = crate::usage::calls_from_audit(&audit);
    let calls: Vec<_> = ledger.values().flatten().collect();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].purpose, CallPurpose::WebService);
    assert_eq!(calls[0].cost_usd, Some(0.004));
}

#[test]
fn an_unanswered_call_keeps_its_estimate_and_a_released_one_costs_nothing() {
    let env = setup();
    let lp = loop_for(&env);
    let m = meter(&lp, &env);
    drop(m.begin(&call(0.01)).unwrap());
    let mut refused = m.begin(&call(0.01)).unwrap();
    refused.release();
    drop(refused);
    let usage = rows(&env, "usage");
    assert_eq!(usage.len(), 2);
    assert_eq!(usage[0].detail["cost_usd"], 0.01);
    assert_eq!(usage[0].detail["cost_source"], "estimate");
    assert_eq!(usage[1].detail["cost_usd"], 0.0);
    assert_eq!(usage[1].detail["cost_source"], "not_billed");
    let spent = lp.spend_status(env.user).unwrap().spent_usd;
    assert!((spent - 0.01).abs() < 1e-12);
    nothing_held(&lp, env.bot);
}

#[test]
fn a_bot_at_its_limit_is_refused_with_the_typed_message_and_nothing_is_held() {
    let env = setup();
    let lp = loop_for(&env);
    limit_bot(&env, env.bot, 0.015);
    let m = meter(&lp, &env);
    let mut first = m.begin(&call(0.01)).expect("fits");
    first.settle(0.01, Some(2));
    drop(first);
    let err = m.begin(&call(0.01)).err().expect("0.01 + 0.01 > 0.015");
    assert!(
        err.contains(&format!("[{BOT_LIMIT_REACHED} period=daily metric=usd")),
        "{err}"
    );
    assert!(err.contains("The paid web call was not made."), "{err}");
    assert_eq!(rows(&env, "bot_limit.blocked").len(), 1);
    assert_eq!(rows(&env, "usage").len(), 1, "a refused call is not a call");
    nothing_held(&lp, env.bot);
}

#[test]
fn the_installation_limit_refuses_a_call_that_would_pass_it() {
    let env = setup();
    let lp = loop_for(&env);
    lp.set_spend_limit(Some(0.015));
    let m = meter(&lp, &env);
    let mut first = m.begin(&call(0.01)).expect("fits");
    first.settle(0.01, Some(2));
    drop(first);
    let err = m.begin(&call(0.01)).err().expect("over the monthly limit");
    assert!(err.contains(SPEND_LIMIT_REACHED), "{err}");
    assert!(err.contains("The paid web call was not made."), "{err}");
    assert_eq!(rows(&env, "spend.limit_blocked").len(), 1);
    nothing_held(&lp, env.bot);
}

#[test]
fn parallel_calls_cannot_all_pass_just_under_the_cap() {
    let env = setup();
    let lp = loop_for(&env);
    limit_bot(&env, env.bot, 0.015);
    let m = meter(&lp, &env);
    // Nothing is recorded until a call ends, so the second one is judged against
    // the first one's hold.
    let first = m.begin(&call(0.01)).expect("fits");
    let err = m.begin(&call(0.01)).err().expect("the hold counts");
    assert!(err.contains(BOT_LIMIT_REACHED), "{err}");
    drop(first);
    nothing_held(&lp, env.bot);
}

#[test]
fn a_free_call_is_recorded_and_never_refused() {
    let env = setup();
    let lp = loop_for(&env);
    // The bot and the installation are both already over their limits.
    limit_bot(&env, env.bot, 0.001);
    lp.set_spend_limit(Some(0.001));
    let m = meter(&lp, &env);
    drop(m.begin(&call(0.5)).err());
    let mut free = m
        .begin(&call(0.0))
        .expect("a free call has nothing to refuse");
    free.settle(0.0, None);
    drop(free);
    let usage = rows(&env, "usage");
    assert_eq!(usage.len(), 1);
    assert_eq!(usage[0].detail["cost_usd"], 0.0);
    assert_eq!(usage[0].detail["model"], "firecrawl/search");
    nothing_held(&lp, env.bot);
}

#[test]
fn an_unreadable_ledger_fails_closed() {
    let env = setup();
    let lp = loop_for(&env);
    limit_bot(&env, env.bot, 10.0);
    let m = meter(&lp, &env);
    let conn = rusqlite::Connection::open(env.dir.path().join("bot.db")).unwrap();
    // The intent row is the gate: when it cannot be written the call is not made.
    conn.execute_batch("CREATE TRIGGER block_paid_ledger BEFORE INSERT ON audit_log WHEN NEW.action = 'llm.call_started' BEGIN SELECT RAISE(FAIL, 'unavailable'); END;").unwrap();
    let err = m.begin(&call(0.01)).err().expect("fails closed");
    assert!(err.contains("usage ledger unavailable"), "{err}");
    nothing_held(&lp, env.bot);
}

#[test]
fn settlement_emits_threshold_alerts_once_even_when_the_next_call_is_blocked() {
    let env = setup();
    let lp = loop_for(&env);
    let mut limits = BotLimits::default();
    limits.daily.soft_usd = Some(0.01);
    limits.daily.hard_usd = Some(0.01);
    env.storage
        .set_bot_spend_limits(
            env.user,
            env.bot,
            &serde_json::to_string(&limits).unwrap(),
            &json!({}),
        )
        .unwrap();
    lp.set_spend_limit(Some(0.01));
    let m = meter(&lp, &env);
    let mut ticket = m.begin(&call(0.01)).unwrap();
    ticket.settle(0.01, Some(2));
    drop(ticket);
    let alerts = rows(&env, "bot_limit.alert");
    assert_eq!(alerts.len(), 2);
    assert_eq!(rows(&env, "spend.limit_warning").len(), 1);
    assert!(m.begin(&call(0.01)).is_err());
    assert_eq!(rows(&env, "bot_limit.alert").len(), 2);
    assert_eq!(rows(&env, "spend.limit_warning").len(), 1);
}

#[test]
fn failed_settlement_keeps_a_durable_pending_charge() {
    let env = setup();
    let lp = loop_for(&env);
    limit_bot(&env, env.bot, 0.01);
    lp.set_spend_limit(Some(0.01));
    let m = meter(&lp, &env);
    let mut ticket = m.begin(&call(0.01)).unwrap();
    let conn = rusqlite::Connection::open(env.dir.path().join("bot.db")).unwrap();
    conn.execute_batch("CREATE TRIGGER fail_paid_settlement BEFORE INSERT ON audit_log WHEN NEW.action = 'usage' BEGIN SELECT RAISE(FAIL, 'unavailable'); END;").unwrap();
    ticket.settle(0.01, Some(2));
    drop(ticket);
    nothing_held(&lp, env.bot);
    assert!((lp.spend_status(env.user).unwrap().spent_usd - 0.01).abs() < 1e-12);
    assert_eq!(rows(&env, "bot_limit.alert").len(), 1);
    assert_eq!(rows(&env, "spend.limit_warning").len(), 1);
    assert!(m.begin(&call(0.01)).is_err());
    // A new loop has empty in-memory reservations, but sees the same debt.
    let restarted = loop_for(&env);
    restarted.set_spend_limit(Some(0.01));
    assert!(meter(&restarted, &env).begin(&call(0.01)).is_err());
}

#[test]
fn overlapping_settlements_cannot_exceed_their_reservations() {
    let env = setup();
    let lp = loop_for(&env);
    limit_bot(&env, env.bot, 0.04);
    lp.set_spend_limit(Some(0.04));
    let m = meter(&lp, &env);
    let mut first = m.begin(&call(0.01)).unwrap();
    let mut second = m.begin(&call(0.01)).unwrap();
    // Pending charges and in-flight holds are both counted conservatively.
    assert!(m.begin(&call(0.01)).is_err());
    first.settle(0.5, Some(100));
    second.settle(0.5, Some(100));
    drop(first);
    drop(second);
    assert!((lp.spend_status(env.user).unwrap().spent_usd - 0.02).abs() < 1e-12);
}
