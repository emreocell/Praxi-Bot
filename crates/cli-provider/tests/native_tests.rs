//! Native-tools sessions against the hermetic fake CLI: one run per dialect family.
use async_trait::async_trait;
use cli_provider::{
    ApprovalLevel, Driver, PathEnv,
    runtime::{
        NativePermission, NativeQuestion, NativeTurn, NativeVerdict, ToolReply, Turn, TurnHost,
        run_native_turn,
    },
};
use parking_lot::Mutex;
use serde_json::{Value, json};
use std::{path::Path, sync::Arc, time::Duration};
use tokio_util::sync::CancellationToken;
use tool_registry::{Effect, PermissionCategory, ToolSpec};

mod common;

struct Host {
    allow: bool,
    /// What the person chooses for a question (`None`: nobody chose).
    choose: Option<usize>,
    questions: Mutex<Vec<NativeQuestion>>,
    permissions: Mutex<Vec<NativePermission>>,
    text: Mutex<String>,
}
#[async_trait]
impl TurnHost for Host {
    fn text(&self, t: &str) {
        self.text.lock().push_str(t);
    }
    async fn call(&self, _: &str, _: Value) -> ToolReply {
        panic!("no Praxi tool is called in this test")
    }
    async fn approve(&self, _: &str, _: Value) -> bool {
        panic!("no Praxi tool approval in this test")
    }
    async fn permission(&self, request: NativePermission) -> NativeVerdict {
        self.permissions.lock().push(request);
        NativeVerdict {
            allow: self.allow,
            reason: None,
        }
    }
    async fn question(&self, request: NativeQuestion) -> Option<usize> {
        self.questions.lock().push(request);
        self.choose
    }
}

fn turn() -> Turn {
    Turn {
        prompt: "private prompt".into(),
        system: "private system".into(),
        model: None,
        tools: vec![ToolSpec {
            name: "known.tool".into(),
            description: "known".into(),
            input_schema: json!({"type":"object"}),
            effect: Effect::Read,
            category: PermissionCategory::Fs,
            platforms: vec![],
            content: tool_registry::ContentClass::none(),
        }],
    }
}

/// A `fixture` executable on a sealed PATH, a log folder and a workspace folder.
fn setup() -> (tempfile::TempDir, tempfile::TempDir, PathEnv) {
    let binary = Path::new(env!("CARGO_BIN_EXE_native-cli-fixture"));
    let dir = common::fixture_dir(binary);
    common::install_binary(
        binary,
        &dir.path()
            .join(format!("fixture{}", std::env::consts::EXE_SUFFIX)),
    );
    let env = PathEnv::for_test(dir.path().into())
        .with_env_var("FAKE_LOG", dir.path().display().to_string())
        .with_env_var("API_KEY", "SENTINEL_ENV_KEY")
        .with_env_var("MY_TOKEN", "SENTINEL_ENV_TOKEN");
    (dir, tempfile::tempdir().unwrap(), env)
}

async fn run(
    driver: Driver,
    level: ApprovalLevel,
    allow: bool,
) -> (tempfile::TempDir, tempfile::TempDir, Arc<Host>) {
    let (dir, workspace, env) = setup();
    let host = Arc::new(Host {
        allow,
        choose: None,
        questions: Mutex::new(Vec::new()),
        permissions: Mutex::new(Vec::new()),
        text: Mutex::new(String::new()),
    });
    let nt = NativeTurn {
        turn: turn(),
        driver,
        level,
        read_only: false,
        workspace: workspace.path().to_owned(),
    };
    tokio::time::timeout(
        Duration::from_secs(30),
        run_native_turn("fixture", &env, nt, host.clone(), CancellationToken::new()),
    )
    .await
    .expect("native turn timed out")
    .expect("native turn failed");
    (dir, workspace, host)
}

fn log(dir: &tempfile::TempDir, name: &str) -> String {
    std::fs::read_to_string(dir.path().join(name)).unwrap_or_else(|_| panic!("{name} not logged"))
}

fn same_dir(logged: &str, expected: &Path) -> bool {
    std::fs::canonicalize(logged).unwrap() == std::fs::canonicalize(expected).unwrap()
}

#[tokio::test]
async fn claude_stream_json_runs_in_workspace_with_its_own_tools() {
    for allow in [true, false] {
        let (dir, workspace, host) = run(Driver::Claude, ApprovalLevel::AcceptEdits, allow).await;
        let argv = log(&dir, "argv");
        let flags: Vec<&str> = argv.lines().collect();
        let at = |flag: &str| flags.iter().position(|a| *a == flag).map(|i| flags[i + 1]);
        // The CLI's own tools stay on: no `--tools ""`, mode from the bot's level.
        assert!(!flags.contains(&"--tools"));
        assert_eq!(at("--permission-mode"), Some("acceptEdits"));
        assert_eq!(at("--permission-prompt-tool"), Some("mcp__praxi__approve"));
        assert!(!argv.contains("private prompt"));
        assert!(same_dir(&log(&dir, "cwd"), workspace.path()));
        // Environment allowlist: no provider keys or tokens reach the CLI.
        let env = log(&dir, "env");
        assert!(
            !env.contains("API_KEY") && !env.contains("MY_TOKEN"),
            "{env}"
        );
        // The CLI's permission prompt became one Praxi request and was answered.
        let permissions = host.permissions.lock();
        assert_eq!(permissions.len(), 1);
        assert_eq!(permissions[0].tool, "Bash");
        assert!(permissions[0].summary.contains("touch note.txt"));
        assert!(log(&dir, "verdict").contains(if allow { "\"allow\"" } else { "\"deny\"" }));
        assert_eq!(host.text.lock().as_str(), "native done");
    }
}

#[tokio::test]
async fn acp_agent_permissions_follow_the_level_and_fs_is_refused() {
    // Ask: the request goes to Praxi and a deny selects the agent's reject option.
    let (dir, workspace, host) = run(Driver::Qwen, ApprovalLevel::Ask, false).await;
    assert_eq!(host.permissions.lock().len(), 1);
    assert!(!host.permissions.lock()[0].full_access);
    assert!(log(&dir, "permission_answer").contains("\"optionId\":\"no\""));
    assert!(log(&dir, "fs_answer").contains("\"error\""));
    assert_eq!(log(&dir, "argv"), "--acp\n--approval-mode\ndefault");
    let init: Value = serde_json::from_str(&log(&dir, "init")).unwrap();
    assert_eq!(init["clientCapabilities"]["fs"]["writeTextFile"], false);
    assert_eq!(init["clientCapabilities"]["terminal"], false);
    let new: Value = serde_json::from_str(&log(&dir, "session_new")).unwrap();
    assert!(same_dir(new["cwd"].as_str().unwrap(), workspace.path()));
    assert_eq!(new["mcpServers"][0]["name"], "praxi");
    assert_eq!(host.text.lock().as_str(), "native acp");
    // Full access: the request still reaches Praxi, marked as waived by the engine level, so the
    // bot's own deny and the floors still apply; Praxi's answer is the one the CLI gets.
    for allow in [false, true] {
        let (dir, _w, host) = run(Driver::Qwen, ApprovalLevel::Full, allow).await;
        assert_eq!(host.permissions.lock().len(), 1);
        assert!(host.permissions.lock()[0].full_access);
        let picked = if allow { "yes" } else { "no" };
        assert!(
            log(&dir, "permission_answer").contains(&format!("\"optionId\":\"{picked}\"")),
            "{allow}"
        );
    }
}

/// A host that answers every request of the CLI's own tools the same way (except a request whose
/// summary contains `deny_containing`, which it refuses), and remembers them.
#[derive(Default)]
struct Judge {
    allow: bool,
    reason: Option<String>,
    deny_containing: Vec<&'static str>,
    seen: Mutex<Vec<NativePermission>>,
}
#[async_trait]
impl TurnHost for Judge {
    fn text(&self, _: &str) {}
    async fn call(&self, _: &str, _: Value) -> ToolReply {
        panic!("no Praxi tool is called in this test")
    }
    async fn approve(&self, _: &str, _: Value) -> bool {
        panic!("no Praxi tool approval in this test")
    }
    async fn permission(&self, request: NativePermission) -> NativeVerdict {
        let refused = self
            .deny_containing
            .iter()
            .any(|text| request.summary.contains(text));
        self.seen.lock().push(request);
        NativeVerdict {
            allow: self.allow && !refused,
            reason: self.reason.clone(),
        }
    }
}

/// One turn of the fake CLI as `driver` in `mode`; the launch error, if it was refused.
async fn judged(
    driver: Driver,
    level: ApprovalLevel,
    read_only: bool,
    mode: &str,
    judge: Judge,
) -> (
    tempfile::TempDir,
    tempfile::TempDir,
    Arc<Judge>,
    Result<(), cli_provider::runtime::CliError>,
) {
    let (dir, workspace, env) = setup();
    let env = env.with_env_var("FAKE_MODE", mode);
    let judge = Arc::new(judge);
    let nt = NativeTurn {
        turn: turn(),
        driver,
        level,
        read_only,
        workspace: workspace.path().to_owned(),
    };
    let result = tokio::time::timeout(
        Duration::from_secs(30),
        run_native_turn("fixture", &env, nt, judge.clone(), CancellationToken::new()),
    )
    .await
    .expect("native turn timed out")
    .map(|_| ());
    (dir, workspace, judge, result)
}

const LEVELS: [ApprovalLevel; 4] = [
    ApprovalLevel::Ask,
    ApprovalLevel::AcceptEdits,
    ApprovalLevel::Auto,
    ApprovalLevel::Full,
];

/// Cursor's `agent` mode applies a file edit without asking Praxi (the read-only bot that wrote a
/// file in the alpha.10 test), at every level: `--auto-review` and `--force` only change what
/// happens to commands. A silent edit can write a script that a later command runs, so the
/// never-list could be bypassed: a bot that may change files never starts Cursor, at any level. A
/// read-only bot runs in Cursor's own `ask` mode at every level, where no edit lands, and every
/// request Cursor still forwards is Praxi's to refuse.
#[tokio::test]
async fn cursor_never_runs_where_its_edits_would_skip_the_card() {
    use cli_provider::runtime::CliError;
    for level in LEVELS {
        let (dir, workspace, judge, result) =
            judged(Driver::Cursor, level, false, "acp-cursor", Judge::default()).await;
        assert_eq!(result, Err(CliError::NativeToolsOpen), "{level:?}");
        assert!(
            !dir.path().join("argv").exists(),
            "{level:?}: Cursor started"
        );
        for file in ["silent_edit.txt", "asked_edit.txt", "note.txt"] {
            assert!(!workspace.path().join(file).exists(), "{level:?}: {file}");
        }
        assert!(judge.seen.lock().is_empty());
    }
    for level in LEVELS {
        let (dir, workspace, judge, result) =
            judged(Driver::Cursor, level, true, "acp-cursor", Judge::default()).await;
        result.unwrap_or_else(|e| panic!("{level:?}: {e:?}"));
        // No `--force` or `--auto-review` reaches a read-only launch.
        assert_eq!(log(&dir, "argv"), "acp", "{level:?}");
        assert_eq!(log(&dir, "set_mode"), "\"ask\"", "{level:?}");
        for file in ["silent_edit.txt", "asked_edit.txt", "note.txt"] {
            assert!(!workspace.path().join(file).exists(), "{level:?}: {file}");
        }
        let seen = judge.seen.lock();
        assert_eq!(
            seen.iter().map(|r| r.tool.as_str()).collect::<Vec<_>>(),
            ["edit", "execute"],
            "{level:?}"
        );
        assert!(seen.iter().all(|r| !r.full_access), "{level:?}");
        assert!(log(&dir, "edit_answer").contains("\"optionId\":\"no\""));
        assert!(log(&dir, "permission_answer").contains("\"optionId\":\"no\""));
    }
}

/// Codex's `apply_patch` and shell requests, at every level, for a read-only bot and an Ask bot:
/// each reaches Praxi as a request, and nothing is written unless Praxi accepted it.
#[tokio::test]
async fn codex_patches_and_commands_are_judged_by_praxi_at_every_level() {
    for read_only in [true, false] {
        for level in LEVELS {
            let (dir, workspace, judge, result) = judged(
                Driver::Codex,
                level,
                read_only,
                "codex-changes",
                Judge::default(),
            )
            .await;
            result.unwrap_or_else(|e| panic!("{level:?}/{read_only}: {e:?}"));
            let thread: Value = serde_json::from_str(&log(&dir, "thread")).unwrap();
            let held =
                read_only || matches!(level, ApprovalLevel::Ask | ApprovalLevel::AcceptEdits);
            let sandbox = if held {
                "read-only"
            } else if level == ApprovalLevel::Full {
                "danger-full-access"
            } else {
                "workspace-write"
            };
            assert_eq!(
                thread["params"]["sandbox"], sandbox,
                "{level:?}/{read_only}"
            );
            if held {
                assert_eq!(thread["params"]["approvalPolicy"], "on-request");
            }
            let seen = judge.seen.lock();
            assert_eq!(
                seen.iter().map(|r| r.tool.as_str()).collect::<Vec<_>>(),
                ["edit", "shell"],
                "{level:?}/{read_only}"
            );
            assert_eq!(seen[0].input["changes"][0]["path"], "patched.txt");
            assert!(seen[1].summary.contains("touch ran.txt"));
            assert!(
                seen.iter()
                    .all(|r| r.full_access == (!read_only && level == ApprovalLevel::Full)),
                "{level:?}/{read_only}"
            );
            assert!(log(&dir, "patch_answer").contains("\"decline\""));
            assert!(log(&dir, "shell_answer").contains("\"decline\""));
            assert!(!workspace.path().join("patched.txt").exists());
            assert!(!workspace.path().join("ran.txt").exists());
        }
    }
    // An Ask bot whose owner accepts: the patch and the command run.
    let (dir, workspace, _judge, result) = judged(
        Driver::Codex,
        ApprovalLevel::Ask,
        false,
        "codex-changes",
        Judge {
            allow: true,
            ..Judge::default()
        },
    )
    .await;
    result.unwrap();
    assert!(log(&dir, "patch_answer").contains("\"accept\""));
    assert!(workspace.path().join("patched.txt").exists());
    assert!(workspace.path().join("ran.txt").exists());
}

/// Claude Code for a read-only bot: its shell and file-editing tools are disallowed outright, the
/// rest still asks Praxi, and the owner's reason for a refusal reaches the model.
#[tokio::test]
async fn claude_read_only_disallows_shell_and_edits_and_passes_the_reason_on() {
    for level in LEVELS {
        let (dir, _workspace, judge, result) = judged(
            Driver::Claude,
            level,
            true,
            "",
            Judge {
                allow: false,
                reason: Some("not in this folder".into()),
                ..Judge::default()
            },
        )
        .await;
        result.unwrap_or_else(|e| panic!("{level:?}: {e:?}"));
        let argv = log(&dir, "argv");
        let flags: Vec<&str> = argv.lines().collect();
        let at = |flag: &str| flags.iter().position(|a| *a == flag).map(|i| flags[i + 1]);
        let deny = cli_provider::levels::CLAUDE_CHANGE_TOOLS.join(",");
        assert_eq!(at("--disallowedTools"), Some(deny.as_str()), "{level:?}");
        for tool in [
            "Bash",
            "Edit",
            "Write",
            "NotebookEdit",
            "Agent",
            "Task",
            "Monitor",
        ] {
            assert!(deny.split(',').any(|t| t == tool), "{tool}");
        }
        assert!(!flags.contains(&"--settings"), "{level:?}");
        assert_eq!(at("--permission-mode"), Some("manual"), "{level:?}");
        assert_eq!(at("--permission-prompt-tool"), Some("mcp__praxi__approve"));
        assert!(!judge.seen.lock()[0].full_access);
        let verdict = log(&dir, "verdict");
        assert!(verdict.contains("\"deny\""), "{verdict}");
        assert!(verdict.contains("Reason: not in this folder"), "{verdict}");
    }
}

/// Claude Code at the engine's Full level: not `bypassPermissions` (where Claude never calls the
/// prompt tool), but a mode that asks, with every change tool forced to ask, so each of its own
/// Bash, Write, ... calls reaches Praxi marked as Full. The host's answer is the one the CLI gets:
/// the fake transcript's never-list command and payment are refused while the rest is allowed.
#[tokio::test]
async fn claude_at_full_still_sends_every_change_to_praxi() {
    let (dir, workspace, judge, result) = judged(
        Driver::Claude,
        ApprovalLevel::Full,
        false,
        "claude-floors",
        Judge {
            allow: true,
            deny_containing: vec!["rm -rf", "stripe"],
            ..Judge::default()
        },
    )
    .await;
    result.unwrap();
    let argv = log(&dir, "argv");
    let flags: Vec<&str> = argv.lines().collect();
    let at = |flag: &str| flags.iter().position(|a| *a == flag).map(|i| flags[i + 1]);
    assert_eq!(at("--permission-mode"), Some("manual"));
    assert!(!argv.contains("bypassPermissions") && !argv.contains("dangerously"));
    assert_eq!(at("--permission-prompt-tool"), Some("mcp__praxi__approve"));
    assert!(!flags.contains(&"--disallowedTools"));
    let settings: Value = serde_json::from_str(at("--settings").unwrap()).unwrap();
    assert_eq!(
        settings,
        json!({"permissions": {"ask": cli_provider::levels::CLAUDE_CHANGE_TOOLS}})
    );
    let summaries: Vec<String> = judge
        .seen
        .lock()
        .iter()
        .map(|r| r.summary.clone())
        .collect();
    assert_eq!(
        summaries,
        [
            "Bash touch note.txt",
            "Bash rm -rf ~",
            "Bash stripe charges create --amount 5",
            "Write notes.md"
        ]
    );
    assert!(judge.seen.lock().iter().all(|r| r.full_access));
    let verdicts: Vec<Value> = log(&dir, "verdicts")
        .lines()
        .map(|v| serde_json::from_str(v).unwrap())
        .collect();
    let behavior: Vec<&str> = verdicts
        .iter()
        .map(|v| v["behavior"].as_str().unwrap())
        .collect();
    assert_eq!(behavior, ["allow", "deny", "deny", "allow"]);
    // An allow passes the input on unchanged.
    assert_eq!(verdicts[3]["updatedInput"]["file_path"], "notes.md");
    assert!(!workspace.path().join("note.txt").exists());
    // Below Full the same requests are not marked, so each is a card.
    let (_dir, _w, judge, result) = judged(
        Driver::Claude,
        ApprovalLevel::Ask,
        false,
        "claude-floors",
        Judge::default(),
    )
    .await;
    result.unwrap();
    let seen = judge.seen.lock();
    assert_eq!(seen.len(), 4);
    assert!(seen.iter().all(|r| !r.full_access));
}

/// A Claude Code without `--disallowedTools` never runs a read-only bot, with an error that says
/// why; without `--settings` it does not run at Full (its change tools could skip the prompt).
#[tokio::test]
async fn claude_without_the_deny_list_or_settings_is_not_started() {
    use cli_provider::runtime::CliError;
    for level in LEVELS {
        let (dir, _w, judge, result) = judged(
            Driver::Claude,
            level,
            true,
            "claude-old-help",
            Judge::default(),
        )
        .await;
        assert_eq!(result, Err(CliError::ReadOnlyUnsupported), "{level:?}");
        assert_eq!(
            CliError::ReadOnlyUnsupported.code(),
            "native_read_only_unsupported"
        );
        assert!(!dir.path().join("argv").exists(), "{level:?}: started");
        assert!(judge.seen.lock().is_empty());
    }
    let (dir, _w, _judge, result) = judged(
        Driver::Claude,
        ApprovalLevel::Full,
        false,
        "claude-old-help",
        Judge::default(),
    )
    .await;
    assert_eq!(result, Err(CliError::NativeToolsOpen));
    assert!(!dir.path().join("argv").exists());
    // Ask needs neither: it starts.
    let (_dir, _w, _judge, result) = judged(
        Driver::Claude,
        ApprovalLevel::Ask,
        false,
        "claude-old-help",
        Judge::default(),
    )
    .await;
    result.unwrap();
}

/// A CLI with no read-only mode Praxi has checked never runs a read-only bot.
#[tokio::test]
async fn a_read_only_bot_never_starts_a_cli_without_a_read_only_mode() {
    use cli_provider::runtime::CliError;
    for driver in Driver::all() {
        if cli_provider::levels::read_only_plan(driver).is_some() {
            assert!(
                matches!(driver, Driver::Claude | Driver::Codex | Driver::Cursor),
                "{}",
                driver.id()
            );
            continue;
        }
        for level in LEVELS {
            let (dir, _w, judge, result) = judged(driver, level, true, "", Judge::default()).await;
            assert_eq!(result, Err(CliError::NativeToolsOpen), "{}", driver.id());
            assert!(!dir.path().join("argv").exists(), "{} started", driver.id());
            assert!(judge.seen.lock().is_empty());
        }
    }
}

#[tokio::test]
async fn agy_receives_http_bridge_even_without_capability_advertisement() {
    for mode in ["acp-list", "acp-no-capabilities"] {
        let (dir, workspace, env) = setup();
        let env = env.with_env_var("FAKE_MODE", mode);
        let host = Arc::new(Host {
            allow: false,
            choose: None,
            questions: Mutex::new(Vec::new()),
            permissions: Mutex::new(Vec::new()),
            text: Mutex::new(String::new()),
        });
        let nt = NativeTurn {
            turn: turn(),
            driver: Driver::Agy,
            level: ApprovalLevel::Full,
            read_only: false,
            workspace: workspace.path().to_owned(),
        };
        tokio::time::timeout(
            Duration::from_secs(30),
            run_native_turn("fixture", &env, nt, host, CancellationToken::new()),
        )
        .await
        .expect("agent timed out")
        .expect("agent failed");
        let new: Value = serde_json::from_str(&log(&dir, "session_new")).unwrap();
        assert_eq!(new["mcpServers"][0]["type"], "http");
        assert_eq!(new["mcpServers"][0]["name"], "praxi");
        if mode == "acp-no-capabilities" {
            assert_eq!(log(&dir, "bridge_tool_count"), "1");
        }
    }
}

#[tokio::test]
async fn agy_silently_ignoring_bridge_stops_before_prompt() {
    let (dir, workspace, env) = setup();
    let host = Arc::new(Host {
        allow: false,
        choose: None,
        questions: Mutex::new(Vec::new()),
        permissions: Mutex::new(Vec::new()),
        text: Mutex::new(String::new()),
    });
    let nt = NativeTurn {
        turn: turn(),
        driver: Driver::Agy,
        level: ApprovalLevel::Full,
        read_only: false,
        workspace: workspace.path().to_owned(),
    };
    let error = tokio::time::timeout(
        Duration::from_secs(30),
        run_native_turn("fixture", &env, nt, host, CancellationToken::new()),
    )
    .await
    .expect("agent timed out")
    .unwrap_err();
    assert_eq!(
        error,
        cli_provider::runtime::CliError::PraxiBridgeUnavailable
    );
    assert!(!dir.path().join("prompt").exists());
}

#[tokio::test]
async fn missing_bridge_capability_stops_before_prompt_for_other_agents() {
    let (dir, workspace, env) = setup();
    let env = env.with_env_var("FAKE_MODE", "acp-no-capabilities");
    let host = Arc::new(Host {
        allow: false,
        choose: None,
        questions: Mutex::new(Vec::new()),
        permissions: Mutex::new(Vec::new()),
        text: Mutex::new(String::new()),
    });
    let nt = NativeTurn {
        turn: turn(),
        driver: Driver::Qwen,
        level: ApprovalLevel::Full,
        read_only: false,
        workspace: workspace.path().to_owned(),
    };
    let error = tokio::time::timeout(
        Duration::from_secs(30),
        run_native_turn("fixture", &env, nt, host, CancellationToken::new()),
    )
    .await
    .expect("agent timed out")
    .unwrap_err();
    assert_eq!(
        error,
        cli_provider::runtime::CliError::PraxiBridgeUnavailable
    );
    assert!(!dir.path().join("session_new").exists());
    assert!(!dir.path().join("prompt").exists());
}

#[tokio::test]
async fn agy_rejecting_http_bridge_stops_before_prompt() {
    let (dir, workspace, env) = setup();
    let env = env.with_env_var("FAKE_MODE", "acp-reject-bridge");
    let host = Arc::new(Host {
        allow: false,
        choose: None,
        questions: Mutex::new(Vec::new()),
        permissions: Mutex::new(Vec::new()),
        text: Mutex::new(String::new()),
    });
    let nt = NativeTurn {
        turn: turn(),
        driver: Driver::Agy,
        level: ApprovalLevel::Full,
        read_only: false,
        workspace: workspace.path().to_owned(),
    };
    let error = tokio::time::timeout(
        Duration::from_secs(30),
        run_native_turn("fixture", &env, nt, host, CancellationToken::new()),
    )
    .await
    .expect("agent timed out")
    .unwrap_err();
    assert_eq!(
        error,
        cli_provider::runtime::CliError::PraxiBridgeUnavailable
    );
    assert!(!dir.path().join("prompt").exists());
}

/// One run of the Kimi fake session that asks two multiple-choice questions.
async fn kimi_questions(
    level: ApprovalLevel,
    allow: bool,
    choose: Option<usize>,
) -> (tempfile::TempDir, Arc<Host>) {
    let (dir, workspace, env) = setup();
    let env = env.with_env_var("FAKE_MODE", "acp-kimi-question");
    let host = Arc::new(Host {
        allow,
        choose,
        questions: Mutex::new(Vec::new()),
        permissions: Mutex::new(Vec::new()),
        text: Mutex::new(String::new()),
    });
    let nt = NativeTurn {
        turn: turn(),
        driver: Driver::Kimi,
        level,
        read_only: false,
        workspace: workspace.path().to_owned(),
    };
    tokio::time::timeout(
        Duration::from_secs(30),
        run_native_turn("fixture", &env, nt, host.clone(), CancellationToken::new()),
    )
    .await
    .expect("kimi turn timed out")
    .expect("kimi turn failed");
    (dir, host)
}

#[tokio::test]
async fn kimi_questions_reach_the_host_with_the_real_options_and_are_never_answered_for_the_owner()
{
    // Whatever the level and whatever a permission approval would say (`allow: true`), the
    // question is a question: no permission request, the CLI's own answers, option 1 never
    // picked on its own. Nobody chose: the CLI gets its "Skip".
    for level in [ApprovalLevel::Ask, ApprovalLevel::Auto, ApprovalLevel::Full] {
        if !cli_provider::level_plan(Driver::Kimi, level).offered {
            continue;
        }
        let (dir, host) = kimi_questions(level, true, None).await;
        assert!(host.permissions.lock().is_empty(), "{level:?}");
        let questions = host.questions.lock();
        assert_eq!(questions.len(), 2, "{level:?}");
        assert_eq!(questions[0].question, "Which database?");
        assert_eq!(questions[0].options, ["Postgres", "SQLite"]);
        assert_eq!(questions[1].options, ["Yes", "No"]);
        for name in ["question_answer", "question_answer_2"] {
            let answer = log(&dir, name);
            assert!(
                answer.contains("\"optionId\":\"q0_skip\""),
                "{level:?} {answer}"
            );
        }
    }
}

#[tokio::test]
async fn kimi_gets_the_answer_the_owner_chose() {
    // Kimi cannot be held at Ask on Linux and macOS: use the level the picker starts on.
    let level = level_picker_starts_on(Driver::Kimi).expect("Kimi offers a level");
    let (dir, host) = kimi_questions(level, false, Some(1)).await;
    assert!(host.permissions.lock().is_empty());
    // The second option of each question, not the first.
    assert!(log(&dir, "question_answer").contains("\"optionId\":\"q0_opt_1\""));
    assert!(log(&dir, "question_answer_2").contains("\"optionId\":\"q0_opt_1\""));
    // An index the CLI did not offer is a skip, not a wrapped or clamped answer.
    let (dir, _host) = kimi_questions(level, true, Some(7)).await;
    assert!(log(&dir, "question_answer").contains("q0_skip"));
}

/// The level the desktop's one consent step starts on: Ask when the engine offers it, else its first
/// offered level (`OpenCode`, and Kimi on Linux and macOS, cannot be held at Ask). `None` when no
/// level is offered (Cursor): the desktop shows the engine as unsupported for such a bot.
fn level_picker_starts_on(driver: Driver) -> Option<ApprovalLevel> {
    let offered: Vec<_> = ApprovalLevel::ALL
        .into_iter()
        .filter(|l| cli_provider::level_plan(driver, *l).offered)
        .collect();
    if offered.contains(&ApprovalLevel::Ask) {
        Some(ApprovalLevel::Ask)
    } else {
        offered.first().copied()
    }
}

#[tokio::test]
async fn every_engine_runs_its_first_message_with_the_settings_the_picker_gives_it() {
    for driver in Driver::all() {
        let Some(level) = level_picker_starts_on(driver) else {
            assert_eq!(driver, Driver::Cursor, "{} offers no level", driver.id());
            continue;
        };
        let (dir, workspace, env) = setup();
        let env = match driver {
            Driver::Agy => env.with_env_var("FAKE_MODE", "acp-list"),
            // `vibe-acp` is its own entry point and takes no arguments.
            Driver::Vibe => env.with_env_var("FAKE_DRIVER", "vibe"),
            _ => env,
        };
        let host = Arc::new(Host {
            allow: true,
            choose: None,
            questions: Mutex::new(Vec::new()),
            permissions: Mutex::new(Vec::new()),
            text: Mutex::new(String::new()),
        });
        let nt = NativeTurn {
            turn: turn(),
            driver,
            level,
            read_only: false,
            workspace: workspace.path().to_owned(),
        };
        let result = tokio::time::timeout(
            Duration::from_secs(30),
            run_native_turn("fixture", &env, nt, host.clone(), CancellationToken::new()),
        )
        .await
        .unwrap_or_else(|_| panic!("{}: first message timed out", driver.id()));
        result.unwrap_or_else(|e| panic!("{}: first message failed: {e:?}", driver.id()));
        assert!(
            !host.text.lock().is_empty(),
            "{}: the fake CLI's answer reached the chat",
            driver.id()
        );
        assert!(
            same_dir(&log(&dir, "cwd"), workspace.path()),
            "{}",
            driver.id()
        );
    }
}

#[tokio::test]
async fn refuses_below_enforceable_levels_and_workspace_executables() {
    use cli_provider::runtime::CliError;
    // OpenCode cannot be held at Ask: the turn is refused before anything starts.
    let (dir, workspace, env) = setup();
    let host = Arc::new(Host {
        allow: true,
        choose: None,
        questions: Mutex::new(Vec::new()),
        permissions: Mutex::new(Vec::new()),
        text: Mutex::new(String::new()),
    });
    let nt = |level, workspace: &Path| NativeTurn {
        turn: turn(),
        driver: Driver::OpenCode,
        level,
        read_only: false,
        workspace: workspace.to_owned(),
    };
    let err = run_native_turn(
        "fixture",
        &env,
        nt(ApprovalLevel::Ask, workspace.path()),
        host.clone(),
        CancellationToken::new(),
    )
    .await
    .unwrap_err();
    assert_eq!(err, CliError::NativeToolsOpen);
    assert!(!dir.path().join("argv").exists());
    // A CLI that lives inside the workspace is never resolved or run.
    let inside = tempfile::tempdir().unwrap();
    common::install_binary(
        Path::new(env!("CARGO_BIN_EXE_native-cli-fixture")),
        &inside
            .path()
            .join(format!("fixture{}", std::env::consts::EXE_SUFFIX)),
    );
    let env = PathEnv::for_test(inside.path().into())
        .with_env_var("FAKE_LOG", inside.path().display().to_string());
    let err = run_native_turn(
        "fixture",
        &env,
        nt(ApprovalLevel::Full, inside.path()),
        host,
        CancellationToken::new(),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(err, CliError::NotInstalled | CliError::ShimRefused),
        "{err:?}"
    );
    assert!(!inside.path().join("argv").exists());
}
