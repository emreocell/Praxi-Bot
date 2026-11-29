//! JSON error bodies for malformed paths, queries, oversize bodies and fallbacks.

use axum::http::{Method, StatusCode};
use serde_json::json;

use super::{PROFILE, call, setup};

async fn bot_id(t: &super::T) -> String {
    let r = call(
        t,
        Method::POST,
        "/v1/bots",
        Some(json!({"profile_toml": PROFILE, "name": "HTTP errors test"})),
    )
    .await;
    assert_eq!(r.status, StatusCode::CREATED);
    r.json()["id"].as_str().unwrap().to_owned()
}

#[tokio::test]
async fn malformed_bot_path_returns_json_bad_request() {
    let t = setup();
    let r = call(&t, Method::GET, "/v1/bots/x/files", None).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert_eq!(r.json()["error"]["code"], "bad_request");
    assert_eq!(r.json()["error"]["message"], "malformed id");
}

#[tokio::test]
async fn malformed_audit_query_returns_json_bad_request() {
    let t = setup();
    let r = call(&t, Method::GET, "/v1/audit?limit=abc", None).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert_eq!(r.json()["error"]["code"], "bad_request");
    assert_eq!(r.json()["error"]["message"], "invalid query");
}

#[tokio::test]
async fn workflows_list_without_bot_id_returns_json_bad_request() {
    let t = setup();
    let r = call(&t, Method::GET, "/v1/workflows", None).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert_eq!(r.json()["error"]["code"], "bad_request");
}

#[tokio::test]
async fn oversize_memory_body_returns_413_json() {
    let t = setup();
    let body = json!({
        "kind": "profile",
        "content": "x".repeat(3 * 1024 * 1024),
    });
    let r = call(&t, Method::POST, "/v1/memory", Some(body)).await;
    assert_eq!(r.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(r.json()["error"]["code"], "payload_too_large");
}

#[tokio::test]
async fn knowledge_missing_path_returns_bad_request_not_500() {
    let t = setup();
    let bot = bot_id(&t).await;
    let r = call(
        &t,
        Method::POST,
        &format!("/v1/bots/{bot}/knowledge/sources"),
        Some(json!({
            "kind": "file",
            "label": "missing",
            "path": "/no/such/file.txt"
        })),
    )
    .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert_eq!(r.json()["error"]["code"], "bad_request");
}

#[tokio::test]
async fn unknown_method_on_known_path_returns_json_405() {
    let t = setup();
    let r = call(&t, Method::PATCH, "/v1/health", None).await;
    assert_eq!(r.status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(r.json()["error"]["code"], "method_not_allowed");
}

#[tokio::test]
async fn unknown_route_returns_json_404() {
    let t = setup();
    let r = call(&t, Method::GET, "/v1/definitely-missing-route", None).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    assert_eq!(r.json()["error"]["code"], "not_found");
}

#[tokio::test]
async fn send_message_rejects_wrong_bot_query() {
    let t = setup();
    let bot_a = bot_id(&t).await;
    let chat = call(
        &t,
        Method::POST,
        "/v1/chats",
        Some(json!({ "bot_id": bot_a })),
    )
    .await;
    let chat_body = chat.json();
    let chat_id = chat_body["id"].as_str().unwrap();
    let other = uuid::Uuid::new_v4();
    let r = call(
        &t,
        Method::POST,
        &format!("/v1/chats/{chat_id}/messages?bot_id={other}"),
        Some(json!({ "text": "hi", "mode": "queue" })),
    )
    .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        r.json()["error"]["message"],
        "the chat belongs to another bot"
    );
}
