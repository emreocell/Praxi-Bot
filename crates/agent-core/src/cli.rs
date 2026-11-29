//! Whole-turn CLI handoff. Tool execution stays in `exec_tools`, including policy,
//! approvals, redaction, spills, timeouts and the existing run stream events.
use crate::{
    approval::QuestionRoute,
    exec::{CliApproval, TurnExecutor},
    shared::{ModelOut, STEP_TOOLS, Shared, xe},
};
use async_trait::async_trait;
use cli_provider::runtime::{
    CliEngine, CliError, Engine, NativePermission, NativeQuestion, NativeTurn, NativeVerdict,
    ToolReply, Turn, TurnHost, run_native_turn,
};
use permission_engine::Decision;
use protocol::{Event, ToolCallId, event::MessageDelta};
use provider_catalog::{
    ChatRequest, FailureClass, MessageRole, ProviderConfig, ProviderError, Usage,
    config::{CliEngine as ConfigEngine, config_path},
};
use serde_json::{Value, json};
use std::fmt::Write as _;
use std::sync::Arc;
use storage::Run;
use task_runtime::{ExecError, StepSpec};
use tokio_util::sync::CancellationToken;
use tool_registry::ToolSpec;

/// Upper bound of one native-tools turn (Stop and the kill switch end it sooner).
const NATIVE_TURN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30 * 60);

pub(crate) struct Host {
    pub(crate) sh: Arc<Shared>,
    pub(crate) run: Run,
    pub(crate) approved: parking_lot::Mutex<Vec<CliApproval>>,
    /// Facts for tool calls this CLI turn ran. The runtime does not persist a
    /// tools step for them; they ride on the model step instead.
    pub(crate) executed: parking_lot::Mutex<Vec<crate::taint::ExecFact>>,
}
#[async_trait]
impl TurnHost for Host {
    fn text(&self, text: &str) {
        if let Ok(ctx) = self.sh.ctx(&self.run) {
            self.sh.emit(
                &ctx,
                Event::MessageDelta(MessageDelta {
                    run_id: self.run.id,
                    text: self.sh.redact(text.to_owned()),
                }),
            );
        }
    }
    async fn call(&self, name: &str, input: Value) -> ToolReply {
        let exec = TurnExecutor {
            sh: self.sh.clone(),
        };
        let step = StepSpec {
            name: STEP_TOOLS.into(),
            input: json!({"calls":[{"id":ToolCallId::new().to_string(),"name":name,"arguments":input.to_string(),"repeat":1}]}),
            idempotent: false,
            retry: None,
        };
        let approval = {
            let resolved = self.sh.ctx(&self.run).ok().and_then(|ctx| {
                self.sh
                    .resolve_call(&ctx.profile, ctx.bot_id, name, &input, &[])
            });
            let mut approvals = self.approved.lock();
            approvals
                .iter()
                .position(|card| {
                    resolved
                        .as_ref()
                        .is_some_and(|r| card.name == r.name && card.input == r.input)
                })
                .map(|i| approvals.remove(i))
        };
        match exec.exec_tools_approved(&self.run, &step, approval).await {
            Ok(v) => {
                if let Some(fact) = v["results"][0]["fact"].as_object()
                    && let Ok(fact) =
                        serde_json::from_value(serde_json::Value::Object(fact.clone()))
                {
                    self.executed.lock().push(fact);
                }
                ToolReply {
                    text: v["results"][0]["text"]
                        .as_str()
                        .unwrap_or("tool failed")
                        .into(),
                    is_error: v["results"][0]["is_error"].as_bool().unwrap_or(true),
                }
            }
            Err(_) => ToolReply {
                text: "tool execution failed".into(),
                is_error: true,
            },
        }
    }
    async fn approve(&self, name: &str, input: Value) -> bool {
        let Ok(ctx) = self.sh.ctx(&self.run) else {
            return false;
        };
        let Some(r) = self
            .sh
            .resolve_call(&ctx.profile, ctx.bot_id, name, &input, &[])
        else {
            return false;
        };
        let Some(spec) = r.spec else {
            return false;
        };
        let category =
            crate::shared::Shared::money_category(&r.name, spec.effect, spec.category, &r.input);
        let (decision, auto_reason) =
            self.sh
                .decide_with_reason(&ctx, &r.name, spec.effect, category, &r.input, None);
        // An allow is not stored. Recording it would let a later ask, including
        // one that carries unevaluated limits, skip the interactive path.
        match &decision {
            Decision::Allow => auto_reason
                .is_none_or(|reason| self.sh.audit_auto_allow(&ctx, &r.name, reason).is_ok()),
            Decision::Deny => false,
            Decision::Ask { .. } => {
                let honored_limits = decision.unsupported_limits().cloned();
                let Ok(details) = self.sh.approval_details(&ctx, &r.name, &r.input).await else {
                    return false;
                };
                let Ok(permit) = self
                    .sh
                    .request_approval(
                        &ctx,
                        ToolCallId::new(),
                        &r.name,
                        spec.effect,
                        category,
                        &r.input,
                        details,
                        None,
                        None,
                    )
                    .await
                else {
                    return false;
                };
                let mut approved = self.approved.lock();
                // Bound stale approvals when a CLI never follows through with a call.
                // Dropping a permit records no grant.
                if approved.len() == 128 {
                    approved.remove(0);
                }
                approved.push(CliApproval {
                    name: r.name,
                    input: r.input,
                    permit,
                    honored_limits,
                });
                true
            }
        }
    }
}

/// What the model hears when the bot's own policy refuses a request of the CLI's own tool.
const POLICY_REFUSAL: &str = "this bot's permission settings do not allow this action";

impl Host {
    /// A permission request for the CLI's own tool, judged like every governed call.
    ///
    /// The CLI's text is untrusted: it is shown, never executed or trusted, and the answer is a
    /// single allow or deny for exactly this request. The bot's deny (the read-only preset, a deny
    /// the owner set) refuses it without a card, at every engine level. Otherwise the Full preset's
    /// lane, or the engine's own Full level, waives the card, except for the floors (a payment,
    /// the never-list); everything else is an approval card. An approved card is committed (and
    /// audited as `approval.approved`) before the CLI hears "allow"; a refusal carries its reason.
    pub(crate) async fn native_permission(&self, request: NativePermission) -> NativeVerdict {
        let Ok(ctx) = self.sh.ctx(&self.run) else {
            return NativeVerdict::deny(None);
        };
        let name = format!("cli.native.{}", sanitize_tool_label(&request.tool));
        // The CLI's own tool is a program on this computer: it is judged like a shell call, from
        // every string the CLI sent (any field, any depth, and the summary), so a command in a
        // field called `cmd` or a nested argument list reads as the command it is. The same
        // pipeline as every other call decides: a locked policy, the bot's deny, the never-list,
        // the money floor, the owner's explicit asks and a tainted replay all come before the
        // Full level's waiver. Only that waiver skips the card; every other outcome keeps it.
        let mut texts = vec![request.summary.clone()];
        let read_all = string_leaves(&request.input, 0, &mut texts);
        let judged = json!({ "command": texts.join("\n") });
        let category = Shared::money_category(
            &name,
            tool_registry::Effect::Write,
            protocol::PermissionCategory::Shell,
            &judged,
        );
        let judge = || {
            self.sh.decide_with_reason(
                &ctx,
                &name,
                tool_registry::Effect::Write,
                category,
                &judged,
                None,
            )
        };
        let (decision, reason) = judge();
        if decision == Decision::Deny {
            return NativeVerdict::deny(Some(POLICY_REFUSAL.into()));
        }
        // A policy-level allow carries the Full label whoever started the run; the waiver is
        // for the runs the lane serves, so a stranger's or a helper's run keeps its card.
        let waiver = if decision == Decision::Allow
            && reason == Some(crate::approval::FULL_POLICY_REASON)
            && self.sh.full_lane_run(&ctx)
        {
            Some(crate::approval::FULL_POLICY_REASON)
        } else if request.full_access
            && self
                .sh
                .engine_full_waives(&ctx, &name, category, &judged, &decision)
        {
            Some(crate::approval::ENGINE_FULL_REASON)
        } else {
            None
        };
        if let Some(waiver) = waiver.filter(|_| read_all) {
            return if self.sh.audit_auto_allow(&ctx, &name, waiver).is_ok() {
                NativeVerdict::allow()
            } else {
                NativeVerdict::deny(None)
            };
        }
        let details = json!({
            "kind": "cli_native_action",
            "engine_label": ctx.profile.models.executor,
            "tool": request.tool,
            "summary": request.summary,
            "input": request.input,
        });
        // `Meta` is never denied by policy: the owner's level decides which requests reach
        // this card, and a click here is the whole decision (no grant is recorded).
        let permit = match self
            .sh
            .request_approval(
                &ctx,
                ToolCallId::new(),
                &name,
                tool_registry::Effect::Write,
                protocol::PermissionCategory::Meta,
                &json!({"summary": request.summary, "input": request.input}),
                Some(details),
                None,
                None,
            )
            .await
        {
            Ok(permit) => permit,
            Err(reason) => return NativeVerdict::deny(reason),
        };
        // The card's own recheck reads `Meta`: the bot's policy, which may have changed while the
        // card was open, is read again before the CLI is told "allow".
        if judge().0 == Decision::Deny {
            return NativeVerdict::deny(Some(POLICY_REFUSAL.into()));
        }
        match permit.commit() {
            Ok(()) => NativeVerdict::allow(),
            Err(reason) => NativeVerdict::deny(reason),
        }
    }
}

impl Host {
    /// A multiple-choice question of the CLI (Kimi Code's `AskUserQuestion`): the index of the
    /// answer to pass back, or `None` when the CLI is to be told it was skipped.
    ///
    /// Praxi never picks an answer for the owner, at any level. A question is model-written prose,
    /// which the never-list and the money check (made for commands and tool input) cannot judge,
    /// so the Full lane's waiver does not reach it: it goes where an `ask_user` question goes, a
    /// card with the CLI's real options, or, when nobody is at the screen or a mission is past
    /// its one batch of questions, parked for the owner (the CLI is told it was skipped).
    pub(crate) async fn native_question(&self, request: NativeQuestion) -> Option<usize> {
        let ctx = self.sh.ctx(&self.run).ok()?;
        let answer = match self
            .sh
            .route_question(
                &ctx,
                ToolCallId::new(),
                &request.question,
                request.options.clone(),
            )
            .await
        {
            QuestionRoute::Answered(answer) => answer,
            QuestionRoute::Declined(_) => return None,
            QuestionRoute::Parked(_) => {
                // The CLI is told "skipped", so the owner finds the question in the run's report.
                let note = format!(
                    "

Kimi Code CLI asked: {} (options: {}). Nobody was at the screen, so it was skipped; answer it when you can.

",
                    request.question,
                    request.options.join(" / ")
                );
                self.text(&note);
                return None;
            }
        };
        let wanted = answer.trim();
        let found = request
            .options
            .iter()
            .position(|o| o == wanted)
            .or_else(|| {
                request
                    .options
                    .iter()
                    .position(|o| o.trim().eq_ignore_ascii_case(wanted))
            });
        if found.is_none() {
            // The CLI takes one of its own answers only: free text cannot be passed on.
            self.text(
                "

The CLI's question only accepts one of its listed answers, so your reply was not passed on and the question was skipped.

",
            );
        }
        found
    }
}

/// How deep a CLI's own JSON is read for strings.
const LEAF_DEPTH: usize = 12;

/// Collect the text inside `value` the way a shell or a payment check would read it: every
/// string value at any depth, a list of strings also as one command line (an argument vector
/// `["rm", "-rf", "/"]`), and a string that is itself JSON as the JSON it holds. `false` when
/// the JSON nests deeper than [`LEAF_DEPTH`]: the rest was not read, so the caller must not
/// treat the text as judged.
fn string_leaves(value: &Value, depth: usize, out: &mut Vec<String>) -> bool {
    match value {
        Value::String(text) => {
            out.push(text.clone());
            let inner = text.trim_start();
            if (inner.starts_with('{') || inner.starts_with('['))
                && let Ok(nested) = serde_json::from_str::<Value>(inner)
            {
                return depth < LEAF_DEPTH && string_leaves(&nested, depth + 1, out);
            }
            true
        }
        Value::Array(_) | Value::Object(_) if depth >= LEAF_DEPTH => false,
        Value::Array(items) => {
            if items.len() > 1 && items.iter().all(Value::is_string) {
                let argv: Vec<&str> = items.iter().filter_map(Value::as_str).collect();
                out.push(argv.join(" "));
            }
            // Every item is read, even after one that could not be read to the end.
            let mut complete = true;
            for item in items {
                complete &= string_leaves(item, depth + 1, out);
            }
            complete
        }
        Value::Object(map) => {
            let mut complete = true;
            for item in map.values() {
                complete &= string_leaves(item, depth + 1, out);
            }
            complete
        }
        _ => true,
    }
}

fn sanitize_tool_label(label: &str) -> String {
    let clean: String = label
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
        .take(32)
        .collect();
    if clean.is_empty() {
        "action".into()
    } else {
        clean
    }
}

struct RecordingHost {
    inner: Host,
    text: parking_lot::Mutex<String>,
    /// Bytes of CLI text so far, read by the limit watcher while the turn runs.
    progress: Option<Arc<std::sync::atomic::AtomicUsize>>,
    usage: Option<Arc<parking_lot::Mutex<Option<Usage>>>>,
}
#[async_trait]
impl TurnHost for RecordingHost {
    fn text(&self, text: &str) {
        let mut all = self.text.lock();
        all.push_str(text);
        if let Some(p) = &self.progress {
            p.store(all.len(), std::sync::atomic::Ordering::Relaxed);
        }
        drop(all);
        self.inner.text(text);
    }
    fn usage_snapshot(&self, usage: &cli_provider::runtime::TurnUsage) {
        if let Some(sink) = &self.usage {
            *sink.lock() = Some(provider_usage(usage));
        }
    }
    async fn call(&self, name: &str, input: Value) -> ToolReply {
        self.inner.call(name, input).await
    }
    async fn approve(&self, name: &str, input: Value) -> bool {
        self.inner.approve(name, input).await
    }
    async fn permission(&self, request: NativePermission) -> NativeVerdict {
        self.inner.native_permission(request).await
    }
    async fn question(&self, request: NativeQuestion) -> Option<usize> {
        self.inner.native_question(request).await
    }
}

impl TurnExecutor {
    /// The settings of a native-tools bot, re-checked at every turn: consent on
    /// record, a workspace the protected-path rules still accept, a level the CLI can be held
    /// to, and a launch that cannot change anything when the bot's own policy denies changes.
    pub(crate) fn native_turn(
        &self,
        ctx: &crate::shared::RunCtx,
        engine: &crate::profile::EngineSettings,
        driver: cli_provider::Driver,
        turn: Turn,
    ) -> Result<NativeTurn, ExecError> {
        if engine.consent.native_tools_at_ms.is_none()
            || (engine.approval_level == cli_provider::ApprovalLevel::Full
                && engine.consent.full_access_at_ms.is_none())
        {
            return Err(xe(
                "the owner has not agreed to this engine setting; open the bot's engine settings",
            ));
        }
        let workspace = engine
            .workspace
            .as_deref()
            .ok_or_else(|| xe("this bot has no workspace folder"))?;
        let workspace = std::path::PathBuf::from(workspace);
        if let Some(why) = builtin_tools::workspace_refusal(&workspace, self.sh.storage.data_dir())
        {
            return Err(xe(format!("workspace refused: {why}")));
        }
        // Fail closed: a CLI that could change files or run commands without asking Praxi never
        // runs a bot whose own settings deny those changes.
        let read_only = self.sh.native_changes_denied(ctx);
        let name = driver.display_name();
        if read_only && cli_provider::read_only_plan(driver).is_none() {
            return Err(xe(format!(
                "{name} cannot run its own tools for this bot: its permission settings do not allow file changes or commands, and Praxi cannot keep {name} from making them without asking. Switch the bot's engine to Praxi's own tools, or change its permission settings. (native_tools_read_only)"
            )));
        }
        let plan = cli_provider::level_plan(driver, engine.approval_level);
        if !read_only && !plan.enforced {
            return Err(xe(format!(
                "{name} cannot be held to the \"{level}\" approval level ({why}). Choose another level in the bot's engine settings, or switch to Praxi's own tools. (native_level_unenforceable)",
                level = engine.approval_level.as_str(),
                why = plan.native,
            )));
        }
        Ok(NativeTurn {
            turn,
            driver,
            level: engine.approval_level,
            read_only,
            workspace,
        })
    }

    #[cfg(test)]
    pub(crate) async fn exec_cli(
        &self,
        run: &Run,
        req: &ChatRequest,
        specs: &[ToolSpec],
        cancel: &CancellationToken,
    ) -> Result<ModelOut, ExecError> {
        self.exec_cli_watched(run, req, specs, cancel, None, None)
            .await
            .map_err(xe)
    }

    /// [`Self::exec_cli`] that publishes the CLI's text length in `progress`.
    #[allow(clippy::too_many_lines)] // Governed and native branches share the request assembly.
    pub(crate) async fn exec_cli_watched(
        &self,
        run: &Run,
        req: &ChatRequest,
        specs: &[ToolSpec],
        cancel: &CancellationToken,
        progress: Option<Arc<std::sync::atomic::AtomicUsize>>,
        usage_sink: Option<Arc<parking_lot::Mutex<Option<Usage>>>>,
    ) -> Result<ModelOut, ProviderError> {
        // Safe mode: a coding CLI runs its own shell and files, outside our gate.
        if self.sh.cfg.safe_mode {
            return Err(cli_invalid(
                "CLI executors are unavailable in safe mode; pick an API model or restart normally",
            ));
        }
        // Central boundary covers primary models, fallbacks and child roles.
        // Native CLI tools cannot honor the per-call external-agent gate.
        let ctx = self.sh.ctx(run).map_err(cli_invalid)?;
        if ctx.initiator == protocol::InitiatorKind::ExternalAgent {
            return Err(cli_invalid(
                "native CLI sessions are not available to external agents",
            ));
        }
        if ctx.initiator == protocol::InitiatorKind::ExternalSchedule {
            return Err(cli_invalid(
                "CLI executors are unavailable for externally supplied schedules",
            ));
        }
        let cfg =
            ProviderConfig::load(&config_path(self.sh.storage.data_dir())).map_err(cli_invalid)?;
        let id = req.model.provider().unwrap_or(&req.model.0);
        let settings = cfg
            .get(id)
            .filter(|p| p.enabled)
            .ok_or_else(|| cli_invalid("CLI provider is not configured"))?;
        let cli = settings
            .cli
            .as_ref()
            .ok_or_else(|| cli_invalid("CLI provider is not configured"))?;
        let (cfg_engine, command) = cli.parts();
        let engine_settings = ctx.profile.engine.clone();
        let native = engine_settings.mode == cli_provider::EngineMode::NativeTools;
        let host = Arc::new(RecordingHost {
            inner: Host {
                sh: self.sh.clone(),
                run: run.clone(),
                approved: parking_lot::Mutex::new(Vec::new()),
                executed: parking_lot::Mutex::new(Vec::new()),
            },
            text: parking_lot::Mutex::new(String::new()),
            progress,
            usage: usage_sink,
        });
        let mut system = String::new();
        let mut prompt = String::new();
        for m in &req.messages {
            let text = m
                .content
                .as_str()
                .map_or_else(|| m.content.to_string(), str::to_owned);
            if m.role == MessageRole::System {
                system.push_str(&text);
                system.push('\n');
            } else {
                writeln!(&mut prompt, "{:?}: {text}", m.role).expect("string write");
            }
        }
        // MCP encodes names reversibly; permissions receive the original name.
        // In native mode the CLI has its own file, shell and script tools, so Praxi's
        // versions are not offered next to them (everything else is).
        let tools: Vec<ToolSpec> = specs
            .iter()
            .filter(|s| {
                !native
                    || !matches!(
                        s.category,
                        protocol::PermissionCategory::Fs
                            | protocol::PermissionCategory::Shell
                            | protocol::PermissionCategory::Script
                    )
            })
            .cloned()
            .collect();
        let model = cli_model_arg(&req.model).map_err(cli_invalid)?;
        let usage = if native {
            let driver = cli_provider::Driver::from_id(cfg_engine.as_str())
                .ok_or_else(|| cli_invalid("this CLI has no native-tools driver"))?;
            let nt = self
                .native_turn(
                    &ctx,
                    &engine_settings,
                    driver,
                    Turn {
                        prompt,
                        system,
                        model,
                        tools,
                    },
                )
                .map_err(cli_invalid)?;
            let token = cancel.child_token();
            let key = uuid::Uuid::now_v7();
            self.sh
                .native_runs
                .lock()
                .entry(ctx.bot_id)
                .or_default()
                .push((key, token.clone()));
            let _registration = NativeRunRegistration {
                sh: &self.sh,
                bot: ctx.bot_id,
                key,
            };
            // Coding turns outlast a chat completion and wait on approval cards.
            let result = tokio::time::timeout(
                self.sh.cfg.guards.model_timeout.max(NATIVE_TURN_TIMEOUT),
                run_native_turn(
                    command,
                    &cli_provider::PathEnv::from_ambient(),
                    nt,
                    host.clone(),
                    token,
                ),
            )
            .await;
            result.unwrap_or(Err(CliError::Timeout)).map_err(|e| {
                cli_provider_error(driver.display_name(), driver.id(), &e, Some(ctx.bot_id))
            })?
        } else {
            let engine = match cfg_engine {
                ConfigEngine::Claude => Engine::Claude,
                ConfigEngine::Codex => Engine::Codex,
                other => {
                    return Err(cli_invalid(engine_needs_native_message(
                        cli_provider::Driver::from_id(other.as_str())
                            .map_or(other.as_str(), cli_provider::Driver::display_name),
                        Some(ctx.bot_id),
                    )));
                }
            };
            let runtime = CliEngine {
                engine,
                command: command.into(),
                env: cli_provider::PathEnv::from_ambient(),
            };
            tokio::time::timeout(
                self.sh.cfg.guards.model_timeout,
                runtime.run_turn(
                    Turn {
                        prompt,
                        system,
                        model,
                        tools,
                    },
                    host.clone(),
                    cancel.clone(),
                ),
            )
            .await
            .unwrap_or(Err(CliError::Timeout))
            .map_err(|e| {
                let (name, command) = cli_engine_name(engine);
                cli_provider_error(name, command, &e, Some(ctx.bot_id))
            })?
        };
        let executed = std::mem::take(&mut *host.inner.executed.lock());
        Ok(ModelOut {
            text: self.sh.redact(host.text.lock().clone()),
            model: req.model.0.clone(),
            usage: usage.reported.then(|| provider_usage(&usage)),
            finish: "Stop".into(),
            executed,
            ..ModelOut::default()
        })
    }
}

struct NativeRunRegistration<'a> {
    sh: &'a Shared,
    bot: protocol::BotId,
    key: uuid::Uuid,
}

impl Drop for NativeRunRegistration<'_> {
    fn drop(&mut self) {
        if let Some(list) = self.sh.native_runs.lock().get_mut(&self.bot) {
            list.retain(|(key, _)| *key != self.key);
        }
    }
}

fn provider_usage(usage: &cli_provider::runtime::TurnUsage) -> Usage {
    Usage {
        prompt_tokens: usage.input,
        completion_tokens: usage.output,
        cached_tokens: usage.cached,
        cache_write_tokens: None,
    }
}

fn cli_invalid(error: impl std::fmt::Display) -> ProviderError {
    ProviderError::InvalidRequest(error.to_string())
}

const fn cli_engine_name(engine: Engine) -> (&'static str, &'static str) {
    match engine {
        Engine::Claude => ("Claude Code", "claude"),
        Engine::Codex => ("Codex CLI", "codex"),
    }
}

#[cfg(test)]
fn cli_exec_error(engine: Engine, err: &CliError) -> ExecError {
    let (name, cmd) = cli_engine_name(engine);
    cli_exec_error_for(name, cmd, err, None)
}

/// What a bot whose CLI cannot run governed tells its owner: the stable `engine_needs_native`
/// code (the desktop turns it into its own consent step) and the command that does the same
/// in a terminal. Without the bot id the command names the bot by a placeholder.
fn engine_needs_native_message(name: &str, bot: Option<protocol::BotId>) -> String {
    let bot = bot.map_or_else(|| "<bot>".to_owned(), |b| b.to_string());
    format!(
        "{name} cannot run in governed mode. Let it use its own tools for this bot: in the desktop app open the bot's engine settings and select native tools, or run `bot bots engine {bot} --mode native --yes` in a terminal (it explains the risk first); or switch to a supported engine. (engine_needs_native)"
    )
}

fn cli_provider_error(
    name: &str,
    command: &str,
    error: &CliError,
    bot: Option<protocol::BotId>,
) -> ProviderError {
    let class = match error {
        CliError::SignedOut => FailureClass::Auth,
        CliError::Quota => FailureClass::Quota,
        CliError::Overloaded => FailureClass::Overloaded,
        CliError::ContextTooLong => FailureClass::ContextTooLong,
        CliError::ContentFiltered => FailureClass::ContentFiltered,
        CliError::Io | CliError::Network => FailureClass::Network,
        CliError::Timeout => FailureClass::Timeout,
        CliError::Protocol => FailureClass::Protocol,
        CliError::Cancelled => FailureClass::Cancelled,
        CliError::NotInstalled
        | CliError::ShimRefused
        | CliError::NativeToolsOpen
        | CliError::PraxiBridgeUnavailable
        | CliError::CodexUnconfinable
        | CliError::BinaryChanged
        | CliError::WorkspaceUnavailable
        | CliError::ReadOnlyUnsupported => FailureClass::Configuration,
    };
    ProviderError::CliTurn {
        class,
        message: cli_exec_error_for(name, command, error, bot).0,
    }
}

fn cli_exec_error_for(
    name: &str,
    cmd: &str,
    err: &CliError,
    bot: Option<protocol::BotId>,
) -> ExecError {
    let code = err.code();
    let msg = match err {
        CliError::Cancelled => return ExecError(code.to_owned()),
        CliError::NotInstalled => format!(
            "{name} is not installed or needs an update. Install or update {name}, then sign in by running `{cmd}` in a terminal. ({code})"
        ),
        CliError::ShimRefused => format!(
            "{name} could not be launched because a wrapper shim was refused. Install {name} natively or put the real `{cmd}` binary on PATH. ({code})"
        ),
        CliError::SignedOut => format!(
            "{name} is signed out. Sign in by running `{cmd}` in a terminal, then try again. ({code})"
        ),
        CliError::Protocol => format!(
            "{name} ended unexpectedly or returned an unreadable response. Sign in by running `{cmd}` in a terminal, or update the CLI and try again. ({code})"
        ),
        CliError::NativeToolsOpen => format!(
            "{name} could not be started safely because required isolation flags are missing or unsupported. Update the CLI and try again. ({code})"
        ),
        CliError::PraxiBridgeUnavailable => format!(
            "{name} cannot connect to Praxi's apps, mail or browser in this mode. Switch engine or mode and try again. ({code})"
        ),
        CliError::Quota => format!(
            "{name} subscription usage limit reached. Wait for your quota to reset or switch providers. ({code})"
        ),
        CliError::Overloaded => "The model provider is busy. Try again later.".into(),
        CliError::ContextTooLong => "The conversation is too long for this model. Start a shorter conversation or choose a model that can handle more text.".into(),
        CliError::ContentFiltered => "The model blocked the response because of its content rules.".into(),
        CliError::Network => format!("{name} could not connect to the model provider."),
        CliError::Timeout => format!("{name} stopped responding or took too long."),
        CliError::Io => format!(
            "Could not communicate with {name}. Verify `{cmd}` runs in a terminal and try again. ({code})"
        ),
        CliError::BinaryChanged => format!(
            "The {name} binary changed while starting the turn. Try sending your message again. ({code})"
        ),
        CliError::CodexUnconfinable => engine_needs_native_message(name, bot),
        CliError::WorkspaceUnavailable => format!(
            "The workspace folder chosen for this bot is missing. Choose it again in the bot's engine settings. ({code})"
        ),
        CliError::ReadOnlyUnsupported => format!(
            "{name} was not started: this bot may not change files or run commands, and this version of {name} has no `--disallowedTools` option, so Praxi cannot keep it from doing so. Update {name}, or switch the bot's engine to Praxi's own tools. ({code})"
        ),
    };
    ExecError(msg)
}

/// Validate a `--model` override destined for a subprocess CLI engine.
///
/// Rejects leading hyphens (flag injection), whitespace/control bytes, shell
/// metacharacters, empty strings, and values longer than 128 bytes.
pub(crate) fn validate_cli_model(model: &str) -> Result<(), String> {
    if model.is_empty() || model.len() > 128 {
        return Err(format!("invalid CLI model length: {model:?}"));
    }
    if model.starts_with('-') {
        return Err(format!("invalid CLI model starting with '-': {model:?}"));
    }
    if !model
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'/' | b'-'))
    {
        return Err(format!(
            "CLI model contains disallowed characters: {model:?}"
        ));
    }
    Ok(())
}

fn cli_model_arg(model: &provider_catalog::ModelRef) -> Result<Option<String>, String> {
    let Some(m) = model
        .provider()
        .map(|_| model.model())
        .filter(|m| !m.is_empty() && *m != "default")
    else {
        return Ok(None);
    };
    validate_cli_model(m)?;
    Ok(Some(m.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::{cfg, profile, setup, tool};
    use permission_engine::Policy;
    use std::sync::atomic::Ordering;
    use tool_registry::{Effect, ToolRegistry};
    #[tokio::test]
    async fn cli_carried_approval_runs_the_exact_revealed_payload_once() {
        use crate::tests::{until, with_class};
        use tool_registry::{ContentClass, PermissionCategory};
        let env = setup();
        let search = Arc::new(with_class(
            "web_search",
            Effect::Read,
            PermissionCategory::Browser,
            ContentClass::untrusted_egress(),
            "sent",
        ));
        let registry = ToolRegistry::new();
        registry.register(search.clone());
        let lp = crate::AgentLoop::new(
            env.storage.clone(),
            registry,
            crate::Providers::single(Arc::new(UnusedHttp)),
            cfg(Policy::full()),
        );
        lp.add_profile(env.bot, profile(""));
        let id = lp.run_turn(env.chat, "hi").unwrap();
        lp.wait(id).await.unwrap();
        let run = env.storage.get_run(id).unwrap().unwrap();
        lp.sh
            .ctx(&run)
            .unwrap()
            .taint
            .lock()
            .note(ContentClass::untrusted_private(), "file");
        let host = Host {
            sh: lp.sh.clone(),
            run,
            approved: parking_lot::Mutex::new(Vec::new()),
            executed: parking_lot::Mutex::new(Vec::new()),
        };
        let input = json!({"query": "French\u{a0}text\u{feff}"});
        let mut rx = lp.subscribe();
        let (approved, ()) = tokio::join!(host.approve("web_search", input.clone()), async {
            let event = until(&mut rx, |e| matches!(e, Event::ApprovalNeeded(_))).await;
            let Event::ApprovalNeeded(card) = event else {
                unreachable!()
            };
            assert_eq!(card.input, input);
            assert!(
                card.details.unwrap()["payload"]
                    .as_str()
                    .unwrap()
                    .contains("<U+00A0>")
            );
            lp.approve(card.call_id, crate::ApprovalScope::Once, env.user)
                .unwrap();
        });
        assert!(approved);
        let reply = host.call("web_search", input.clone()).await;
        assert!(!reply.is_error, "{}", reply.text);
        assert_eq!(search.count.load(Ordering::SeqCst), 1);
        // A changed call cannot consume the permit for the approved bytes.
        assert!(host.approved.lock().is_empty());
        let mut saw_exact = false;
        while let Ok(event) = rx.try_recv() {
            if let Event::ToolCallRequested(call) = event.envelope.event {
                assert_eq!(call.input, input);
                saw_exact = true;
            }
        }
        assert!(saw_exact);
    }

    #[tokio::test]
    async fn cli_permit_from_a_clean_run_asks_again_after_taint() {
        use crate::tests::{until, with_class};
        use tool_registry::{ContentClass, PermissionCategory};
        let env = setup();
        let search = Arc::new(with_class(
            "web_search",
            Effect::Read,
            PermissionCategory::Browser,
            ContentClass::untrusted_egress(),
            "sent",
        ));
        let registry = ToolRegistry::new();
        registry.register(search.clone());
        let mut config = cfg(Policy::approve_destructive());
        config.read_tools_skip_ask = false;
        let lp = crate::AgentLoop::new(
            env.storage.clone(),
            registry,
            crate::Providers::single(Arc::new(UnusedHttp)),
            config,
        );
        lp.add_profile(env.bot, profile(""));
        let id = lp.run_turn(env.chat, "hi").unwrap();
        lp.wait(id).await.unwrap();
        let run = env.storage.get_run(id).unwrap().unwrap();
        let host = Host {
            sh: lp.sh.clone(),
            run,
            approved: parking_lot::Mutex::new(Vec::new()),
            executed: parking_lot::Mutex::new(Vec::new()),
        };
        let input = json!({"query": "weather"});
        let mut rx = lp.subscribe();
        let (approved, ()) = tokio::join!(host.approve("web_search", input.clone()), async {
            let event = until(&mut rx, |e| matches!(e, Event::ApprovalNeeded(_))).await;
            let Event::ApprovalNeeded(card) = event else {
                unreachable!()
            };
            let disclosed = card.details.as_ref().is_some_and(|details| {
                details["reason"]
                    .as_str()
                    .unwrap_or("")
                    .contains("wants to send")
            });
            assert!(!disclosed, "a clean run must not show an egress card");
            lp.approve(card.call_id, crate::ApprovalScope::Once, env.user)
                .unwrap();
        });
        assert!(approved);
        assert_eq!(search.count.load(Ordering::SeqCst), 0);
        host.sh
            .ctx(&host.run)
            .unwrap()
            .taint
            .lock()
            .note(ContentClass::untrusted_private(), "file notes.txt");
        let call = host.call("web_search", input);
        tokio::pin!(call);
        let event = tokio::select! {
            reply = &mut call => panic!("old permit ran the call: {reply:?}"),
            event = until(&mut rx, |e| matches!(e, Event::ApprovalNeeded(_))) => event,
        };
        let Event::ApprovalNeeded(card) = event else {
            unreachable!()
        };
        assert!(
            card.details.unwrap()["reason"]
                .as_str()
                .unwrap()
                .contains("wants to send")
        );
        assert_eq!(search.count.load(Ordering::SeqCst), 0);
        lp.approve(card.call_id, crate::ApprovalScope::Once, env.user)
            .unwrap();
        let reply = call.await;
        assert!(!reply.is_error, "{}", reply.text);
        assert_eq!(search.count.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn bridge_reuses_policy_and_tool_events() {
        for allow in [false, true] {
            let env = setup();
            let t = Arc::new(tool("test.read", Effect::Write, "bridge output"));
            let registry = ToolRegistry::new();
            registry.register(t.clone());
            let lp = crate::AgentLoop::new(
                env.storage.clone(),
                registry,
                crate::Providers::single(Arc::new(UnusedHttp)),
                cfg(if allow {
                    Policy::full()
                } else {
                    Policy::read_only()
                }),
            );
            lp.add_profile(env.bot, profile(""));
            // A normal completed HTTP turn supplies the durable run context;
            // the host then exercises precisely the bridge's permission path.
            let run_id = lp.run_turn(env.chat, "hi").unwrap();
            lp.wait(run_id).await.unwrap();
            let run = env.storage.get_run(run_id).unwrap().unwrap();
            let host = Host {
                sh: lp.sh.clone(),
                run,
                approved: parking_lot::Mutex::new(Vec::new()),
                executed: parking_lot::Mutex::new(Vec::new()),
            };
            let reply = host.call("test.read", json!({})).await;
            assert_eq!(reply.is_error, !allow);
            assert_eq!(t.count.load(Ordering::SeqCst), usize::from(allow));
        }
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn a_cli_child_read_is_recorded_and_gates_the_parent() {
        use crate::tests::with_class;
        use tool_registry::{ContentClass, Effect, PermissionCategory, Tool};

        let env = setup();
        let read = std::sync::Arc::new(with_class(
            "fs_read",
            Effect::Read,
            PermissionCategory::Fs,
            ContentClass::untrusted_private(),
            "Permission denied: secret notes",
        ));
        let search = std::sync::Arc::new(with_class(
            "web_search",
            Effect::Read,
            PermissionCategory::Browser,
            ContentClass::untrusted_egress(),
            "sent",
        ));
        let registry = ToolRegistry::new();
        registry.register(std::sync::Arc::clone(&read) as std::sync::Arc<dyn Tool>);
        registry.register(std::sync::Arc::clone(&search) as std::sync::Arc<dyn Tool>);
        let lp = crate::AgentLoop::new(
            env.storage.clone(),
            registry,
            crate::Providers::single(std::sync::Arc::new(UnusedHttp)),
            cfg(Policy::full()),
        );
        lp.add_profile(env.bot, profile(""));
        let parent_id = lp.run_turn(env.chat, "hi").unwrap();
        lp.wait(parent_id).await.unwrap();
        let parent_run = env.storage.get_run(parent_id).unwrap().unwrap();
        let now = storage::now_ms();
        let child_id = protocol::RunId::new();
        env.storage
            .insert_run(&storage::Run {
                id: child_id,
                user_id: env.user,
                bot_id: env.bot,
                chat_id: Some(env.chat),
                kind: "turn:subagent".into(),
                state: "succeeded".into(),
                error: None,
                created_at_ms: now,
                updated_at_ms: now,
                parent_run_id: Some(parent_id),
                spec: Some(json!({
                    "task": "read",
                    "context": "",
                    "tools": ["fs_read"],
                    "max_steps": 4,
                    "token_budget": 0,
                    "depth": 1,
                    "spawn_key": "0:c1"
                })),
                computer_target: parent_run.computer_target.clone(),
                computer_node: parent_run.computer_node.clone(),
                computer_node_name: parent_run.computer_node_name.clone(),
                paused_at_ms: None,
                pause_reason: None,
            })
            .unwrap();
        let child = env.storage.get_run(child_id).unwrap().unwrap();
        let host = Host {
            sh: lp.sh.clone(),
            run: child,
            approved: parking_lot::Mutex::new(Vec::new()),
            executed: parking_lot::Mutex::new(Vec::new()),
        };
        let reply = host.call("fs_read", json!({"path": "secret.txt"})).await;
        assert!(!reply.is_error, "{}", reply.text);
        // A result read from outside arrives in the daemon's data block.
        assert!(
            reply.text.starts_with("[UNTRUSTED DATA from fs_read")
                && reply.text.contains("Permission denied"),
            "{}",
            reply.text
        );
        let facts = host.executed.lock().clone();
        assert!(facts[0].ran && facts[0].reads_private, "{facts:?}");
        assert!(
            !lp.sh
                .ctx(&parent_run)
                .unwrap()
                .taint
                .lock()
                .exposure
                .private
        );
        env.storage
            .insert_step(&storage::RunStep {
                id: uuid::Uuid::now_v7(),
                run_id: child_id,
                user_id: env.user,
                idx: 0,
                name: "model".into(),
                input: json!({}),
                idempotent: false,
                retry: None,
                status: "succeeded".into(),
                attempt: 1,
                output: Some(json!({
                    "text": "ok",
                    "finish": "Stop",
                    "executed": facts,
                })),
                error: None,
                started_at_ms: now,
                finished_at_ms: Some(now),
            })
            .unwrap();
        // The tool is gone from the current surface. The stored fact is enough.
        assert!(lp.sh.tools.unregister("fs_read"));
        lp.sh.runs.lock().clear();
        let parent_run = env.storage.get_run(parent_id).unwrap().unwrap();
        let ctx = lp.sh.ctx(&parent_run).unwrap();
        assert!(ctx.taint.lock().exposure.private);
        let decision = lp.sh.decide(
            &ctx,
            "web_search",
            Effect::Read,
            PermissionCategory::Browser,
            &json!({"query": "q"}),
        );
        assert!(decision.is_ask(), "{decision:?}");
        assert_eq!(read.count.load(Ordering::SeqCst), 1);
        assert_eq!(search.count.load(Ordering::SeqCst), 0);
    }

    struct UnusedHttp;
    #[async_trait]
    impl provider_catalog::ChatProvider for UnusedHttp {
        fn id(&self) -> &'static str {
            "fake"
        }
        async fn stream(
            &self,
            _: ChatRequest,
        ) -> Result<
            futures::stream::BoxStream<
                'static,
                Result<provider_catalog::ChatChunk, provider_catalog::ProviderError>,
            >,
            provider_catalog::ProviderError,
        > {
            Ok(Box::pin(futures::stream::iter([Ok(
                provider_catalog::ChatChunk::Done {
                    finish_reason: provider_catalog::FinishReason::Stop,
                },
            )])))
        }
        async fn list_models(&self) -> Result<Vec<String>, provider_catalog::ProviderError> {
            Ok(vec![])
        }
    }
    #[tokio::test]
    async fn cli_executor_does_not_call_http_for_missing_binary() {
        let env = setup();
        let registry = ToolRegistry::new();
        let lp = crate::AgentLoop::new(
            env.storage.clone(),
            registry,
            crate::Providers::single(Arc::new(PanicHttp)),
            cfg(Policy::full()),
        );
        let mut p = profile("");
        p.models.executor = "cli:claude".into();
        lp.add_profile(env.bot, p);
        let mut setting = provider_catalog::ProviderSettings::new("cli:claude", 0);
        setting.cli = Some(provider_catalog::config::CliSettings::Cli {
            engine: ConfigEngine::Claude,
            command: "praxi-c062-nonexistent-fixture".into(),
        });
        provider_catalog::ProviderConfig {
            quarantined: std::collections::BTreeMap::default(),
            providers: vec![setting],
            default_provider: None,
        }
        .save(&config_path(env.dir.path()))
        .unwrap();
        let run = lp.run_turn(env.chat, "private\n%PATH%").unwrap();
        assert_eq!(lp.wait(run).await.unwrap(), task_runtime::RunState::Failed);
        let events = storage::read_event_log(env.dir.path(), run).unwrap();
        assert!(format!("{events:?}").contains("not_installed"));
        assert!(format!("{events:?}").contains("Install or update Claude Code"));
    }

    #[test]
    fn cli_exec_error_includes_actionable_guidance_and_stable_code() {
        for (err, expected_code, expected_phrase) in [
            (
                CliError::NotInstalled,
                "not_installed",
                "Install or update Claude Code",
            ),
            (
                CliError::ShimRefused,
                "shim_refused",
                "Install Claude Code natively",
            ),
            (
                CliError::SignedOut,
                "signed_out",
                "Sign in by running `claude` in a terminal",
            ),
            (CliError::Protocol, "cli_protocol_error", "update the CLI"),
        ] {
            let out = cli_exec_error(Engine::Claude, &err);
            assert!(out.0.contains(expected_code), "{err:?} -> {}", out.0);
            assert!(out.0.contains(expected_phrase), "{err:?} -> {}", out.0);
        }
    }
    #[test]
    fn cli_model_arg_omits_default_placeholder() {
        assert_eq!(
            cli_model_arg(&provider_catalog::ModelRef("cli:claude".into())),
            Ok(None)
        );
        assert_eq!(
            cli_model_arg(&provider_catalog::ModelRef("cli:claude/default".into())),
            Ok(None)
        );
        assert_eq!(
            cli_model_arg(&provider_catalog::ModelRef("cli:claude/sonnet".into())),
            Ok(Some("sonnet".into()))
        );
        assert_eq!(
            cli_model_arg(&provider_catalog::ModelRef(
                "cli:claude/claude-sonnet-4-5:latest".into()
            )),
            Ok(Some("claude-sonnet-4-5:latest".into()))
        );
    }

    #[test]
    fn cli_model_arg_rejects_flags_and_unsafe_chars() {
        let too_long = format!("cli:claude/{}", "a".repeat(129));
        for bad in [
            "cli:claude/--dangerously-skip-permissions",
            "cli:claude/-p",
            "cli:claude/sonnet --flag",
            "cli:claude/sonnet\n--evil",
            "cli:claude/sonnet;id",
            too_long.as_str(),
        ] {
            assert!(
                cli_model_arg(&provider_catalog::ModelRef(bad.into())).is_err(),
                "{bad} should be rejected"
            );
        }
    }

    struct PanicHttp;
    #[async_trait]
    impl provider_catalog::ChatProvider for PanicHttp {
        fn id(&self) -> &'static str {
            "fake"
        }
        async fn stream(
            &self,
            _: ChatRequest,
        ) -> Result<
            futures::stream::BoxStream<
                'static,
                Result<provider_catalog::ChatChunk, provider_catalog::ProviderError>,
            >,
            provider_catalog::ProviderError,
        > {
            panic!("CLI turn called HTTP")
        }
        async fn list_models(&self) -> Result<Vec<String>, provider_catalog::ProviderError> {
            Ok(vec![])
        }
    }
}
