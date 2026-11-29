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
    // Routes have different limits, so the message names none.
    let message = r.json()["error"]["message"].as_str().unwrap().to_owned();
    assert!(!message.contains("MiB"), "{message}");
}

#[tokio::test]
async fn invalid_json_keeps_the_serde_detail() {
    let t = setup();
    let wrong_type = call(
        &t,
        Method::POST,
        "/v1/bots",
        Some(json!({"profile_toml": 5})),
    )
    .await;
    assert_eq!(wrong_type.status, StatusCode::BAD_REQUEST);
    let message = wrong_type.json()["error"]["message"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(message.contains("profile_toml"), "{message}");
    assert_ne!(message, "invalid JSON body");

    let (k, v) = super::auth();
    let request = axum::http::Request::builder()
        .method(Method::POST)
        .uri("/v1/bots")
        .header("host", "127.0.0.1:47821")
        .header(k, v)
        .header("x-praxi-owner-key", super::OWNER_KEY)
        .header("content-type", "application/json")
        .body(axum::body::Body::from("{not json"))
        .unwrap();
    let broken = tower::ServiceExt::oneshot(t.app.clone(), request)
        .await
        .unwrap();
    assert_eq!(broken.status(), StatusCode::BAD_REQUEST);
    let bytes = http_body_util::BodyExt::collect(broken.into_body())
        .await
        .unwrap()
        .to_bytes();
    let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["error"]["code"], "bad_request");
    let message = body["error"]["message"].as_str().unwrap();
    assert_ne!(message, "invalid JSON body");
    assert!(message.contains("JSON"), "{message}");
}

#[tokio::test]
async fn knowledge_missing_path_returns_bad_request_not_500() {
    let t = setup();
    let bot = bot_id(&t).await;
    // Absolute on every platform (`/no/such/file` is not on Windows), and absent.
    let missing = std::env::temp_dir().join(format!("praxi-no-such-{}.txt", uuid::Uuid::new_v4()));
    let r = call(
        &t,
        Method::POST,
        &format!("/v1/bots/{bot}/knowledge/sources"),
        Some(json!({
            "kind": "file",
            "label": "missing",
            "path": missing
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
    // The JSON body must not cost the `Allow` header RFC 9110 requires.
    let allow = r.headers.get("allow").expect("405 carries Allow");
    assert!(allow.to_str().unwrap().contains("GET"), "{allow:?}");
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

#[test]
fn knowledge_errors_keep_409_for_races_and_only_missing_paths_are_400() {
    use memory_store::MemoryError;
    let status = |e| crate::knowledge::err(e).status();
    // Lost races and rule violations are the caller's to retry: 409 as before.
    for message in [
        "knowledge source revision changed",
        "knowledge source is disabled",
    ] {
        assert_eq!(
            status(MemoryError::Invalid(message.into())),
            StatusCode::CONFLICT,
            "{message}"
        );
    }
    assert_eq!(
        status(MemoryError::NotFound("knowledge source".into())),
        StatusCode::NOT_FOUND
    );
    // A path the owner named that is missing is their input; other I/O is ours.
    assert_eq!(
        status(MemoryError::Io(std::io::ErrorKind::NotFound.into())),
        StatusCode::BAD_REQUEST
    );
    for kind in [
        std::io::ErrorKind::PermissionDenied,
        std::io::ErrorKind::StorageFull,
        std::io::ErrorKind::Other,
    ] {
        assert_eq!(
            status(MemoryError::Io(kind.into())),
            StatusCode::INTERNAL_SERVER_ERROR,
            "{kind:?}"
        );
    }
}
