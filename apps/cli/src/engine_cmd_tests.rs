//! `bot bots add` / `bot bots engine` against a live daemon with a real owner gate.

use std::sync::Arc;

use agent_core::Providers;
use daemon_api::fake::FakeProvider;
use daemon_api::{AppState, DaemonConfig};
use storage::Storage;

use super::*;
use crate::client::{ExitError, OwnerAccess, TEST_OWNER_KEY};

const TOKEN: &str = "abcdefabcdefabcdefabcdefabcdefabcdefabcdefabcdefabcdefabcdefabcd";
const CODEX_PROFILE: &str =
    "[bot]\nid = \"t\"\nname = \"Coder\"\n[models]\nexecutor = \"cli:codex/default\"\n";
const PLAIN_PROFILE: &str =
    "[bot]\nid = \"p\"\nname = \"Plain\"\n[models]\nexecutor = \"fake/echo\"\n";

fn exit_of(e: &(dyn std::error::Error + 'static)) -> (i32, String) {
    e.downcast_ref::<ExitError>()
        .map_or((-1, e.to_string()), |x| (x.code, x.msg.clone()))
}

struct Daemon {
    dir: tempfile::TempDir,
    url: String,
}

impl Daemon {
    /// A daemon that knows the owner key, as `bot serve` in a terminal does.
    async fn start() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let storage = Arc::new(Storage::open(dir.path()).unwrap());
        let agent = crate::serve::build_agent(
            &storage,
            Providers::single(Arc::new(FakeProvider)),
            dir.path(),
            None,
        );
        let state = AppState::new(agent, storage, DaemonConfig::new(TOKEN)).unwrap();
        state.set_owner_key(TEST_OWNER_KEY.into());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(daemon_api::serve(listener, state, std::future::pending()));
        let daemon = Self { dir, url };
        // A bot may only name an engine that is switched on.
        daemon
            .client(Some(TEST_OWNER_KEY))
            .request(
                reqwest::Method::POST,
                "/v1/providers/cli/enable",
                Some(serde_json::json!({"id": "codex"})),
            )
            .await
            .unwrap();
        daemon
    }

    fn client(&self, key: Option<&str>) -> Client {
        Client::new(&self.url, TOKEN.to_owned())
            .with_owner_key(key.map(str::to_owned))
            .with_owner_access(if key.is_some() {
                OwnerAccess::Held
            } else {
                OwnerAccess::NoKeyFile
            })
    }

    fn profile(&self, text: &str) -> std::path::PathBuf {
        let path = self.dir.path().join("profile.toml");
        std::fs::write(&path, text).unwrap();
        path
    }
}

fn text(out: &[u8]) -> String {
    String::from_utf8_lossy(out).into_owned()
}

fn args<'a>(bot: &'a str, mode: Mode, workspace: Option<&'a str>, yes: bool) -> EngineArgs<'a> {
    EngineArgs {
        bot,
        mode,
        level: "ask",
        workspace,
        yes,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bots_add_sends_the_owner_key_for_a_profile_that_needs_it() {
    let d = Daemon::start().await;
    let file = d.profile(CODEX_PROFILE);
    let mut out = Vec::new();

    // Without the key a CLI-engine bot is refused, and the message is the true one.
    let err = crate::remote::bots_add(&d.client(None), &file, false, &mut out)
        .await
        .unwrap_err();
    let (code, msg) = exit_of(err.as_ref());
    assert_eq!(code, crate::client::exit::AUTH);
    assert!(msg.contains("no `owner-key` file"), "{msg}");

    // With the key held (same user, same data dir) the very same request succeeds.
    crate::remote::bots_add(&d.client(Some(TEST_OWNER_KEY)), &file, false, &mut out)
        .await
        .unwrap();
    assert!(text(&out).contains("bot created"), "{}", text(&out));
    // The key never reaches the output.
    assert!(!text(&out).contains(TEST_OWNER_KEY));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plain_profile_needs_no_key_and_a_wrong_key_is_named_as_such() {
    let d = Daemon::start().await;
    let mut out = Vec::new();
    crate::remote::bots_add(&d.client(None), &d.profile(PLAIN_PROFILE), false, &mut out)
        .await
        .unwrap();

    let wrong = "0".repeat(64);
    let err = crate::remote::bots_add(
        &d.client(Some(&wrong)),
        &d.profile(CODEX_PROFILE),
        false,
        &mut out,
    )
    .await
    .unwrap_err();
    let (code, msg) = exit_of(err.as_ref());
    assert_eq!(code, crate::client::exit::AUTH);
    // The daemon refused the key the file holds: the desktop-daemon explanation, not a lie
    // about the file being absent, and no key in the text.
    assert!(msg.contains("did not accept"), "{msg}");
    assert!(msg.contains("desktop app"), "{msg}");
    assert!(
        !msg.contains(&wrong) && !msg.contains(TEST_OWNER_KEY),
        "{msg}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn engine_native_explains_the_risk_and_needs_yes() {
    let d = Daemon::start().await;
    let c = d.client(Some(TEST_OWNER_KEY));
    let mut out = Vec::new();
    crate::remote::bots_add(&c, &d.profile(CODEX_PROFILE), false, &mut out)
        .await
        .unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let ws = workspace.path().display().to_string();

    // No --yes: nothing changes; the error carries the risk and the exact command.
    out.clear();
    let err = run(
        &c,
        &args("Coder", Mode::Native, Some(&ws), false),
        false,
        &mut out,
    )
    .await
    .unwrap_err();
    let (code, msg) = exit_of(err.as_ref());
    assert_eq!(code, crate::client::exit::REJECTED);
    assert!(
        msg.contains("Codex will run file and shell actions"),
        "{msg}"
    );
    assert!(msg.contains("Praxi does not see or control"), "{msg}");
    assert!(
        msg.contains(&format!(
            "bot bots engine Coder --mode native --workspace {ws} --yes"
        )),
        "{msg}"
    );
    assert_eq!(text(&out), "");
    let stored = c.request(Method::GET, "/v1/bots", None).await.unwrap();
    assert!(stored[0]["config"].get("engine").is_none(), "{stored}");

    // With --yes: the risk is printed, then the daemon applies native tools.
    run(
        &c,
        &args("Coder", Mode::Native, Some(&ws), true),
        false,
        &mut out,
    )
    .await
    .unwrap();
    let said = text(&out);
    assert!(
        said.contains("Codex will run file and shell actions"),
        "{said}"
    );
    assert!(said.contains("now runs its own tools"), "{said}");
    let stored = c.request(Method::GET, "/v1/bots", None).await.unwrap();
    assert_eq!(stored[0]["config"]["engine"]["mode"], "native_tools");
    assert_eq!(stored[0]["config"]["engine"]["approval_level"], "ask");

    // Back to governed needs no confirmation.
    out.clear();
    run(
        &c,
        &args("Coder", Mode::Governed, None, false),
        false,
        &mut out,
    )
    .await
    .unwrap();
    assert!(
        text(&out).contains("Praxi runs files and shell"),
        "{}",
        text(&out)
    );
    let stored = c.request(Method::GET, "/v1/bots", None).await.unwrap();
    assert!(
        stored[0]["config"]["engine"].is_null()
            || stored[0]["config"]["engine"]["mode"] == "praxi_governed",
        "{stored}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn full_access_is_named_in_the_risk_and_the_engine_needs_the_owner_key() {
    let d = Daemon::start().await;
    let owner = d.client(Some(TEST_OWNER_KEY));
    let mut out = Vec::new();
    crate::remote::bots_add(&owner, &d.profile(CODEX_PROFILE), false, &mut out)
        .await
        .unwrap();
    let ws = tempfile::tempdir().unwrap();
    let ws = ws.path().display().to_string();
    let mut full = args("Coder", Mode::Native, Some(&ws), false);
    full.level = "full";
    let err = run(&owner, &full, false, &mut out).await.unwrap_err();
    let (_, msg) = exit_of(err.as_ref());
    assert!(msg.contains("will not ask before changing files"), "{msg}");
    assert!(msg.contains("--level full"), "{msg}");

    // A client without the key (a token holder) is refused by the daemon, never helped.
    full.yes = true;
    let err = run(&d.client(None), &full, false, &mut out)
        .await
        .unwrap_err();
    let (code, msg) = exit_of(err.as_ref());
    assert_eq!(code, crate::client::exit::AUTH);
    assert!(msg.contains("owner authorization required"), "{msg}");
    let stored = owner.request(Method::GET, "/v1/bots", None).await.unwrap();
    assert!(stored[0]["config"].get("engine").is_none(), "{stored}");

    // The owner applies it with --yes.
    run(&owner, &full, false, &mut out).await.unwrap();
    let stored = owner.request(Method::GET, "/v1/bots", None).await.unwrap();
    assert_eq!(stored[0]["config"]["engine"]["approval_level"], "full");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_bot_without_a_cli_model_cannot_go_native_and_an_unknown_bot_is_not_found() {
    let d = Daemon::start().await;
    let c = d.client(Some(TEST_OWNER_KEY));
    let mut out = Vec::new();
    crate::remote::bots_add(&c, &d.profile(PLAIN_PROFILE), false, &mut out)
        .await
        .unwrap();
    let err = run(
        &c,
        &args("Plain", Mode::Native, None, true),
        false,
        &mut out,
    )
    .await
    .unwrap_err();
    let (code, msg) = exit_of(err.as_ref());
    assert_eq!(code, crate::client::exit::REJECTED);
    assert!(msg.contains("coding CLI model"), "{msg}");
    let err = run(
        &c,
        &args("nobody", Mode::Governed, None, false),
        false,
        &mut out,
    )
    .await
    .unwrap_err();
    assert_eq!(exit_of(err.as_ref()).0, crate::client::exit::NOT_FOUND);
}

#[test]
fn the_cli_names_come_from_the_executor_model() {
    assert_eq!(cli_name("cli:codex/default").as_deref(), Some("Codex"));
    assert_eq!(
        cli_name("cli:claude/sonnet").as_deref(),
        Some("Claude Code")
    );
    assert_eq!(cli_name("fake/echo"), None);
    assert_eq!(cli_name(""), None);
}
