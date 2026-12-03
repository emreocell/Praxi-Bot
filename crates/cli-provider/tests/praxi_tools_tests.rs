//! Praxi's own tools in native-tools sessions, against the hermetic fake CLI: every engine
//! gets the per-turn bridge, a call reaches Praxi's gate (the `TurnHost`) and its answer comes
//! back, a turn cannot use another turn's bridge or capability, and an ended or cancelled turn
//! leaves nothing listening.
use async_trait::async_trait;
use cli_provider::{
    ApprovalLevel, Driver, PathEnv,
    runtime::{CliError, NativePermission, NativeTurn, ToolReply, Turn, TurnHost, run_native_turn},
};
use parking_lot::Mutex;
use serde_json::{Value, json};
use std::{
    io::{Read, Write},
    path::Path,
    sync::Arc,
    time::Duration,
};
use tokio_util::sync::CancellationToken;
use tool_registry::{Effect, PermissionCategory, ToolSpec};

mod common;

/// Stands in for Praxi's gate: records what reached it.
struct Gate {
    /// What `approve` (the permission engine's verdict for a Praxi tool) answers.
    allow: bool,
    approvals: Mutex<Vec<(String, Value)>>,
    calls: Mutex<Vec<(String, Value)>>,
    native: Mutex<Vec<NativePermission>>,
    text: Mutex<String>,
}
impl Gate {
    fn new(allow: bool) -> Arc<Self> {
        Arc::new(Self {
            allow,
            approvals: Mutex::new(Vec::new()),
            calls: Mutex::new(Vec::new()),
            native: Mutex::new(Vec::new()),
            text: Mutex::new(String::new()),
        })
    }
}
#[async_trait]
impl TurnHost for Gate {
    fn text(&self, t: &str) {
        self.text.lock().push_str(t);
    }
    async fn call(&self, name: &str, input: Value) -> ToolReply {
        self.calls.lock().push((name.to_owned(), input));
        ToolReply {
            text: format!("gate ran {name}"),
            is_error: false,
        }
    }
    async fn approve(&self, name: &str, input: Value) -> bool {
        self.approvals.lock().push((name.to_owned(), input));
        self.allow
    }
    async fn permission(&self, request: NativePermission) -> bool {
        self.native.lock().push(request);
        false
    }
}

fn spec(name: &str) -> ToolSpec {
    ToolSpec {
        name: name.into(),
        description: format!("{name} for tests"),
        input_schema: json!({"type":"object","properties":{"q":{"type":"string"}}}),
        effect: Effect::Read,
        category: PermissionCategory::Browser,
        platforms: vec![],
        content: tool_registry::ContentClass::none(),
    }
}

fn turn() -> Turn {
    Turn {
        prompt: "private prompt".into(),
        system: "private system".into(),
        model: None,
        tools: vec![spec("praxi_probe"), spec("mcp.server.tool")],
    }
}

/// A `fixture` executable on a sealed PATH (its log folder) and a workspace folder.
fn setup(driver: Driver, mode: &str) -> (tempfile::TempDir, tempfile::TempDir, PathEnv) {
    let binary = Path::new(env!("CARGO_BIN_EXE_native-cli-fixture"));
    let dir = common::fixture_dir(binary);
    common::install_binary(
        binary,
        &dir.path()
            .join(format!("fixture{}", std::env::consts::EXE_SUFFIX)),
    );
    let mut env = PathEnv::for_test(dir.path().into())
        .with_env_var("FAKE_LOG", dir.path().display().to_string())
        .with_env_var("FAKE_MODE", mode);
    if driver == Driver::Vibe {
        env = env.with_env_var("FAKE_DRIVER", "vibe");
    }
    (dir, tempfile::tempdir().unwrap(), env)
}

fn level(driver: Driver) -> ApprovalLevel {
    let offered: Vec<_> = ApprovalLevel::ALL
        .into_iter()
        .filter(|l| cli_provider::level_plan(driver, *l).offered)
        .collect();
    if offered.contains(&ApprovalLevel::Ask) {
        ApprovalLevel::Ask
    } else {
        offered[0]
    }
}

fn native_turn(driver: Driver, workspace: &Path) -> NativeTurn {
    NativeTurn {
        turn: turn(),
        driver,
        level: level(driver),
        workspace: workspace.to_owned(),
    }
}

fn log(dir: &tempfile::TempDir, name: &str) -> String {
    std::fs::read_to_string(dir.path().join(name))
        .unwrap_or_else(|_| panic!("{name} not logged in {}", dir.path().display()))
}

fn bridge(dir: &tempfile::TempDir) -> (String, String) {
    let v: Value = serde_json::from_str(&log(dir, "bridge")).unwrap();
    (
        v["url"].as_str().unwrap().to_owned(),
        v["auth"].as_str().unwrap().to_owned(),
    )
}

/// Status line of a bridge request from this test process, or `refused`.
fn status(url: &str, auth: &str) -> String {
    let address = url
        .strip_prefix("http://")
        .unwrap()
        .split('/')
        .next()
        .unwrap()
        .to_owned();
    let Ok(mut stream) = std::net::TcpStream::connect(&address) else {
        return "refused".into();
    };
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let body = json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}).to_string();
    let _ = write!(
        stream,
        "POST /mcp HTTP/1.1\r\nHost: {address}\r\nAuthorization: {auth}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let mut out = String::new();
    let _ = stream.read_to_string(&mut out);
    out.lines().next().unwrap_or("closed").to_owned()
}

/// Nothing listens on an ended turn's bridge (the listener closes right after the turn).
async fn assert_revoked(url: &str, auth: &str, what: &str) {
    let mut last = String::new();
    for _ in 0..100 {
        let (url, auth) = (url.to_owned(), auth.to_owned());
        last = tokio::task::spawn_blocking(move || status(&url, &auth))
            .await
            .unwrap();
        if last == "refused" {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("{what}: the bridge still answers after the turn: {last}");
}

#[tokio::test]
async fn every_engine_gets_praxi_tools_and_each_call_goes_through_the_gate() {
    for driver in Driver::all() {
        for allow in [true, false] {
            let id = format!("{} (gate allows: {allow})", driver.id());
            let (dir, workspace, env) = setup(driver, "praxi-call");
            let gate = Gate::new(allow);
            tokio::time::timeout(
                Duration::from_secs(30),
                run_native_turn(
                    "fixture",
                    &env,
                    native_turn(driver, workspace.path()),
                    gate.clone(),
                    CancellationToken::new(),
                ),
            )
            .await
            .unwrap_or_else(|_| panic!("{id}: timed out"))
            .unwrap_or_else(|e| panic!("{id}: failed: {e:?}"));
            // Exactly this turn's tools, a plain name under its own name.
            let listed = log(&dir, "praxi_tools");
            // Claude also gets `approve`, its permission prompt for its own tools.
            let listed: Vec<&str> = listed
                .lines()
                .filter(|n| driver != Driver::Claude || *n != "approve")
                .collect();
            assert_eq!(listed.len(), 2, "{id}: {listed:?}");
            assert!(listed.contains(&"praxi_probe"), "{id}: {listed:?}");
            assert!(
                listed
                    .iter()
                    .all(|n| *n == "praxi_probe" || n.starts_with("t_")),
                "{id}: {listed:?}"
            );
            let args = json!({"q":"hello"});
            let probe = ("praxi_probe".to_owned(), args.clone());
            if driver == Driver::Claude {
                // Claude calls Praxi's tool directly; Praxi's gate decides inside the call.
                assert!(gate.approvals.lock().is_empty(), "{id}");
                assert_eq!(*gate.calls.lock(), vec![probe], "{id}");
            } else {
                // Codex and ACP agents ask first; the question goes to Praxi's permission
                // engine for that Praxi tool, never to a card for the CLI's own tools.
                assert_eq!(*gate.approvals.lock(), vec![probe.clone()], "{id}");
                let answer = log(&dir, "praxi_permission_answer");
                let calls = gate.calls.lock().clone();
                if allow {
                    assert_eq!(calls, vec![probe], "{id}");
                    // Never a remembered grant.
                    assert!(!answer.contains("always"), "{id}: {answer}");
                } else {
                    assert!(calls.is_empty(), "{id}: {calls:?}");
                    assert!(
                        answer.contains("\"no\"") || answer.contains("decline"),
                        "{id}: {answer}"
                    );
                }
            }
            if gate.calls.lock().len() == 1 {
                let reply: Value = serde_json::from_str(&log(&dir, "praxi_tool_reply")).unwrap();
                assert_eq!(reply["isError"], false, "{id}");
                assert_eq!(reply["content"][0]["text"], "gate ran praxi_probe", "{id}");
            }
            if driver.transport() == cli_provider::levels::Transport::Acp {
                // The agent's own `execute` request is a native card even when it carries the
                // structure of a Praxi call (Full answers it without a card).
                let native = gate.native.lock();
                if level(driver) == ApprovalLevel::Full {
                    assert!(native.is_empty(), "{id}");
                } else {
                    assert_eq!(native.len(), 1, "{id}");
                    assert_eq!(native[0].tool, "execute", "{id}");
                }
            }
            if driver == Driver::Codex {
                // A tool of a server from the user's own Codex settings is a card for the CLI's
                // action (declined here), never Praxi's verdict for a Praxi tool.
                let native = gate.native.lock();
                assert_eq!(native.len(), 1, "{id}");
                assert_eq!(native[0].tool, "mcp", "{id}");
                assert_eq!(native[0].input["server"], "user-server", "{id}");
                assert!(log(&dir, "other_server_answer").contains("decline"), "{id}");
                // A form that is not a tool approval is declined without asking anyone.
                assert!(log(&dir, "form_answer").contains("decline"), "{id}");
                assert_eq!(gate.approvals.lock().len(), 1, "{id}");
            }
            assert!(gate.text.lock().contains("praxi done"), "{id}");
        }
    }
}

/// Codex before 0.17x asked with `item/mcpToolCall/requestApproval`: the same gate decides.
#[tokio::test]
async fn codex_request_approval_for_a_praxi_tool_goes_to_the_gate() {
    for allow in [true, false] {
        let (dir, workspace, env) = setup(Driver::Codex, "praxi-call");
        let env = env.with_env_var("FAKE_CODEX_ASK", "request-approval");
        let gate = Gate::new(allow);
        tokio::time::timeout(
            Duration::from_secs(30),
            run_native_turn(
                "fixture",
                &env,
                native_turn(Driver::Codex, workspace.path()),
                gate.clone(),
                CancellationToken::new(),
            ),
        )
        .await
        .expect("timed out")
        .expect("turn failed");
        let probe = ("praxi_probe".to_owned(), json!({"q":"hello"}));
        assert_eq!(*gate.approvals.lock(), vec![probe.clone()]);
        let answer = log(&dir, "praxi_permission_answer");
        if allow {
            assert!(answer.contains("accept"), "{answer}");
            assert_eq!(*gate.calls.lock(), vec![probe]);
        } else {
            assert!(answer.contains("decline"), "{answer}");
            assert!(gate.calls.lock().is_empty());
        }
        assert!(gate.native.lock().is_empty());
    }
}

/// Turn A holds its session open; turn B (another bot's turn) tries A's bridge with A's
/// capability, and its own bridge with A's capability. Neither reaches a gate. Then A ends
/// (or is cancelled) and its bridge is gone.
#[tokio::test]
async fn a_turn_cannot_use_another_turns_bridge_and_ended_turns_revoke_it() {
    for driver in [Driver::Cursor, Driver::Codex, Driver::Claude, Driver::Agy] {
        for cancel in [false, true] {
            let id = format!("{} (cancelled: {cancel})", driver.id());
            let (dir_a, workspace_a, env_a) = setup(driver, "praxi-hold");
            let gate_a = Gate::new(true);
            let stop = CancellationToken::new();
            let a = {
                let (env, nt, gate, stop) = (
                    env_a.clone(),
                    native_turn(driver, workspace_a.path()),
                    gate_a.clone(),
                    stop.clone(),
                );
                tokio::spawn(async move { run_native_turn("fixture", &env, nt, gate, stop).await })
            };
            // A has listed and called its own tool once it is holding.
            let held = dir_a.path().join("praxi_tool_reply");
            for _ in 0..600 {
                if held.exists() && dir_a.path().join("bridge").exists() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            assert!(held.exists(), "{id}: turn A did not reach its hold");
            let (url_a, auth_a) = bridge(&dir_a);

            let (dir_b, workspace_b, env_b) = setup(driver, "praxi-call");
            let env_b = env_b.with_env_var(
                "FAKE_OTHER_BRIDGE",
                dir_a.path().join("bridge").display().to_string(),
            );
            let gate_b = Gate::new(true);
            tokio::time::timeout(
                Duration::from_secs(30),
                run_native_turn(
                    "fixture",
                    &env_b,
                    native_turn(driver, workspace_b.path()),
                    gate_b.clone(),
                    CancellationToken::new(),
                ),
            )
            .await
            .unwrap_or_else(|_| panic!("{id}: turn B timed out"))
            .unwrap_or_else(|e| panic!("{id}: turn B failed: {e:?}"));
            let other = log(&dir_b, "cross_other_url");
            let own = log(&dir_b, "cross_own_url");
            assert!(
                !other.contains(" 200") && !other.contains(" 202"),
                "{id}: B used A's bridge: {other}"
            );
            assert!(own.starts_with("HTTP/1.1 401"), "{id}: {own}");
            // Only each turn's own call reached its own gate.
            assert_eq!(gate_a.calls.lock().len(), 1, "{id}");
            assert_eq!(gate_b.calls.lock().len(), 1, "{id}");
            // A from a process outside its tree, with its own capability: refused.
            let (u, a2) = (url_a.clone(), auth_a.clone());
            let outside = tokio::task::spawn_blocking(move || status(&u, &a2))
                .await
                .unwrap();
            assert!(outside.starts_with("HTTP/1.1 403"), "{id}: {outside}");

            let result = if cancel {
                stop.cancel();
                tokio::time::timeout(Duration::from_secs(30), a)
                    .await
                    .unwrap()
                    .unwrap()
            } else {
                std::fs::write(dir_a.path().join("release"), "").unwrap();
                tokio::time::timeout(Duration::from_secs(30), a)
                    .await
                    .unwrap()
                    .unwrap()
            };
            if cancel {
                assert_eq!(result.unwrap_err(), CliError::Cancelled, "{id}");
            } else {
                result.unwrap_or_else(|e| panic!("{id}: turn A failed: {e:?}"));
            }
            assert_revoked(&url_a, &auth_a, &id).await;
            let (url_b, auth_b) = bridge(&dir_b);
            assert_revoked(&url_b, &auth_b, &id).await;
            assert_eq!(gate_a.calls.lock().len(), 1, "{id}");
        }
    }
}

/// A CLI that makes itself non-dumpable (Cursor's `agent` does) hides its descriptors, so the
/// bridge cannot see which process holds the socket. An execute-only copy of the fixture runs
/// the same way (the kernel marks a process non-dumpable when its program is not readable).
/// Such a connection is accepted only where the capability never left Praxi and the child's
/// stdin (ACP, Codex); Claude's capability is in a sidecar file, so it is refused there.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_hidden_cli_reaches_the_bridge_only_when_the_capability_never_touched_disk() {
    use std::os::unix::fs::PermissionsExt as _;
    for driver in [Driver::Cursor, Driver::Codex, Driver::Claude] {
        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join("fixture");
        std::fs::copy(env!("CARGO_BIN_EXE_native-cli-fixture"), &program).unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o111)).unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let env = PathEnv::for_test(dir.path().into())
            .with_env_var("FAKE_LOG", dir.path().display().to_string())
            .with_env_var("FAKE_MODE", "praxi-call");
        let gate = Gate::new(true);
        // A concurrent test may still hold the copy's write handle in a forked child.
        let mut result = Err(CliError::Io);
        for _ in 0..20 {
            result = tokio::time::timeout(
                Duration::from_secs(30),
                run_native_turn(
                    "fixture",
                    &env,
                    native_turn(driver, workspace.path()),
                    gate.clone(),
                    CancellationToken::new(),
                ),
            )
            .await
            .unwrap();
            if !matches!(result, Err(CliError::Io)) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        if driver == Driver::Claude {
            assert!(result.is_err(), "claude: {result:?}");
            assert!(gate.calls.lock().is_empty(), "claude reached the gate");
            assert!(!dir.path().join("praxi_tools").exists());
        } else {
            result.unwrap_or_else(|e| panic!("{}: {e:?}", driver.id()));
            assert_eq!(gate.calls.lock().len(), 1, "{}", driver.id());
        }
    }
}
