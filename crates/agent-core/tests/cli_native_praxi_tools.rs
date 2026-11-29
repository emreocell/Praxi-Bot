//! A native-tools CLI uses Praxi's own tools through the per-run bridge, and every call goes
//! through the agent loop's real gate: an approval card the owner answers, the tool running
//! once when allowed and not at all when denied. A tool the bot's settings hide, and Praxi's
//! file tools (the CLI has its own), are never offered, and the CLI's instructions name only the
//! tools it really gets. One forked harness per engine, with a private PATH.
use agent_core::{AgentLoop, ApprovalScope, BotProfile, LoopConfig, Providers};
use async_trait::async_trait;
use cli_provider::{ApprovalLevel, Driver};
use permission_engine::Policy;
use protocol::{BotId, ChatId, Event, UserId};
use provider_catalog::{
    ChatChunk, ChatProvider, ChatRequest, ProviderConfig, ProviderError, ProviderSettings,
    config::{CliEngine, CliSettings},
};
use serde_json::{Value, json};
use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use storage::{Bot, Chat, Storage, User};
use task_runtime::RunState;
use tool_registry::{
    ContentClass, Effect, PermissionCategory, Tool, ToolContext, ToolError, ToolOutput,
    ToolRegistry, ToolSpec,
};

struct NoHttp;
#[async_trait]
impl ChatProvider for NoHttp {
    fn id(&self) -> &'static str {
        "unused-http"
    }
    async fn stream(
        &self,
        _: ChatRequest,
    ) -> Result<futures::stream::BoxStream<'static, Result<ChatChunk, ProviderError>>, ProviderError>
    {
        panic!("CLI turn reached ChatProvider::stream")
    }
    async fn list_models(&self) -> Result<Vec<String>, ProviderError> {
        Ok(vec![])
    }
}

struct Probe {
    spec: ToolSpec,
    count: AtomicUsize,
    input: parking_lot::Mutex<Option<Value>>,
}
impl Probe {
    fn new(name: &str, category: PermissionCategory) -> Arc<Self> {
        Arc::new(Self {
            spec: ToolSpec {
                name: name.into(),
                description: format!("{name} for tests"),
                input_schema: json!({"type":"object","properties":{"q":{"type":"string"}}}),
                effect: Effect::Read,
                category,
                platforms: vec![],
                content: ContentClass::none(),
            },
            count: AtomicUsize::new(0),
            input: parking_lot::Mutex::new(None),
        })
    }
}
#[async_trait]
impl Tool for Probe {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }
    async fn call(&self, _: &ToolContext, input: Value) -> Result<ToolOutput, ToolError> {
        self.count.fetch_add(1, Ordering::SeqCst);
        *self.input.lock() = Some(input);
        Ok(ToolOutput::text("probe ran"))
    }
}

fn level_picker_starts_on(driver: Driver) -> ApprovalLevel {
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

#[test]
fn every_engine_calls_praxi_tools_through_the_agent_loops_gate() {
    if let Ok(id) = std::env::var("NATIVE_PRAXI_ENGINE") {
        tokio::runtime::Runtime::new().unwrap().block_on(child(&id));
        return;
    }
    for driver in Driver::all() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        let logs = dir.path().join("logs");
        std::fs::create_dir(&bin).unwrap();
        std::fs::create_dir(&logs).unwrap();
        std::fs::create_dir(dir.path().join("work")).unwrap();
        let name = if driver == Driver::Vibe {
            "vibe-acp"
        } else {
            "fixture"
        };
        std::fs::copy(
            env!("CARGO_BIN_EXE_native-cli-fixture"),
            bin.join(format!("{name}{}", std::env::consts::EXE_SUFFIX)),
        )
        .unwrap();
        // The agent loop launches the CLI with an allowlisted environment: the fixture reads
        // its settings from this file next to it.
        std::fs::write(
            bin.join("fixture-config.json"),
            json!({"FAKE_LOG": logs, "FAKE_MODE": "praxi-call"}).to_string(),
        )
        .unwrap();
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command
            .env_clear()
            .env("HOME", dir.path())
            .env("USERPROFILE", dir.path())
            .env("APPDATA", dir.path().join("roaming"))
            .env("LOCALAPPDATA", dir.path().join("local"));
        for key in ["SYSTEMROOT", "WINDIR", "TEMP", "TMP"] {
            if let Some(value) = std::env::var_os(key) {
                command.env(key, value);
            }
        }
        let out = command
            .args([
                "--exact",
                "every_engine_calls_praxi_tools_through_the_agent_loops_gate",
                "--nocapture",
            ])
            .env("NATIVE_PRAXI_ENGINE", driver.id())
            .env("NATIVE_PRAXI_ROOT", dir.path())
            .env("PATH", &bin)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}:\n{}\n{}",
            driver.id(),
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[allow(clippy::too_many_lines)] // One harness: setup, an allowed call, a denied call.
async fn child(id: &str) {
    let driver = Driver::from_id(id).unwrap();
    let root = std::path::PathBuf::from(std::env::var("NATIVE_PRAXI_ROOT").unwrap());
    let logs = root.join("logs");
    let store = Arc::new(Storage::open(root.join("store")).unwrap());
    let (user, bot, chat) = (UserId::new(), BotId::new(), ChatId::new());
    store
        .insert_user(&User {
            id: user,
            name: "test".into(),
            created_at_ms: 0,
        })
        .unwrap();
    store
        .insert_bot(&Bot {
            id: bot,
            user_id: user,
            name: "test".into(),
            config: json!({}),
            created_at_ms: 0,
        })
        .unwrap();
    store
        .insert_chat(&Chat {
            id: chat,
            user_id: user,
            bot_id: bot,
            title: "test".into(),
            created_at_ms: 0,
        })
        .unwrap();
    let provider_id = format!("cli:{id}");
    let mut settings = ProviderSettings::new(&provider_id, 0);
    settings.cli = Some(CliSettings::Cli {
        engine: serde_json::from_value::<CliEngine>(json!(id)).unwrap(),
        command: if driver == Driver::Vibe {
            "vibe-acp"
        } else {
            "fixture"
        }
        .into(),
    });
    ProviderConfig {
        quarantined: std::collections::BTreeMap::default(),
        providers: vec![settings],
        default_provider: None,
    }
    .save(&provider_catalog::config_path(store.data_dir()))
    .unwrap();
    let probe = Probe::new("praxi_probe", PermissionCategory::Browser);
    let hidden = Probe::new("praxi_hidden", PermissionCategory::Browser);
    let files = Probe::new("praxi_files", PermissionCategory::Fs);
    let registry = ToolRegistry::new();
    registry.register(probe.clone());
    registry.register(hidden.clone());
    registry.register(files.clone());
    let lp = AgentLoop::new(
        store.clone(),
        registry,
        Providers::single(Arc::new(NoHttp)),
        LoopConfig {
            model_retry: task_runtime::RetryPolicy {
                max_attempts: 1,
                ..LoopConfig::default().model_retry
            },
            // Every Praxi tool call asks, so the card proves the call met the gate.
            global_policy: Policy::approve_destructive(),
            read_tools_skip_ask: false,
            ..LoopConfig::default()
        },
    );
    let mut rx = lp.subscribe();
    let level = level_picker_starts_on(driver);
    let workspace = root.join("work");
    let profile = format!(
        "[bot]\nid='fixture'\nname='Fixture'\n[models]\nexecutor='{provider_id}/default'\n\
         [tools]\nexclude=['praxi_hidden']\n\
         [engine]\nmode='native_tools'\napproval_level='{}'\nworkspace='{}'\n\
         [engine.consent]\nnative_tools_at_ms=1\n{}",
        level.as_str(),
        workspace.display().to_string().replace('\\', "/"),
        if level == ApprovalLevel::Full {
            "full_access_at_ms=1\n"
        } else {
            ""
        }
    );
    lp.add_profile(bot, BotProfile::from_toml_str(&profile).unwrap());
    for allow in [true, false] {
        let run = lp.run_turn(chat, "use the probe").unwrap();
        let (state, cards) = wait(&lp, &mut rx, user, run, allow).await;
        let events = format!(
            "{:?}",
            storage::read_event_log(root.join("store").as_path(), run).unwrap()
        );
        assert_eq!(state, RunState::Succeeded, "{id} (allow {allow}): {events}");
        // Exactly one card for Praxi's tool, with the CLI's arguments.
        let probe_cards: Vec<_> = cards.iter().filter(|c| c.0 == "praxi_probe").collect();
        assert_eq!(probe_cards.len(), 1, "{id}: {cards:?}");
        assert_eq!(probe_cards[0].1, json!({"q":"hello"}), "{id}");
        assert_eq!(
            probe.count.load(Ordering::SeqCst),
            1,
            "{id} (allow {allow}): the tool ran {} times",
            probe.count.load(Ordering::SeqCst)
        );
        assert_eq!(*probe.input.lock(), Some(json!({"q":"hello"})), "{id}");
        // The settings' hidden tool and Praxi's file tool are not offered at all.
        let listed = std::fs::read_to_string(logs.join("praxi_tools")).unwrap();
        assert_eq!(
            listed
                .lines()
                .filter(|n| *n != "approve")
                .collect::<Vec<_>>(),
            ["praxi_probe"],
            "{id}"
        );
        assert_eq!(hidden.count.load(Ordering::SeqCst), 0);
        assert_eq!(files.count.load(Ordering::SeqCst), 0);
        if allow {
            let reply = std::fs::read_to_string(logs.join("praxi_tool_reply")).unwrap();
            assert!(reply.contains("probe ran"), "{id}: {reply}");
            std::fs::remove_file(logs.join("praxi_tool_reply")).unwrap();
        } else {
            // Denied: nothing ran, and (except Claude, which calls without asking first)
            // nothing was even sent to the bridge.
            if driver != Driver::Claude {
                assert!(!logs.join("praxi_tool_reply").exists(), "{id}");
            }
        }
        // The instructions name the tools the CLI really has, and where.
        let instructions = match driver {
            Driver::Codex => std::fs::read_to_string(logs.join("thread")).unwrap(),
            Driver::Claude => String::new(),
            _ => std::fs::read_to_string(logs.join("prompt")).unwrap(),
        };
        if driver != Driver::Claude {
            assert!(
                instructions.contains("MCP server named `praxi`"),
                "{id}: {instructions}"
            );
            assert!(instructions.contains("praxi_probe"), "{id}");
            assert!(!instructions.contains("praxi_hidden"), "{id}");
            assert!(!instructions.contains("praxi_files"), "{id}");
        }
    }
    lp.shutdown(Duration::ZERO).await;
}

/// Wait for the run, answering every card: Praxi's own tool as `allow` says, the CLI's own
/// actions with yes. Returns the cards for Praxi's tools (name and input).
async fn wait(
    lp: &AgentLoop,
    rx: &mut tokio::sync::broadcast::Receiver<agent_core::StreamItem>,
    user: UserId,
    run: protocol::RunId,
    allow: bool,
) -> (RunState, Vec<(String, Value)>) {
    let mut cards = Vec::new();
    let mut done = Box::pin(tokio::time::timeout(Duration::from_secs(30), lp.wait(run)));
    loop {
        tokio::select! {
            state = &mut done => return (state.unwrap().unwrap(), cards),
            event = rx.recv() => {
                if let Ok(envelope) = event
                    && let Event::ApprovalNeeded(a) = envelope.envelope.event
                {
                    if a.tool_name.starts_with("cli.native.") {
                        lp.approve(a.call_id, ApprovalScope::Once, user).unwrap();
                        continue;
                    }
                    cards.push((a.tool_name.clone(), a.input.clone()));
                    if allow {
                        lp.approve(a.call_id, ApprovalScope::Once, user).unwrap();
                    } else {
                        lp.deny(a.call_id, user, None).unwrap();
                    }
                }
            }
        }
    }
}
