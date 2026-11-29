use axum::{
    Extension,
    http::{Method, StatusCode},
};
use serde_json::json;

use super::{PROFILE, TOKEN, call, send, setup};
use crate::{PeerIdentity, PeerRole};

fn seed(t: &super::T) {
    let st = t.state.storage();
    let u = t.state.user_id();
    st.append_audit(
        u,
        None,
        "user",
        "grant.always",
        &json!({"tool": "fs.write", "api_token": "abc123"}),
    )
    .unwrap();
    st.append_audit(
        u,
        None,
        "system",
        "profile.import",
        &json!({"note": "key sk-abcdefghijklmnop1234 here"}),
    )
    .unwrap();
    st.append_audit(u, None, "user", "trusted_folder.add", &json!({}))
        .unwrap();
}

#[tokio::test]
async fn audit_routes_are_owner_only_and_denied_to_peers() {
    let t = setup();
    for path in ["/v1/audit", "/v1/audit/export", "/v1/audit/verify"] {
        let r = send(
            &t.app,
            Method::GET,
            path,
            None,
            &[
                ("authorization", &format!("Bearer {TOKEN}")),
                ("x-test-token-only", "true"),
            ],
        )
        .await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{path}");
        assert_eq!(r.json()["error"]["code"], "owner_key_required");
    }
    let peer = crate::peer_router(t.state.clone()).layer(Extension(PeerIdentity {
        key: "paired-test-peer".into(),
        role: PeerRole::Desktop,
    }));
    let r = send(&peer, Method::GET, "/v1/audit", None, &[]).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn audit_list_filters_pages_and_redacts() {
    let t = setup();
    seed(&t);
    let r = call(&t, Method::GET, "/v1/audit", None).await;
    assert_eq!(r.status, StatusCode::OK);
    let j = r.json();
    assert_eq!(j["total"], 3);
    // newest first
    assert_eq!(j["items"][0]["action"], "trusted_folder.add");
    assert_eq!(j["items"][0]["kind"], "permission");
    let text = j.to_string();
    assert!(!text.contains("abc123") && !text.contains("sk-abcdefghijklmnop1234"));

    let r = call(&t, Method::GET, "/v1/audit?kind=import", None).await;
    assert_eq!(r.json()["total"], 1);
    let r = call(
        &t,
        Method::GET,
        "/v1/audit?actor=user&limit=1&offset=1",
        None,
    )
    .await;
    assert_eq!(r.json()["total"], 2);
    assert_eq!(r.json()["items"][0]["action"], "grant.always");
    let r = call(&t, Method::GET, "/v1/audit?q=fs.write", None).await;
    assert_eq!(r.json()["total"], 1);
    let r = call(&t, Method::GET, "/v1/audit?kind=nope", None).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn audit_export_is_redacted_and_verify_reports_ok() {
    let t = setup();
    seed(&t);
    let r = call(&t, Method::GET, "/v1/audit/export", None).await;
    assert_eq!(r.status, StatusCode::OK);
    let csv = String::from_utf8(r.body).unwrap();
    assert!(csv.starts_with("id,time_utc_ms,actor,kind,action"));
    assert_eq!(csv.lines().count(), 4);
    assert!(!csv.contains("abc123") && !csv.contains("sk-abcdefghijklmnop1234"));
    let r = call(&t, Method::GET, "/v1/audit/export?format=json", None).await;
    assert_eq!(r.json()["events"].as_array().unwrap().len(), 3);
    let r = call(&t, Method::GET, "/v1/audit/verify", None).await;
    let j = r.json();
    assert_eq!(j["status"], "ok");
    assert_eq!(j["entries"], 3);
    assert_eq!(j["hash_chain"], true);
    assert_eq!(j["problems"], json!([]));
}

#[tokio::test]
async fn audit_keeps_token_counts_and_still_redacts_credentials() {
    let t = setup();
    t.state
        .storage()
        .append_audit(
            t.state.user_id(),
            None,
            "system",
            "usage",
            &json!({
                "prompt_tokens": 14294,
                "completion_tokens": 6,
                "cached_tokens": 8192,
                "limit_estimate_tokens": 20,
                "tokens": {"prompt_tokens": 1},
                "hard_tokens": 50,
                "max_tokens": 4096,
                "token_count": 7,
                "api_token": "plain-looking-value",
                "accessToken": "another-plain-value",
                "mcp_token": {"nested": "value"},
                "Authorization": "Bearer abcdefghijklmnop",
                "client_secret": "s3cret",
                "note": "key sk-abcdefghijklmnop1234 here",
            }),
        )
        .unwrap();
    let r = call(&t, Method::GET, "/v1/audit", None).await;
    let d = &r.json()["items"][0]["detail"];
    assert_eq!(d["prompt_tokens"], 14294);
    assert_eq!(d["completion_tokens"], 6);
    assert_eq!(d["cached_tokens"], 8192);
    assert_eq!(d["limit_estimate_tokens"], 20);
    assert_eq!(d["tokens"]["prompt_tokens"], 1);
    assert_eq!(d["hard_tokens"], 50);
    assert_eq!(d["max_tokens"], 4096);
    assert_eq!(d["token_count"], 7);
    for key in [
        "api_token",
        "accessToken",
        "mcp_token",
        "Authorization",
        "client_secret",
    ] {
        assert_eq!(d[key], "[REDACTED]", "{key}");
    }
    assert!(
        !d["note"]
            .as_str()
            .unwrap()
            .contains("sk-abcdefghijklmnop1234")
    );
    // The export shows the counts too.
    let csv =
        String::from_utf8(call(&t, Method::GET, "/v1/audit/export", None).await.body).unwrap();
    assert!(csv.contains("14294") && !csv.contains("plain-looking-value"));
}

#[tokio::test]
async fn audit_verify_reports_an_edited_row_and_a_removed_last_row_in_words() {
    let t = setup();
    seed(&t);
    let r = call(&t, Method::GET, "/v1/audit/verify", None).await.json();
    assert_eq!(r["status"], "ok", "{r}");
    assert_eq!(r["hash_chain"], true);
    assert_eq!(r["chained_entries"], 3);
    assert_eq!(r["problems"], json!([]));

    // Someone with the database file drops the triggers and edits and removes rows.
    let db = rusqlite::Connection::open(t.state.storage().data_dir().join("bot.db")).unwrap();
    db.execute_batch("DROP TRIGGER audit_log_no_update; DROP TRIGGER audit_log_no_delete;")
        .unwrap();
    db.execute("UPDATE audit_log SET actor = 'nobody' WHERE id = 1", [])
        .unwrap();
    db.execute("DELETE FROM audit_log WHERE id = 3", [])
        .unwrap();
    let r = call(&t, Method::GET, "/v1/audit/verify", None).await.json();
    assert_eq!(r["status"], "problem");
    assert_eq!(r["hash_chain"], false);
    assert_eq!(r["append_only_rules"], false);
    assert_eq!(r["edited_entries"], 1);
    assert_eq!(r["edited_ids"], json!([1]));
    assert_eq!(r["missing"], 1);
    assert_eq!(r["tail_intact"], false);
    let words = r["problems"].to_string();
    assert!(words.contains("edited") && words.contains("missing") && words.contains("newest"));
}

#[tokio::test]
async fn bot_create_update_patch_and_global_spend_limit_are_audited() {
    let t = setup();
    let r = call(
        &t,
        Method::POST,
        "/v1/bots",
        Some(json!({"profile_toml": PROFILE, "name": "Audited"})),
    )
    .await;
    assert_eq!(r.status, StatusCode::CREATED);
    let bot = r.json();
    let id = bot["id"].as_str().unwrap().to_owned();
    let path = format!("/v1/bots/{id}");
    let version = bot["version"].as_i64().unwrap();

    let r = call(
        &t,
        Method::PATCH,
        &path,
        Some(json!({"expected_version": version, "name": "Renamed", "ops": []})),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.json());
    let version = r.json()["version"].as_i64().unwrap();
    let r = call(
        &t,
        Method::PUT,
        &path,
        Some(json!({"profile_toml": PROFILE, "name": "Replaced", "expected_version": version})),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.json());

    let r = call(
        &t,
        Method::PUT,
        "/v1/spend-limit",
        Some(json!({"limit_usd": 12.5})),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.json());
    let r = call(
        &t,
        Method::PUT,
        "/v1/spend-limit",
        Some(json!({"limit_usd": null})),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    // A refused value changes nothing and leaves no row.
    let r = call(
        &t,
        Method::PUT,
        "/v1/spend-limit",
        Some(json!({"limit_usd": -1})),
    )
    .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);

    let audit = t.state.storage().list_audit(t.state.user_id()).unwrap();
    let of = |action: &str| -> Vec<&storage::AuditEntry> {
        audit.iter().filter(|a| a.action == action).collect()
    };
    let created = of("bot.create");
    assert_eq!(created.len(), 1);
    assert_eq!(created[0].detail["bot_id"], id.as_str());
    assert_eq!(created[0].detail["name"], "Audited");
    let updated = of("bot.update");
    assert_eq!(updated.len(), 2);
    assert_eq!(updated[0].detail["via"], "patch");
    assert_eq!(updated[0].detail["renamed"], true);
    assert_eq!(updated[1].detail["via"], "put");
    // Only section names are logged, never profile text.
    assert!(updated[1].detail["changed"].is_array());
    let limits = of("spend_limit.changed");
    assert_eq!(limits.len(), 2, "{audit:?}");
    assert_eq!(limits[0].detail["to_usd"], 12.5);
    assert_eq!(limits[1].detail["from_usd"], 12.5);
    assert!(limits[1].detail["to_usd"].is_null());
    assert_eq!(limits[0].actor, "user");
    let v = call(&t, Method::GET, "/v1/audit/verify", None).await.json();
    assert_eq!(v["status"], "ok", "{v}");
}
