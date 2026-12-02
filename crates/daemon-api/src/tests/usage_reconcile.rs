//! Pending paid charges: owner-only listing and one-time reconciliation.

use axum::http::{Method, StatusCode};
use protocol::{BotId, ChatId, RunId};
use serde_json::json;

use super::{T, call, call_token_only, make_chat, setup};

/// A finished run with one paid call whose settlement row is missing; returns its call id.
async fn orphaned_paid_call(t: &T) -> String {
    let (bot, chat) = make_chat(t).await;
    let st = t.state.storage();
    let run = RunId::new();
    st.insert_run(&storage::Run {
        id: run,
        user_id: t.state.user_id(),
        bot_id: BotId(bot.parse().unwrap()),
        chat_id: Some(ChatId(chat.parse().unwrap())),
        kind: "turn".into(),
        state: "failed".into(),
        error: None,
        created_at_ms: 10,
        updated_at_ms: 10,
        parent_run_id: None,
        spec: None,
        computer_target: None,
        computer_node: None,
        computer_node_name: None,
        paused_at_ms: None,
        pause_reason: None,
    })
    .unwrap();
    let call_id = uuid::Uuid::now_v7().to_string();
    st.append_audit(
        t.state.user_id(),
        Some(run),
        "bot",
        "llm.call_started",
        &json!({"ledger_version": 1, "call_id": call_id, "purpose": "web_service",
            "model": "firecrawl/search", "calls": 1, "step_n": 1, "tool_rounds": 1,
            "tokens": {"prompt_tokens": 0, "completion_tokens": 0},
            "cost_usd": 0.02, "limit_estimate_usd": 0.02, "paid_pending": true}),
    )
    .unwrap();
    call_id
}

#[tokio::test]
async fn the_owner_lists_and_clears_a_pending_paid_charge_once() {
    let t = setup();
    let call_id = orphaned_paid_call(&t).await;
    let reconcile = format!("/v1/usage/pending-paid/{call_id}/reconcile");

    for (method, path) in [
        (Method::GET, "/v1/usage/pending-paid"),
        (Method::POST, reconcile.as_str()),
    ] {
        let r = call_token_only(&t, method, path, None).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{path}");
        assert_eq!(r.json()["error"]["code"], "owner_key_required", "{path}");
    }

    let list = call(&t, Method::GET, "/v1/usage/pending-paid", None).await;
    assert_eq!(list.status, StatusCode::OK);
    assert_eq!(list.json()[0]["call_id"], call_id.as_str());
    assert_eq!(list.json()[0]["estimate_usd"], 0.02);

    let first = call(&t, Method::POST, &reconcile, None).await;
    assert_eq!(first.status, StatusCode::OK);
    assert_eq!(first.json()["call_id"], call_id.as_str());
    let again = call(&t, Method::POST, &reconcile, None).await;
    assert_eq!(again.status, StatusCode::CONFLICT);
    let unknown = call(
        &t,
        Method::POST,
        &format!("/v1/usage/pending-paid/{}/reconcile", uuid::Uuid::now_v7()),
        None,
    )
    .await;
    assert_eq!(unknown.status, StatusCode::NOT_FOUND);

    let list = call(&t, Method::GET, "/v1/usage/pending-paid", None).await;
    assert_eq!(list.json(), json!([]));
    let usage = t.state.storage().list_audit(t.state.user_id()).unwrap();
    let rows: Vec<_> = usage
        .iter()
        .filter(|e| e.action == "usage" && e.detail["call_id"] == call_id.as_str())
        .collect();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].detail["cost_source"], "reconciled");
}
