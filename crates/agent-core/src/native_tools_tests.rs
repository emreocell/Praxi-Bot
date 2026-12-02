//! A coding CLI's own tools (native-tools mode) are judged against the bot's permission preset
//! like every governed call: read-only refuses every change, Ask raises a card, the floors hold at
//! every level, an approved card is audited, and a refusal carries its reason. The CLI side (which
//! launch each engine gets, and that its edits and commands reach Praxi) is tested with fake engine
//! transcripts in `cli-provider/tests/native_tests.rs`.

use cli_provider::{ApprovalLevel, Driver, runtime::NativeVerdict};
use protocol::Event;
use serde_json::{Value, json};

use crate::full_lane_tests::{Start, native, native_host, native_outcome};

const READ_ONLY: &str = "[permissions]\npreset = \"read-only\"\n";
const ASK: &str = "[permissions]\npreset = \"approve-destructive\"\n";
const DRAFT: &str = "[permissions]\npreset = \"read-and-draft\"\n";
const FULL: &str = "[permissions]\npreset = \"full\"\n";

/// The requests the three engines of the alpha.10 report forward: Cursor's edit tool, Codex's
/// `apply_patch` (as `codex_card` builds it) and a shell command.
fn engine_requests(
    full_access: bool,
) -> Vec<(&'static str, cli_provider::runtime::NativePermission)> {
    let mut requests = vec![
        (
            "cursor edit",
            native("edit", "Edit `ro.txt`", json!({"path": "ro.txt"})),
        ),
        (
            "codex apply_patch",
            native(
                "edit",
                "edit",
                json!({"changes": [{"path": "ro.txt", "kind": {"type": "add"}, "diff": "R"}],
                    "grantRoot": null, "reason": null}),
            ),
        ),
        (
            "shell",
            native("shell", "shell echo hi", json!({"command": "echo hi"})),
        ),
    ];
    for (_, request) in &mut requests {
        request.full_access = full_access;
    }
    requests
}

fn audited(env: &crate::tests::Env, host: &crate::cli::Host, action: &str, reason: &str) -> bool {
    env.storage
        .list_audit_for_run(env.user, host.run.id)
        .unwrap()
        .iter()
        .any(|row| row.action == action && row.detail["reason"] == reason)
}

/// Read-only: every change is refused without a card, at every engine level. Ask and
/// read-and-draft: a card, unless the owner put the ENGINE on Full access (audited). Full preset:
/// the owner's lane runs it (audited).
#[tokio::test]
async fn every_preset_judges_the_clis_own_edits_and_commands() {
    for full_access in [false, true] {
        for (preset, expected) in [
            (READ_ONLY, Ok(false)),
            (ASK, if full_access { Ok(true) } else { Err(()) }),
            (DRAFT, if full_access { Ok(true) } else { Err(()) }),
            (FULL, Ok(true)),
        ] {
            for (what, request) in engine_requests(full_access) {
                let (env, lp, host, mut rx) = native_host(Start::Owner, preset).await;
                assert_eq!(
                    native_outcome(&lp, &env, &host, &mut rx, request).await,
                    expected,
                    "{preset:?} / {what} / engine full: {full_access}"
                );
                if preset != FULL && full_access && expected == Ok(true) {
                    assert!(
                        audited(&env, &host, "approval.auto_allowed", "engine.full.native"),
                        "{preset:?} / {what}: the engine's waiver was not audited"
                    );
                }
            }
        }
    }
}

/// The engine's Full level waives the card, never a floor: a payment and the never-list still
/// raise one, and the bot's own deny still refuses.
#[tokio::test]
async fn the_engines_full_level_keeps_the_floors_and_the_bots_deny() {
    for (what, input) in [
        ("never-list", json!({"command": "rm -rf /"})),
        (
            "payment",
            json!({"command": "stripe charges create --amount 5"}),
        ),
    ] {
        let mut request = native("shell", "x", input);
        request.full_access = true;
        let (env, lp, host, mut rx) = native_host(Start::Owner, ASK).await;
        assert_eq!(
            native_outcome(&lp, &env, &host, &mut rx, request).await,
            Err(()),
            "{what}: no card at the engine's Full level"
        );
    }
    let shell_denied = "[permissions]\npreset = \"full\"\n[permissions.categories]\nshell = { level = { level = \"deny\" } }\n";
    let mut request = native("edit", "Edit `a.txt`", json!({"path": "a.txt"}));
    request.full_access = true;
    let (env, lp, host, mut rx) = native_host(Start::Owner, shell_denied).await;
    assert_eq!(
        native_outcome(&lp, &env, &host, &mut rx, request).await,
        Ok(false)
    );
}

/// The owner's answer to a native card: approve (once) or deny with a reason.
async fn answer_card(
    lp: &crate::AgentLoop,
    env: &crate::tests::Env,
    host: &crate::cli::Host,
    rx: &mut tokio::sync::broadcast::Receiver<crate::StreamItem>,
    approve: bool,
) -> NativeVerdict {
    let ask = host.native_permission(native("shell", "x", json!({"command": "touch a.txt"})));
    tokio::pin!(ask);
    loop {
        tokio::select! {
            verdict = &mut ask => return verdict,
            item = rx.recv() => {
                if let Event::ApprovalNeeded(card) = item.expect("stream open").envelope.event {
                    if approve {
                        lp.approve(card.call_id, crate::ApprovalScope::Once, env.user).unwrap();
                    } else {
                        lp.deny(card.call_id, env.user, Some("not in this folder".into()))
                            .unwrap();
                    }
                }
            }
        }
    }
}

/// An approved native card is committed and audited (`approval.approved`), like every governed
/// call; a denial keeps the owner's reason for the model.
#[tokio::test]
async fn an_approved_native_card_is_audited_and_a_refusal_carries_the_reason() {
    let (env, lp, host, mut rx) = native_host(Start::Owner, ASK).await;
    assert_eq!(
        answer_card(&lp, &env, &host, &mut rx, true).await,
        NativeVerdict::allow()
    );
    let audit = env
        .storage
        .list_audit_for_run(env.user, host.run.id)
        .unwrap();
    assert!(
        audit.iter().any(
            |row| row.action == "approval.approved" && row.detail["tool"] == "cli.native.shell"
        ),
        "no approval.approved row: {:?}",
        audit.iter().map(|r| &r.action).collect::<Vec<_>>()
    );
    let verdict = answer_card(&lp, &env, &host, &mut rx, false).await;
    assert!(!verdict.allow);
    assert_eq!(verdict.reason.as_deref(), Some("not in this folder"));
    // A deny by the bot's own policy tells the model why, too.
    let (env, lp, host, mut rx) = native_host(Start::Owner, READ_ONLY).await;
    let _ = (&env, &lp, &mut rx);
    let verdict = host
        .native_permission(native("edit", "Edit `ro.txt`", json!({"path": "ro.txt"})))
        .await;
    assert!(!verdict.allow);
    assert!(
        verdict
            .reason
            .is_some_and(|r| r.contains("permission settings"))
    );
}

fn engine(level: ApprovalLevel, workspace: &std::path::Path) -> crate::profile::EngineSettings {
    crate::profile::EngineSettings {
        mode: cli_provider::EngineMode::NativeTools,
        approval_level: level,
        workspace: Some(workspace.display().to_string()),
        consent: crate::profile::EngineConsent {
            native_tools_at_ms: Some(1),
            full_access_at_ms: Some(1),
        },
    }
}

fn turn() -> cli_provider::runtime::Turn {
    cli_provider::runtime::Turn {
        prompt: String::new(),
        system: String::new(),
        model: None,
        tools: vec![],
    }
}

/// Fail closed at every turn: a read-only bot gets the CLI's read-only launch or no launch, and a
/// level the CLI cannot be held to (Cursor below Auto) is refused with a message that says so.
#[tokio::test]
async fn a_turn_starts_only_a_launch_that_keeps_the_bots_preset() {
    let workspace = tempfile::tempdir().unwrap();
    for (preset, denied) in [
        (READ_ONLY, true),
        (ASK, false),
        (DRAFT, false),
        (FULL, false),
        (
            "[permissions.categories]\nfs = { level = { level = \"deny\" } }\n",
            true,
        ),
    ] {
        let (_env, lp, host, _rx) = native_host(Start::Owner, preset).await;
        let ctx = lp.sh.ctx(&host.run).unwrap();
        assert_eq!(lp.sh.native_changes_denied(&ctx), denied, "{preset:?}");
        let exec = crate::exec::TurnExecutor { sh: lp.sh.clone() };
        for level in ApprovalLevel::ALL {
            for driver in [
                Driver::Cursor,
                Driver::Codex,
                Driver::Claude,
                Driver::Copilot,
            ] {
                let result =
                    exec.native_turn(&ctx, &engine(level, workspace.path()), driver, turn());
                let has_read_only = cli_provider::read_only_plan(driver).is_some();
                let held = cli_provider::level_plan(driver, level).enforced;
                match result {
                    Ok(nt) => {
                        assert_eq!(nt.read_only, denied, "{preset:?} {driver:?} {level:?}");
                        assert!(if denied { has_read_only } else { held });
                    }
                    Err(e) => {
                        let text = e.0;
                        if denied {
                            assert!(!has_read_only, "{driver:?}: {text}");
                            assert!(text.contains("native_tools_read_only"), "{text}");
                        } else {
                            assert!(!held, "{driver:?} {level:?}: {text}");
                            assert!(text.contains("native_level_unenforceable"), "{text}");
                        }
                    }
                }
            }
        }
        // The alpha.10 case: Cursor at Ask is never started for a bot that may change files.
        if !denied {
            assert!(
                exec.native_turn(
                    &ctx,
                    &engine(ApprovalLevel::Ask, workspace.path()),
                    Driver::Cursor,
                    turn()
                )
                .is_err()
            );
        }
    }
}

/// The model of a native-tools bot is told the engine's folder, not the bot's default workspace.
#[tokio::test]
async fn a_native_bot_is_told_its_engine_folder() {
    let (env, lp, _host, _rx) = native_host(Start::Owner, ASK).await;
    let workspace = tempfile::tempdir().unwrap();
    let mut profile = crate::tests::profile(ASK);
    profile.models.executor = "cli:cursor/composer".into();
    profile.engine = engine(ApprovalLevel::Auto, workspace.path());
    let note = lp.sh.workspace_note(&profile, env.bot).unwrap();
    assert!(
        note.contains(&workspace.path().display().to_string()),
        "{note}"
    );
    // The same bot on Praxi's own tools (or an API model) keeps the default folder sentence.
    profile.engine = crate::profile::EngineSettings::default();
    let governed: Option<Value> = lp.sh.workspace_note(&profile, env.bot).map(Value::from);
    assert!(
        governed
            .as_ref()
            .and_then(Value::as_str)
            .is_none_or(|n| !n.contains(&workspace.path().display().to_string()))
    );
    profile.engine = engine(ApprovalLevel::Auto, workspace.path());
    profile.models.executor = "fake/m".into();
    assert!(
        lp.sh
            .workspace_note(&profile, env.bot)
            .is_none_or(|n| !n.contains(&workspace.path().display().to_string()))
    );
}
