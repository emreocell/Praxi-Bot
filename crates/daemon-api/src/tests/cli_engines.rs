use super::*;

#[tokio::test]
#[allow(clippy::too_many_lines)] // One row per engine, one test.
async fn registry_is_authenticated_and_preserves_confinement() {
    let t = setup();
    let no_auth = send(&t.app, Method::GET, "/v1/providers/cli", None, &[]).await;
    assert_eq!(no_auth.status, StatusCode::UNAUTHORIZED);
    let response = call(&t, Method::GET, "/v1/providers/cli", None).await;
    assert_eq!(response.status, StatusCode::OK);
    let body = response.json();
    let rows = body.as_array().unwrap();
    assert_eq!(rows.len(), 18);
    let qwen = rows.iter().find(|r| r["detected"]["id"] == "qwen").unwrap();
    assert_eq!(qwen["native"]["support"], "experimental");
    assert_eq!(
        qwen["native"]["levels"][0]["native_setting"],
        "--approval-mode default"
    );
    let copilot = rows
        .iter()
        .find(|r| r["detected"]["id"] == "copilot")
        .unwrap();
    assert_eq!(copilot["native"]["support"], "experimental");
    assert_eq!(
        copilot["native"]["levels"][0]["native_setting"],
        "default (asks before edits and commands)"
    );
    let kiro = rows.iter().find(|r| r["detected"]["id"] == "kiro").unwrap();
    assert_eq!(kiro["native"]["support"], "experimental");
    assert_eq!(
        kiro["native"]["levels"][0]["native_setting"],
        "default permissions"
    );
    let qoder = rows
        .iter()
        .find(|r| r["detected"]["id"] == "qoder")
        .unwrap();
    assert_eq!(qoder["native"]["support"], "experimental");
    assert_eq!(
        qoder["native"]["levels"][0]["native_setting"],
        "mode default"
    );
    assert_eq!(qoder["auth_args"], json!(["status", "-o", "json"]));
    let kimi = rows.iter().find(|r| r["detected"]["id"] == "kimi").unwrap();
    assert_eq!(kimi["native"]["support"], "experimental");
    assert_eq!(
        kimi["native"]["levels"][2]["native_setting"],
        "mode yolo (Ask When Needed)"
    );
    let vibe = rows.iter().find(|r| r["detected"]["id"] == "vibe").unwrap();
    assert_eq!(vibe["native"]["support"], "experimental");
    assert_eq!(vibe["native"]["levels"][0]["native_setting"], "mode ask");
    assert_eq!(
        vibe["native"]["levels"][3]["native_setting"],
        "mode auto-approve"
    );
    assert_eq!(vibe["auth_args"], json!([]));
    let goose = rows
        .iter()
        .find(|r| r["detected"]["id"] == "goose")
        .unwrap();
    assert_eq!(goose["native"]["support"], "experimental");
    assert_eq!(
        goose["native"]["levels"][0]["native_setting"],
        "mode approve"
    );
    assert_eq!(goose["native"]["levels"][1]["applied"], "ask");
    assert_eq!(goose["native"]["levels"][3]["native_setting"], "mode auto");
    assert_eq!(goose["auth_args"], json!([]));
    // Data-driven engines (`providers/cli/`) look like any other row.
    let cline = rows
        .iter()
        .find(|r| r["detected"]["id"] == "cline")
        .unwrap();
    assert_eq!(cline["native"]["support"], "experimental");
    assert_eq!(cline["native"]["levels"][0]["offered"], true);
    assert_eq!(cline["native"]["levels"][1]["offered"], false);
    assert_eq!(
        cline["native"]["levels"][3]["native_setting"],
        "--auto-approve true"
    );
    assert_eq!(cline["auth_args"], json!([]));
    // A data-driven engine's install is pinned, shown as unverified and never one-click.
    assert_eq!(cline["install"]["command"], "npm install -g cline@3.0.76");
    assert_eq!(cline["install"]["verified"], false);
    assert_eq!(cline["install"]["executable"], false);
    assert_eq!(cline["limitation"], "native_only");
    let auggie = rows
        .iter()
        .find(|r| r["detected"]["id"] == "auggie")
        .unwrap();
    for level in 0..3 {
        assert_eq!(auggie["native"]["levels"][level]["offered"], false);
    }
    assert_eq!(auggie["native"]["levels"][3]["offered"], true);
    // No native Windows installer is listed for Auggie (the row has none there).
    if !auggie["install"].is_null() {
        assert_eq!(auggie["install"]["verified"], false);
        assert_eq!(auggie["install"]["executable"], false);
    }
    let claude = rows
        .iter()
        .find(|r| r["detected"]["id"] == "claude")
        .unwrap();
    assert_eq!(claude["minimum_version"], "2.1.257");
    assert_eq!(claude["version_args"], json!(["--version"]));
    assert_eq!(claude["auth_args"], json!(["auth", "status", "--json"]));
    let codex = rows
        .iter()
        .find(|r| r["detected"]["id"] == "codex")
        .unwrap();
    assert_eq!(codex["limitation"], "native_only");
    assert_eq!(codex["native"]["support"], "verified");
    let opencode = rows
        .iter()
        .find(|r| r["detected"]["id"] == "opencode")
        .unwrap();
    assert_eq!(opencode["detected"]["runnable"], false);
    assert_eq!(opencode["limitation"], "native_only");
    let levels = opencode["native"]["levels"].as_array().unwrap();
    assert_eq!(levels.len(), 4);
    assert_eq!(levels[2]["offered"], false, "OpenCode has no Auto reviewer");
    assert_eq!(levels[2]["applied"], "ask");
    assert!(
        rows.iter().all(|r| r["detected"]["id"] != "gemini"),
        "retired Gemini CLI is never offered"
    );
    assert_eq!(
        opencode["install"]["args"],
        json!(["install", "-g", "opencode-ai"])
    );
}

#[tokio::test]
async fn install_requires_single_use_approval_and_audits_before_execution() {
    let t = setup();
    let unknown = format!(
        "/v1/providers/cli/install/{}/decision",
        uuid::Uuid::now_v7()
    );
    assert_eq!(
        call(
            &t,
            Method::POST,
            &unknown,
            Some(json!({"decision":"approve"}))
        )
        .await
        .status,
        StatusCode::NOT_FOUND
    );
    for body in [
        json!({"id":"claude;whoami"}),
        json!({"id":"claude", "argv":["evil"]}),
        json!({"id":"gemini"}),
        // Data-driven engines (`providers/cli/`): unverified, so copy and run yourself, the
        // same as an experimental built-in.
        json!({"id":"cline"}),
        json!({"id":"auggie"}),
    ] {
        assert_eq!(
            call(&t, Method::POST, "/v1/providers/cli/install", Some(body))
                .await
                .status,
            StatusCode::BAD_REQUEST
        );
    }
    let preview = call(
        &t,
        Method::POST,
        "/v1/providers/cli/install",
        Some(json!({"id":"opencode"})),
    )
    .await;
    assert_eq!(preview.status, StatusCode::OK);
    let preview = preview.json();
    assert_eq!(preview["command"], "npm install -g opencode-ai");
    let actions: Vec<_> = t
        .state
        .storage()
        .list_audit(t.state.user_id())
        .unwrap()
        .into_iter()
        .map(|a| a.action)
        .collect();
    assert_eq!(actions, ["provider.cli_install.requested"]);
    let path = format!(
        "/v1/providers/cli/install/{}/decision",
        preview["approval_id"].as_str().unwrap()
    );
    for extra in [
        json!({"decision":"approve", "command":"whoami"}),
        json!({"decision":"approve", "scope":"always"}),
    ] {
        assert_eq!(
            call(&t, Method::POST, &path, Some(extra)).await.status,
            StatusCode::BAD_REQUEST
        );
    }
    let decision = call(&t, Method::POST, &path, Some(json!({"decision":"approve"}))).await;
    assert_eq!(decision.status, StatusCode::OK);
    assert!(String::from_utf8_lossy(&decision.body).contains("npm_missing"));
    let actions: Vec<_> = t
        .state
        .storage()
        .list_audit(t.state.user_id())
        .unwrap()
        .into_iter()
        .map(|a| a.action)
        .collect();
    assert_eq!(
        actions,
        [
            "provider.cli_install.requested",
            "provider.cli_install.decision",
            "provider.cli_install.started",
            "provider.cli_install.finished"
        ]
    );
    assert_eq!(
        call(&t, Method::POST, &path, Some(json!({"decision":"approve"})))
            .await
            .status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn denied_and_expired_install_approvals_never_start() {
    let t = setup();
    for expire in [false, true] {
        let preview = call(
            &t,
            Method::POST,
            "/v1/providers/cli/install",
            Some(json!({"id":"claude"})),
        )
        .await
        .json();
        let id = preview["approval_id"].as_str().unwrap();
        if expire {
            // Expiration is checked by the decision route, not trusted from UI.
            crate::cli_engines::expire_for_test(&t.state, id);
        }
        let decision = call(
            &t,
            Method::POST,
            &format!("/v1/providers/cli/install/{id}/decision"),
            Some(json!({"decision": if expire { "approve" } else { "deny" }})),
        )
        .await;
        assert_eq!(
            decision.status,
            if expire {
                StatusCode::FORBIDDEN
            } else {
                StatusCode::OK
            }
        );
    }
    assert!(
        !t.state
            .storage()
            .list_audit(t.state.user_id())
            .unwrap()
            .iter()
            .any(|a| a.action == "provider.cli_install.started")
    );
}

#[tokio::test]
async fn every_peer_role_is_denied_cli_mutations_including_path_variants() {
    let t = setup();
    for role in [
        crate::PeerRole::Desktop,
        crate::PeerRole::Phone,
        crate::PeerRole::Node,
        crate::PeerRole::Host,
    ] {
        for path in [
            "/v1/providers/cli/install",
            "/v1/providers/cli/install/",
            "/v1/providers//cli/install",
            "/v1/providers/cli%2finstall",
            "/v1/providers/cli/install/00000000-0000-0000-0000-000000000000/decision",
            "/v1/providers/cli/install/00000000-0000-0000-0000-000000000000/decision/",
            "/v1/providers//cli/install/00000000-0000-0000-0000-000000000000/decision",
            "/v1/providers/cli%2Finstall/00000000-0000-0000-0000-000000000000%2Fdecision",
            "/v1/providers/cli/enable",
            "/v1/providers/cli%2Fenable/",
        ] {
            let mut req = Request::builder()
                .method(Method::POST)
                .uri(path)
                .header("content-type", "application/json")
                .body(Body::from(r#"{"id":"claude"}"#))
                .unwrap();
            req.extensions_mut().insert(crate::PeerIdentity {
                key: "peer".into(),
                role,
            });
            assert_eq!(
                crate::peer_router(t.state.clone())
                    .oneshot(req)
                    .await
                    .unwrap()
                    .status(),
                StatusCode::FORBIDDEN,
                "{role:?} {path}"
            );
        }
    }
    assert_eq!(
        t.state
            .storage()
            .list_audit(t.state.user_id())
            .unwrap()
            .len(),
        0
    );
}

#[test]
fn handler_owner_guard_cannot_be_granted_by_a_peer_role() {
    for role in [
        crate::PeerRole::Desktop,
        crate::PeerRole::Phone,
        crate::PeerRole::Node,
        crate::PeerRole::Host,
    ] {
        let peer = crate::PeerIdentity {
            key: "peer".into(),
            role,
        };
        assert!(crate::cli_engines::local_owner(&crate::live_view::Actor::peer(&peer)).is_err());
    }
}

#[tokio::test]
async fn audit_write_failure_refuses_install_before_scheduling_any_process() {
    let t = setup();
    let preview = call(
        &t,
        Method::POST,
        "/v1/providers/cli/install",
        Some(json!({"id":"opencode"})),
    )
    .await
    .json();
    let db = rusqlite::Connection::open(t.state.data_dir().join("bot.db")).unwrap();
    db.execute_batch(
        "CREATE TRIGGER refuse_cli_start BEFORE INSERT ON audit_log
        WHEN NEW.action = 'provider.cli_install.started'
        BEGIN SELECT RAISE(ABORT, 'fixture audit unavailable'); END;",
    )
    .unwrap();
    let path = format!(
        "/v1/providers/cli/install/{}/decision",
        preview["approval_id"].as_str().unwrap()
    );
    assert_eq!(
        call(&t, Method::POST, &path, Some(json!({"decision":"approve"})))
            .await
            .status,
        StatusCode::INTERNAL_SERVER_ERROR
    );
    let actions: Vec<_> = t
        .state
        .storage()
        .list_audit(t.state.user_id())
        .unwrap()
        .into_iter()
        .map(|row| row.action)
        .collect();
    assert_eq!(
        actions,
        [
            "provider.cli_install.requested",
            "provider.cli_install.decision"
        ]
    );
}

#[tokio::test]
async fn unauthenticated_bot_or_tool_cannot_request_or_decide_install() {
    let t = setup();
    for path in [
        "/v1/providers/cli/install",
        "/v1/providers/cli/enable",
        "/v1/providers/cli/install/00000000-0000-0000-0000-000000000000/decision",
    ] {
        let r = send(
            &t.app,
            Method::POST,
            path,
            Some(json!({"id":"claude"})),
            &[("x-actor", "local-owner"), ("x-initiator", "user")],
        )
        .await;
        assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    }
    assert_eq!(
        t.state
            .storage()
            .list_audit(t.state.user_id())
            .unwrap()
            .len(),
        0
    );
}

#[tokio::test]
async fn detected_engines_with_account_label_are_owner_only() {
    let t = setup();
    // The local owner still reads it.
    let own = call(&t, Method::GET, "/v1/providers/detected", None).await;
    assert_eq!(own.status, StatusCode::OK);
    for role in [
        crate::PeerRole::Desktop,
        crate::PeerRole::Phone,
        crate::PeerRole::Node,
        crate::PeerRole::Host,
    ] {
        for path in [
            "/v1/providers/detected",
            "/v1/providers/detected?refresh=1",
            "/v1/providers/detected/",
            "/v1/providers//detected",
            "/v1/providers%2Fdetected",
        ] {
            let mut req = Request::builder()
                .method(Method::GET)
                .uri(path)
                .body(Body::empty())
                .unwrap();
            req.extensions_mut().insert(crate::PeerIdentity {
                key: "peer".into(),
                role,
            });
            let status = crate::peer_router(t.state.clone())
                .oneshot(req)
                .await
                .unwrap()
                .status();
            assert_eq!(status, StatusCode::FORBIDDEN, "{role:?} {path}");
        }
    }
}

#[tokio::test]
async fn enabling_a_cli_returns_and_lists_its_registry_models() {
    let t = setup();
    let on = call(
        &t,
        Method::POST,
        "/v1/providers/cli/enable",
        Some(json!({"id":"claude"})),
    )
    .await;
    assert_eq!(on.status, StatusCode::OK);
    let body = on.json();
    let ids: Vec<&str> = body["models"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|m| m.as_str())
        .collect();
    assert!(ids.contains(&"sonnet") && ids.contains(&"opus"), "{ids:?}");
    assert!(
        body["model_details"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["display_name"] == "Claude Sonnet")
    );
    let list = call(&t, Method::GET, "/v1/providers", None).await.json();
    let claude = list["configured"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == "cli:claude")
        .unwrap();
    assert_eq!(claude["models"], body["models"]);
}

#[tokio::test]
async fn switching_an_engine_off_is_remembered_in_providers_toml() {
    let t = setup();
    let off = call(
        &t,
        Method::POST,
        "/v1/providers/cli/disable",
        Some(json!({ "id": "claude" })),
    )
    .await;
    assert_eq!(off.status, StatusCode::OK, "{:?}", off.json());
    let cfg = provider_catalog::ProviderConfig::load(&provider_catalog::config_path(
        t.state.storage().data_dir(),
    ))
    .unwrap();
    assert!(!cfg.get("cli:claude").unwrap().enabled);
    let list = call(&t, Method::GET, "/v1/providers/cli", None)
        .await
        .json();
    let claude = list
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["detected"]["id"] == "claude")
        .unwrap();
    assert_eq!(claude["user_disabled"], true);
    assert_eq!(claude["enabled"], false);
    // Unknown engines cannot be switched.
    let agy = call(
        &t,
        Method::POST,
        "/v1/providers/cli/disable",
        Some(json!({ "id": "unknown" })),
    )
    .await;
    assert_eq!(agy.status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn listing_engines_does_not_write_provider_configuration() {
    let t = setup();
    let path = provider_catalog::config_path(t.state.storage().data_dir());
    let before = std::fs::read(&path).ok();
    let response = call(&t, Method::GET, "/v1/providers/cli?refresh=1", None).await;
    assert_eq!(response.status, StatusCode::OK);
    assert_eq!(std::fs::read(&path).ok(), before);
}

#[tokio::test]
async fn enabling_an_engine_keeps_the_default_unless_asked() {
    let t = setup();
    let enable = |id: &'static str, make_default: bool| {
        let t = &t;
        async move {
            let r = call(
                t,
                Method::POST,
                "/v1/providers/cli/enable",
                Some(json!({ "id": id, "make_default": make_default })),
            )
            .await;
            assert_eq!(r.status, StatusCode::OK, "{:?}", r.json());
            r.json()
        }
    };
    let default_id = || {
        provider_catalog::ProviderConfig::load(&provider_catalog::config_path(
            t.state.storage().data_dir(),
        ))
        .unwrap()
        .effective_default()
        .map(|d| d.id.clone())
    };
    // The first enabled engine is the default because nothing else can be.
    assert_eq!(enable("cursor", false).await["is_default"], true);
    assert_eq!(default_id().as_deref(), Some("cli:cursor"));
    // Enabling another one does not move it, not even to the older "claude" entry.
    assert_eq!(enable("claude", false).await["is_default"], false);
    assert_eq!(default_id().as_deref(), Some("cli:cursor"));
    // Re-enabling the current default is a no-op for the default too.
    assert_eq!(enable("cursor", false).await["is_default"], true);
    // Only an explicit request changes it.
    assert_eq!(enable("claude", true).await["is_default"], true);
    assert_eq!(default_id().as_deref(), Some("cli:claude"));
    // An unknown extra field is still refused.
    let bad = call(
        &t,
        Method::POST,
        "/v1/providers/cli/enable",
        Some(json!({ "id": "claude", "default": true })),
    )
    .await;
    assert_eq!(bad.status, StatusCode::BAD_REQUEST);
}
