//! The public [`AgentLoop`] handle.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::time::Duration;

use agent_router::{ToolSurface, ToolVisibility};
use builtin_tools::BuiltinConfig;
use futures::future::BoxFuture;
use parking_lot::{Mutex, RwLock};
use permission_engine::{PermissionResolver, Policy};
use protocol::event::{RunError, RunFinished, RunStarted};
use protocol::{
    BotId, ChatId, Event, InitiatorKind, PermissionCategory, RunId, TaskId, ToolCallId, UserId,
};
use storage::{Message as DbMessage, Storage, now_ms};
use task_runtime::{RunState, Runtime, RuntimeError, StepStatus};
use tokio::sync::broadcast;
use tool_registry::ToolRegistry;
use uuid::Uuid;

use crate::approval::{LoopGate, grant_detail, grant_target};
use crate::config::{LoopConfig, ModelPrice};
use crate::control::{ControlGate, LoopControl};
use crate::exec::TurnExecutor;
use crate::history::{status_of, step_output, truncate_utf8};
use crate::profile::BotProfile;
use crate::shared::{
    ApprovalScope, COMPUTER_IDENTITY_UNBOUND_NOTICE, COMPUTER_PREPARE_TIMEOUT_NOTICE,
    CategoryDecision, Delivery, EffectivePolicy, Grant, GrantTarget, Grants, LoopError,
    MessageMode, ModelOut, Pending, PendingKind, Providers, QueuedMessage, STEP_MODEL, STEP_NUDGE,
    STEP_TOOLS, STEP_USER, ScheduleWork, Shared, StreamItem, TurnNote, Verdict, initiator_of,
    is_occurrence_kind, kind_for, kind_for_mention, kind_for_schedule, mention_message_id,
    occurrence_kind,
};
use crate::{AUDIT_GRANT_ALWAYS, AUDIT_GRANT_INERT, AUDIT_GRANT_REVOKED};

type Result<T> = std::result::Result<T, LoopError>;

/// What a finished run did (see [`AgentLoop::session_stats`]).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SessionStats {
    /// Model calls the run made.
    pub model_steps: u32,
    /// A safety limit (steps, tokens) closed the run with its tool-less summary.
    pub guard_stopped: bool,
    /// Spend in USD, for calls whose model has a known price.
    pub cost_usd: f64,
}

#[derive(Clone, Copy)]
pub(crate) enum Start {
    Fresh,
    Resume,
}

/// Audit action written for each automatic resume after a restart; its count
/// per run bounds [`AgentLoop::auto_resume_after_restart`].
const AUTO_RESUMED_ACTION: &str = "run.auto_resumed";

/// Audit action that gives one automatic resume attempt back because the run
/// never started (see [`AUTO_RESUMED_ACTION`]).
const AUTO_RESUME_UNUSED_ACTION: &str = "run.auto_resume_unused";

/// Runs bot turns: model -> tool calls -> permission -> execute -> repeat.
///
/// Cheap to clone (shared handles).  Spawning methods must be called inside a
/// Tokio runtime.
#[derive(Clone)]
pub struct AgentLoop {
    pub(crate) sh: Arc<Shared>,
    pub(crate) rt: Arc<Runtime>,
}

/// File access scope of a bot, read from its profile (`[files]`). A caller
/// that is not a known bot gets no file access.
pub(crate) struct LoopFsAccess {
    pub(crate) sh: Weak<Shared>,
}

impl builtin_tools::FsAccessProvider for LoopFsAccess {
    fn scope(&self, bot_id: Option<&str>) -> builtin_tools::FsScope {
        let denied = || builtin_tools::FsScope::Folders(Vec::new());
        let Some(sh) = self.sh.upgrade() else {
            return denied();
        };
        let Some(bot) = bot_id.and_then(|b| b.parse::<Uuid>().ok()).map(BotId) else {
            return denied();
        };
        let Ok(profile) = sh.profile_for(bot) else {
            return denied();
        };
        profile.files.scope(&sh.unset_file_scope())
    }

    fn workspaces_root(&self) -> Option<std::path::PathBuf> {
        self.sh.upgrade()?.workspaces_root.read().clone()
    }

    fn bot_workspace(&self, bot_id: Option<&str>) -> Option<std::path::PathBuf> {
        let sh = self.sh.upgrade()?;
        let bot = bot_id.and_then(|b| b.parse::<Uuid>().ok()).map(BotId)?;
        sh.bot_workspace_dir(bot)
    }

    fn check_write(
        &self,
        bot_id: Option<&str>,
        target_path: &std::path::Path,
        added_bytes: u64,
    ) -> std::result::Result<(), String> {
        use builtin_tools::workspace::{
            WriteBudgetOutcome, WriteWarningKind, dir_size_bytes, evaluate_write_budget,
            host_disk_stats,
        };
        let Some(sh) = self.sh.upgrade() else {
            return Ok(());
        };
        let bot = bot_id.and_then(|b| b.parse::<Uuid>().ok()).map(BotId);
        let (user_id, bot_ws, soft, hard) = if let Some(bot_id) = bot {
            let Ok(Some(bot_row)) = sh.storage.get_bot(bot_id) else {
                return Ok(());
            };
            let ws = sh.bot_workspace_dir(bot_id);
            let rec = sh.storage.get_bot_workspace(bot_id).ok().flatten();
            (
                Some(bot_row.user_id),
                ws,
                rec.as_ref().and_then(|r| r.soft_limit_bytes),
                rec.as_ref().and_then(|r| r.hard_limit_bytes),
            )
        } else {
            (None, None, None, None)
        };
        let settings = user_id
            .and_then(|u| sh.storage.get_workspace_settings(u).ok())
            .unwrap_or_default();
        let in_ws = bot_ws
            .as_ref()
            .is_some_and(|ws| target_path.starts_with(ws));
        let bot_used = if in_ws && (soft.is_some() || hard.is_some()) {
            bot_ws.as_deref().map_or(0, dir_size_bytes)
        } else {
            0
        };
        let (eff_soft, eff_hard) = if in_ws { (soft, hard) } else { (None, None) };
        let disk = host_disk_stats(target_path);
        match evaluate_write_budget(
            bot_used,
            added_bytes,
            eff_soft,
            eff_hard,
            disk,
            [
                settings.warn_percent_1,
                settings.warn_percent_2,
                settings.warn_percent_3,
            ],
            settings.min_free_bytes,
        ) {
            WriteBudgetOutcome::Ok => Ok(()),
            WriteBudgetOutcome::Blocked {
                used_bytes,
                hard_limit_bytes,
                ..
            } => Err(format!(
                "workspace_limit_reached: bot workspace limit ({hard_limit_bytes} bytes) would be exceeded (currently {used_bytes} bytes)"
            )),
            WriteBudgetOutcome::Warn(kind) => {
                let (tag, level) = match kind {
                    WriteWarningKind::DiskPercent {
                        threshold_percent, ..
                    } => ("disk_percent", threshold_percent),
                    WriteWarningKind::LowFreeSpace { .. } => ("low_free_space", 0),
                    WriteWarningKind::BotSoftLimit { .. } => ("bot_soft_limit", 1),
                };
                let key = (bot, tag, level);
                let now = std::time::Instant::now();
                let should_emit = {
                    let mut warned = sh.workspace_warned.lock();
                    let stale = warned
                        .get(&key)
                        .is_none_or(|t| now.duration_since(*t) > Duration::from_secs(300));
                    if stale {
                        warned.insert(key, now);
                    }
                    stale
                };
                if should_emit {
                    let workspace_path = bot_ws
                        .or_else(|| sh.workspaces_root.read().clone())
                        .unwrap_or_else(|| target_path.to_path_buf());
                    let _ = sh
                        .workspace_warnings
                        .send(crate::shared::WorkspaceWarningEvent {
                            bot_id: bot,
                            kind,
                            workspace_path,
                        });
                }
                Ok(())
            }
        }
    }
}

impl AgentLoop {
    /// Build a loop and reload the persisted "always allow" grant rules.
    /// Use [`Self::with_builtin_tools`] to register the built-in tool set.
    #[must_use]
    #[allow(clippy::too_many_lines)] // one struct literal; the test-only hooks count too
    pub fn new(
        storage: Arc<Storage>,
        tools: ToolRegistry,
        providers: Providers,
        cfg: LoopConfig,
    ) -> Self {
        let providers = providers.with_redactor(cfg.redactor.clone());
        let (events, _) = broadcast::channel(4096);
        let (workspace_warnings, _) = broadcast::channel(64);
        let first_gseq = storage.last_gseq().unwrap_or(0);
        let initial_workspaces_root = cfg.workspaces_root.clone();
        // The discovery meta-tools only reveal what the calling bot may see.
        let sh = Arc::new_cyclic(|weak: &Weak<Shared>| {
            let weak = weak.clone();
            let visibility: ToolVisibility = Arc::new(move |ctx, spec| {
                weak.upgrade()
                    .is_some_and(|sh| sh.tool_visible_to_run(&ctx.run_id, spec))
            });
            Shared {
                usage: crate::usage::Ledger::default(),
                storage: Arc::clone(&storage),
                surface: ToolSurface::with_visibility(
                    tools.clone(),
                    cfg.discovery_threshold,
                    visibility,
                ),
                tools,
                fs_unset_denied: RwLock::new(None),
                checkpoint_access: RwLock::new((Vec::new(), Vec::new())),
                providers: RwLock::new(providers),
                global_policy: RwLock::new(cfg.global_policy.clone()),
                policy_locked: std::sync::atomic::AtomicBool::new(false),
                spend: crate::spend::SpendState::default(),
                control: RwLock::new(None),
                computer_provider: RwLock::new(None),
                mission_store: RwLock::new(None),
                mission_handover_notify: Mutex::new(None),
                mission_child_wake: RwLock::new(None),
                mail: Arc::new(builtin_tools::connector_email::MailHandle::new()),
                server_links: RwLock::new(None),
                static_desktop: RwLock::new(None),
                run_computers: Mutex::new(HashMap::new()),
                wait_pc_timers: Mutex::new(HashMap::new()),
                computer_slots: Arc::new(tokio::sync::Semaphore::new(
                    cfg.max_computer_runs
                        .clamp(1, tokio::sync::Semaphore::MAX_PERMITS),
                )),
                resolver: PermissionResolver::new(),
                cfg,
                profiles: RwLock::new(HashMap::new()),
                events,
                runs: Mutex::new(HashMap::new()),
                pending: Mutex::new(HashMap::new()),
                checkout_shots: Mutex::new(HashMap::new()),
                grants: Mutex::new(load_grants(&storage)),
                profile_rules: Mutex::new(crate::site_profiles::load_profile_rules(&storage)),
                active: Mutex::new(HashMap::new()),
                queued: Mutex::new(HashMap::new()),
                mention_chain: Mutex::new(HashMap::new()),
                tasks: Mutex::new(HashMap::new()),
                bg: Mutex::new(Vec::new()),
                summaries: Mutex::new(HashMap::new()),
                gseq: AtomicU64::new(first_gseq),
                emit_gate: Mutex::new(()),
                send_gate: Mutex::new(()),
                shutting_down: AtomicBool::new(false),
                rt: OnceLock::new(),
                spawn_gate: Mutex::new(()),
                skills: OnceLock::new(),
                fill_secrets: OnceLock::new(),
                browser_profiles: OnceLock::new(),
                schedule_owner: RwLock::new(None),
                external_source_owner: RwLock::new(None),
                secret_requests: Mutex::new(HashMap::new()),
                handovers: Mutex::new(HashMap::new()),
                elicitations: Mutex::new(HashMap::new()),
                skill_hints: RwLock::new(None),
                router: crate::router::Router::default(),
                directives: Mutex::new(HashMap::new()),
                user_stopped: Mutex::new(HashSet::new()),
                redirected: Mutex::new(HashSet::new()),
                turn_notes: Mutex::new(HashMap::new()),
                concluded: Mutex::new(crate::shared::RecentRuns::new(crate::shared::CONCLUDED_CAP)),
                approval_paused: Mutex::new(HashSet::new()),
                identity_paused: Mutex::new(HashSet::new()),
                parked: Mutex::new(HashMap::new()),
                exec_gate: Mutex::new(()),
                native_runs: Mutex::new(HashMap::new()),
                approved_hosts: Mutex::new(std::collections::VecDeque::new()),
                workspaces_root: RwLock::new(initial_workspaces_root),
                workspace_warnings,
                workspace_warned: Mutex::new(HashMap::new()),
                #[cfg(test)]
                task_reap_gate: Mutex::new(None),
                #[cfg(test)]
                task_reap_entered: AtomicBool::new(false),
                #[cfg(test)]
                task_reap_done: AtomicBool::new(false),
                #[cfg(test)]
                exec_commit_hook: Mutex::new(None),
                #[cfg(test)]
                stop_split_hook: Mutex::new(None),
                #[cfg(test)]
                stop_released_hook: Mutex::new(None),
                #[cfg(test)]
                legacy_always: AtomicBool::new(false),
            }
        });
        let rt = Arc::new(Runtime::new(
            storage,
            Arc::new(TurnExecutor {
                sh: Arc::clone(&sh),
            }),
        ));
        let _ = sh.rt.set(Arc::downgrade(&rt));
        Self { sh, rt }
    }

    pub(crate) fn from_parts(sh: Arc<Shared>, rt: Arc<Runtime>) -> Self {
        Self { sh, rt }
    }

    /// Register `spawn_subagent` (see the `subagent` module): the model can
    /// delegate tasks to child runs of its own bot.
    #[must_use]
    pub fn with_subagents(self) -> Self {
        let _ = self.sh.tools.register(crate::subagent::tool());
        let _ = self
            .sh
            .tools
            .register(crate::delegation::tool(Arc::clone(&self.sh.storage)));
        self
    }

    /// Register the `skill_*` tools over `index` and put the skills index
    /// (suggested skills first, see [`skills::SkillIndex::prompt_block`]) into
    /// the system prompt of every model call.
    #[must_use]
    pub fn with_skills(self, index: skills::SkillIndex) -> Self {
        for tool in skills::tools(&index) {
            let _ = self.sh.tools.register(tool);
        }
        let _ = self.sh.skills.set(index);
        self
    }

    /// Register the model-callable memory and session tools (`memory_search`,
    /// `session_search`, `memory_save`, `memory_forget`) when
    /// [`LoopConfig::memory`] is configured and enabled. When memory is `None`
    /// or disabled, no memory tools are registered.
    #[must_use]
    pub fn with_memory_tools(self) -> Self {
        if let Some(m) = self.sh.cfg.memory.as_ref().filter(|m| m.enabled) {
            let redactor = self.sh.cfg.redactor.clone();
            let secret_checker: Option<memory_store::tools::SecretChecker> = redactor.map(|r| {
                Arc::new(move |text: &str| r.contains_secret(text))
                    as memory_store::tools::SecretChecker
            });
            for tool in memory_store::tools::tools(
                &m.store,
                &self.sh.storage,
                m.recall_budget_tokens,
                secret_checker.as_ref(),
            ) {
                let _ = self.sh.tools.register(tool);
            }
        }
        self
    }

    /// Tell the loop what is in the foreground (browser page host, application)
    /// so skills that match it are listed as suggested; without a source the
    /// turn's text is matched against skill keywords instead.
    pub fn set_skill_hints(&self, hints: crate::SkillHintFn) {
        *self.sh.skill_hints.write() = Some(hints);
    }

    /// Register the built-in tools (desktop, browser, files, shell, script,
    /// `ask_user`, `todo_write`) into the loop's registry.  The config's
    /// [`ToolGate`](builtin_tools::ToolGate) is replaced by the loop's own, so
    /// tool calls made from `script_run` go through the same resolver and
    /// interactive approval flow as direct calls.
    #[must_use]
    pub fn with_builtin_tools(self, mut cfg: BuiltinConfig) -> Self {
        if cfg.browser.is_none() {
            let profiles = Arc::new(builtin_tools::browser::BrowserProfiles::default());
            cfg.browser_profiles = Some(Arc::clone(&profiles));
            let _ = self.sh.browser_profiles.set(profiles);
        }
        (*self.sh.static_desktop.write()).clone_from(&cfg.desktop);
        cfg.gate = Arc::new(LoopGate {
            sh: Arc::downgrade(&self.sh),
        });
        cfg.control = Some(Arc::new(LoopControl {
            sh: Arc::downgrade(&self.sh),
        }));
        *self.sh.checkpoint_access.write() =
            (cfg.fs_allowed_roots.clone(), cfg.fs_granted_paths.clone());
        // Static roots chosen by the host keep their meaning; otherwise each
        // bot's own file access setting decides.
        if cfg.fs_access.is_none() && cfg.fs_allowed_roots.is_empty() {
            cfg.fs_access = Some(Arc::new(LoopFsAccess {
                sh: Arc::downgrade(&self.sh),
            }));
        }
        if let Some(secrets) = &cfg.fill_secrets {
            let _ = self.sh.fill_secrets.set(Arc::clone(secrets));
        }
        // What a tool shows the model is masked with the loop's own redactor (the vault's values
        // included), also by tools that print what a program wrote (`shell_interactive`).
        if let Some(redactor) = self.sh.cfg.redactor.clone() {
            cfg.output_redactor = Some(Arc::new(move |text: &str| redactor.redact(text)));
        }
        // The tools and the run loop share ONE mail handle, so the host binds the
        // connector once ([`AgentLoop::mail_handle`]) and both see it.
        cfg.mail = Arc::clone(&self.sh.mail);
        if cfg.image_generate.is_none()
            && let Some(wiring) = cfg.image_wiring.take()
        {
            cfg.image_generate = Some(Arc::new(crate::image_generate::LoopImageGenerate {
                sh: Arc::downgrade(&self.sh),
                catalog: wiring.0,
                store: wiring.1,
            }));
        }
        let _ = builtin_tools::register_builtin_tools(&self.sh.tools, cfg);
        self
    }

    /// The late-bound mail connector the built-in tools and the run loop share.
    /// The host binds the connector here once its mail accounts are loaded.
    #[must_use]
    pub fn mail_handle(&self) -> Arc<builtin_tools::connector_email::MailHandle> {
        Arc::clone(&self.sh.mail)
    }

    /// Current filesystem roots and exact credential grants, from the registered file tools.
    #[must_use]
    pub fn checkpoint_access(&self) -> (Vec<std::path::PathBuf>, Vec<std::path::PathBuf>) {
        self.sh.checkpoint_access.read().clone()
    }

    /// Owner-only browser profile UI uses the same drivers as the tools.
    #[must_use]
    pub fn browser_profiles(&self) -> Option<Arc<builtin_tools::browser::BrowserProfiles>> {
        self.sh.browser_profiles.get().cloned()
    }

    /// Decide per call whether bots without an explicit file access mode get
    /// none (`true`, an always-on host) or "This computer" (`false`).
    pub fn set_unset_file_access_denied(&self, denied: impl Fn() -> bool + Send + Sync + 'static) {
        *self.sh.fs_unset_denied.write() = Some(Arc::new(denied));
    }

    /// Configure the shared root directory for per-bot persistent workspaces.
    pub fn set_workspaces_root(&self, root: Option<std::path::PathBuf>) {
        *self.sh.workspaces_root.write() = root;
    }

    /// Subscribe to workspace disk threshold and soft-limit warnings emitted on writes.
    #[must_use]
    pub fn subscribe_workspace_warnings(
        &self,
    ) -> broadcast::Receiver<crate::shared::WorkspaceWarningEvent> {
        self.sh.workspace_warnings.subscribe()
    }

    /// Ensure and return `bot`'s persistent workspace folder when workspaces are enabled.
    #[must_use]
    pub fn bot_workspace_dir(&self, bot: BotId) -> Option<std::path::PathBuf> {
        self.sh.bot_workspace_dir(bot)
    }

    /// Like [`Self::checkpoint_access`] for a run of `bot`: its CURRENT file
    /// access setting decides (folder-only roots; an empty or unusable folder
    /// list denies every path), so narrowing a bot also narrows review/restore.
    #[must_use]
    pub fn checkpoint_access_for(
        &self,
        bot: BotId,
    ) -> (Vec<std::path::PathBuf>, Vec<std::path::PathBuf>) {
        let (mut roots, grants) = self.checkpoint_access();
        let ws = self.sh.bot_workspace_dir(bot);
        match self
            .sh
            .profile_for(bot)
            .map(|p| p.files.scope(&self.sh.unset_file_scope()))
        {
            Ok(builtin_tools::FsScope::Folders(f)) if !f.is_empty() => {
                roots = f;
                if let Some(ws) = ws
                    && !roots.contains(&ws)
                {
                    roots.push(ws);
                }
            }
            // Folder mode without a folder (or an unset mode on a host): workspace only if enabled, else nothing resolves.
            Ok(builtin_tools::FsScope::Folders(_)) => {
                if let Some(ws) = ws {
                    roots = vec![ws];
                } else {
                    roots = vec![self.sh.storage.data_dir().join("__no-folder__")];
                }
            }
            // This computer, or a profile that cannot be read: the static access.
            Ok(builtin_tools::FsScope::Computer) | Err(_) => {}
        }
        (roots, grants)
    }

    /// Apply the production redactor, including its configured source refresher.
    #[must_use]
    pub fn redact_host_text(&self, text: String) -> String {
        self.sh.refresh_redactor();
        self.sh.redact(text)
    }

    /// Register extra tools that need the loop's permission gate (for example
    /// `workflow_run`, whose inner steps must pass the same approval flow as
    /// direct calls). `build` receives that gate.
    #[must_use]
    pub fn with_gated_tools<F>(self, build: F) -> Self
    where
        F: FnOnce(Arc<dyn builtin_tools::ToolGate>) -> Vec<Arc<dyn tool_registry::Tool>>,
    {
        let gate: Arc<dyn builtin_tools::ToolGate> = Arc::new(LoopGate {
            sh: Arc::downgrade(&self.sh),
        });
        for tool in build(gate) {
            let _ = self.sh.tools.register(tool);
        }
        self
    }

    /// Install the desktop control gate (the daemon registers its bridge to the
    /// desktop app here); see [`ControlGate`].
    pub fn set_control_gate(&self, gate: Arc<dyn ControlGate>) {
        *self.sh.control.write() = Some(gate);
    }

    /// Install the runtime computer availability provider (`serve` wires host
    /// display and connected remote PC desktops here).
    pub fn set_computer_provider(&self, provider: Arc<dyn computer_target::ComputerProvider>) {
        *self.sh.computer_provider.write() = Some(provider);
    }

    /// Tell the loop how to ask the scheduler whether the owner wrote schedule `id` (`serve` wires
    /// the schedule store's recorded author here). The Full lane serves only schedules and
    /// triggers the owner wrote; without it none counts.
    pub fn set_schedule_owner_check(&self, check: crate::shared::ScheduleOwnerCheck) {
        *self.sh.schedule_owner.write() = Some(check);
    }

    /// Tell the loop how to ask whether the owner set up the incoming webhook or the mail
    /// channel behind a run that has no schedule (the daemon wires its own records here). A
    /// run that came in through a source nobody vouches for keeps its once-only cards.
    pub fn set_external_source_check(&self, check: crate::shared::ExternalSourceCheck) {
        *self.sh.external_source_owner.write() = Some(check);
    }

    /// Install the mission ledger (`serve` wires the daemon's `missions.db` here).
    pub fn set_mission_store(&self, store: Arc<missions::MissionStore>) {
        *self.sh.mission_store.write() = Some(store);
    }

    /// Called when a mission parks a CAPTCHA or phone step for the owner on the live page.
    pub fn set_mission_handover_notify(&self, hook: crate::shared::MissionHandoverNotifyHook) {
        *self.sh.mission_handover_notify.lock() = Some(hook);
    }

    /// Deliver child-run finishes to the mission supervisor's wake loop.
    pub fn set_mission_child_wake(&self, sink: Arc<dyn missions::ChildWakeSink>) {
        *self.sh.mission_child_wake.write() = Some(sink);
    }

    /// Stop delivering child-run finishes (leader hand-off or missions shutdown).
    pub fn clear_mission_child_wake(&self) {
        *self.sh.mission_child_wake.write() = None;
    }

    /// Install the paired servers a bot may use as its own computer
    /// (`[runtime].computer = "server:<key>"`) while its brain stays here.
    pub fn set_server_links(&self, links: Arc<dyn builtin_tools::pc::ServerLinks>) {
        *self.sh.server_links.write() = Some(links);
    }

    /// Names of the registered tools, sorted.
    #[must_use]
    pub fn tool_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self.sh.tools.list().into_iter().map(|s| s.name).collect();
        names.sort();
        names
    }

    /// Configured memory store, if the memory hook is attached to this loop.
    #[must_use]
    pub fn memory_store(&self) -> Option<Arc<memory_store::MemoryStore>> {
        self.sh.cfg.memory.as_ref().map(|m| Arc::clone(&m.store))
    }

    /// Recall token budget configured on this loop (defaults to 800).
    #[must_use]
    pub fn memory_recall_budget_tokens(&self) -> usize {
        self.sh
            .cfg
            .memory
            .as_ref()
            .map_or(800, |m| m.recall_budget_tokens)
    }

    /// Mask registered secrets in external data before an authorized source
    /// adapter persists or embeds it. Source adapters refresh the secret
    /// snapshot once per admitted batch with [`Self::refresh_external_redactor`].
    #[must_use]
    pub fn redact_external_text(&self, text: String) -> String {
        self.sh.redact(text)
    }

    /// Refresh registered secrets once before admitting an external source
    /// batch. Individual lines can then be redacted without secret-store I/O.
    pub fn refresh_external_redactor(&self) {
        self.sh.refresh_redactor();
    }

    /// The loop's tool registry (cheap clone). MCP servers register their
    /// tools here, so a turn can call them.
    #[must_use]
    pub fn tool_registry(&self) -> ToolRegistry {
        self.sh.tools.clone()
    }

    /// Whether the Full access lane is on for this run of the daemon, and why it is off when the
    /// operator's setting could not be read ([`crate::FullLaneSwitch`]).
    #[must_use]
    pub fn full_access_lane(&self) -> crate::FullLaneSwitch {
        crate::FullLaneSwitch {
            enabled: self.sh.cfg.full_access_lane,
            problem: self.sh.cfg.full_access_lane_problem.clone(),
        }
    }

    /// Audit outgoing card coverage against the registry actually assembled by
    /// the host, including optional and dynamically registered tools.
    /// # Errors
    /// Names the first schema field omitted by its outgoing payload renderer.
    pub fn audit_egress_card_schemas(&self) -> std::result::Result<Vec<String>, String> {
        let mut audited = Vec::new();
        for spec in self
            .sh
            .tools
            .list()
            .into_iter()
            .filter(|s| s.content.egress)
        {
            let Some(properties) = spec
                .input_schema
                .get("properties")
                .and_then(serde_json::Value::as_object)
            else {
                continue;
            };
            let input = serde_json::Value::Object(
                properties
                    .keys()
                    .map(|key| {
                        (
                            key.clone(),
                            serde_json::Value::String(format!("SNTNL_{key}_END")),
                        )
                    })
                    .collect(),
            );
            let (_, payload, _) = crate::taint::egress_payload(&spec.name, &input);
            for key in properties.keys() {
                if !payload.contains(&format!("SNTNL_{key}_END")) {
                    return Err(format!("{} omits outgoing schema field {key}", spec.name));
                }
            }
            audited.push(spec.name);
        }
        Ok(audited)
    }

    /// The loop's providers (cheap clone).
    #[must_use]
    pub fn providers(&self) -> Providers {
        self.sh.providers.read().clone()
    }

    /// Whether this bot has at least one reachable model in its configured chain.
    /// Unknown/CLI endpoints remain eligible; this is an availability check, never permission.
    ///
    /// # Errors
    /// Returns an error when the bot profile cannot be read.
    pub async fn model_connection_available(
        &self,
        bot_id: BotId,
    ) -> std::result::Result<bool, String> {
        let profile = self.sh.profile_for(bot_id)?;
        let providers = self.providers();
        let rows = providers.connectivity.check().await;
        Ok(std::iter::once(&profile.models.executor)
            .chain(&profile.models.fallback)
            .any(|model| {
                let id = provider_catalog::ModelRef(model.clone());
                let id = id.provider().unwrap_or(providers.default_id());
                !rows.iter().any(|r| r.id == id && !r.reachable)
            }))
    }

    /// Replace the providers (after `POST /v1/providers/reload`); runs already
    /// streaming keep the provider they started with.
    pub fn set_providers(&self, providers: Providers) {
        *self.sh.providers.write() = providers.with_redactor(self.sh.cfg.redactor.clone());
        // The K2 embedder and the K3 classifier come from the providers.
        self.sh.router.reset();
    }

    /// Whether run `run_id` is the owner's own chat turn on a Full bot: the runs that get the bot
    /// management tools without the "Can create bots" switch. The daemon asks again on every
    /// call; an unknown run is `false`.
    #[must_use]
    pub fn bot_tools_offered_to_run(&self, run_id: &str) -> bool {
        let Ok(id) = run_id.parse::<uuid::Uuid>() else {
            return false;
        };
        self.sh
            .runs
            .lock()
            .get(&protocol::RunId(id))
            .cloned()
            .is_some_and(|ctx| self.sh.bot_tools_offered(&ctx))
    }

    /// The workspace-wide default permission policy.
    #[must_use]
    pub fn global_policy(&self) -> Policy {
        self.sh.global_policy.read().clone()
    }

    /// Resolve query-embedding egress in the actual active run's policy scope.
    /// Unknown/cross-bot run IDs fail closed. Owner source opt-in remains an
    /// independent host requirement; generic tool grants are not consulted.
    #[must_use]
    pub fn embedding_egress_decision(
        &self,
        bot_id: BotId,
        run_id: &str,
    ) -> permission_engine::Decision {
        use permission_engine::{ActionRequest, Decision};
        let Ok(run_id) = run_id.parse::<Uuid>().map(RunId) else {
            return Decision::Deny;
        };
        let _gate = self.sh.exec_gate.lock();
        // Never reconstruct a context from a caller-supplied persisted run ID.
        // Only a currently executing run may exercise its captured initiator
        // and inherited subagent policy.
        if self.rt.state(run_id).ok() != Some(RunState::Running) {
            return Decision::Deny;
        }
        let Some(ctx) = self
            .sh
            .runs
            .lock()
            .get(&run_id)
            .filter(|ctx| ctx.bot_id == bot_id)
            .cloned()
        else {
            return Decision::Deny;
        };
        if self
            .sh
            .policy_locked
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Decision::Deny;
        }
        let Ok(current) = self.sh.profile_for(bot_id) else {
            return Decision::Deny;
        };
        let policy = self.sh.global_policy.read();
        let request = ActionRequest {
            cwd: None,
            category: PermissionCategory::Remote,
            raw_command: String::new(),
            initiator: ctx.initiator,
        };
        self.sh
            .resolver
            .resolve(&policy, ctx.bot_policy.as_ref(), None, &request)
            .stricter(
                self.sh
                    .resolver
                    .resolve(&policy, current.policy().as_ref(), None, &request),
            )
    }

    /// Replace the workspace-wide default policy.
    ///
    /// Bumps the policy revision, then denies pending approvals that the new
    /// policy hard-denies (the tool is not run and no grant is created). The
    /// next tool call of every run sees the new policy.
    pub fn set_global_policy(&self, policy: Policy) {
        // Same mutex the approve path holds for its post-approve recheck and
        // again immediately before the tool runs. A deny cannot land in the
        // gap where the command would still run and an `Always` grant stick.
        let _gate = self.sh.exec_gate.lock();
        crate::approval::install_global_policy(&self.sh, policy);
    }

    /// Lock (or unlock) deny-all mode: while locked every tool decision except
    /// agent-internal `Meta` tools is `Deny`, bot-specific policies included.
    pub fn set_policy_locked(&self, locked: bool) {
        self.sh
            .policy_locked
            .store(locked, std::sync::atomic::Ordering::SeqCst);
    }

    /// USD price of `model` (full `provider/model` reference): the loop config's
    /// override, else the price the providers' catalog carries.
    #[must_use]
    pub fn price_for(&self, model: &str) -> Option<ModelPrice> {
        self.sh.price_for(model)
    }

    /// The monthly spending limit in USD (`None` = off).
    #[must_use]
    pub fn spend_limit(&self) -> Option<f64> {
        *self.sh.spend.limit.read()
    }

    /// Set or clear the monthly spending limit. Effective for the next model
    /// call of every run; the caller validates the value and persists it.
    pub fn set_spend_limit(&self, limit_usd: Option<f64>) {
        *self.sh.spend.limit.write() = limit_usd;
        // A new limit starts a fresh 80% warning cycle.
        *self.sh.spend.warned_month.lock() = None;
    }

    /// Month-to-date spend of `user` (local calendar month).
    ///
    /// # Errors
    /// Fails on a database error.
    pub fn spend_status(
        &self,
        user: protocol::UserId,
    ) -> storage::Result<crate::spend::SpendStatus> {
        crate::spend::spend_status(&self.sh.storage, user, storage::now_ms())
    }

    /// Owner kill switch: end every running native-tools engine process of
    /// `bot_id` (the whole process tree). Returns how many were signalled.
    #[allow(clippy::must_use_candidate)] // Callers may ignore the count.
    pub fn kill_native_runs(&self, bot_id: BotId) -> usize {
        let runs = self
            .sh
            .native_runs
            .lock()
            .remove(&bot_id)
            .unwrap_or_default();
        for (_, token) in &runs {
            token.cancel();
        }
        runs.len()
    }

    /// Drop the cached profile of `bot_id` so the next run reads the bot row
    /// again (used after the owner changes the bot's memory settings).
    pub fn forget_profile(&self, bot_id: BotId) {
        self.sh.profiles.write().remove(&bot_id);
    }

    /// A bot was deleted: drop what the loop holds in memory for it, its registered profile, its
    /// "always allow" rules and its per-site rules (their audit entries stay: the audit log is
    /// append-only).
    pub fn forget_bot(&self, bot_id: BotId) {
        self.forget_profile(bot_id);
        self.sh.profile_rules.lock().retain(|(b, _)| *b != bot_id);
        self.sh.grants.lock().always.retain(|g| g.bot_id != bot_id);
    }

    /// Whether a run of `bot_id` is alive in this loop right now (a turn, a subagent, a
    /// native-tools engine process), or a run of any bot in one of its `chats` (another bot
    /// answering an `@mention` there), whatever its database row says. Deleting the bot waits
    /// for it. Takes no lock that is held across a storage call (the delete asks from inside
    /// its write transaction).
    #[must_use]
    pub fn bot_has_live_run(&self, bot_id: BotId, chats: &[ChatId]) -> bool {
        self.sh
            .runs
            .lock()
            .values()
            .any(|ctx| ctx.bot_id == bot_id || chats.contains(&ctx.chat_id))
            || self
                .sh
                .native_runs
                .lock()
                .get(&bot_id)
                .is_some_and(|runs| !runs.is_empty())
    }

    /// How many "always allow" and per-site rules a bot has (what deleting it would drop).
    #[must_use]
    pub fn count_standing_rules(&self, bot_id: BotId) -> usize {
        self.list_grants(bot_id).len() + self.list_profile_rules(bot_id).len()
    }

    /// Register the profile used by `bot_id` (otherwise the bot row's JSON
    /// `config` is parsed as a profile).
    pub fn add_profile(&self, bot_id: BotId, profile: BotProfile) {
        self.sh.profiles.write().insert(bot_id, Arc::new(profile));
        self.sh.router.reset_bot(bot_id);
    }

    /// Wire saved workflows into the loop: registers `workflow_run` /
    /// `workflow_list` (their inner steps pass the loop's approval flow), lets
    /// the decision ladder route requests to workflows and replay them without
    /// a model call, and forwards the replay's events to the run's stream.
    /// `handles.tools` is replaced by the loop's own registry.
    #[must_use]
    pub fn with_workflows(
        self,
        store: workflow_replay::WorkflowStore,
        mut handles: workflow_replay::Handles,
    ) -> Self {
        handles.tools = self.sh.tools.clone();
        let weak = Arc::downgrade(&self.sh);
        let opts = workflow_replay::ReplayOptions {
            events: Some(Arc::new(move |ev: Event| {
                let Some(sh) = weak.upgrade() else { return };
                let Some(run_id) = crate::router::event_run_id(&ev) else {
                    return;
                };
                let ctx = sh.runs.lock().get(&run_id).cloned();
                if let Some(ctx) = ctx {
                    sh.emit(&ctx, ev);
                }
            })),
            // Same control gate as the desktop/browser tools: a replay is refused
            // while the human has the wheel.
            control: Some(Arc::new(LoopControl {
                sh: Arc::downgrade(&self.sh),
            })),
            fill_secrets: self.sh.fill_secrets.get().cloned(),
            ..workflow_replay::ReplayOptions::default()
        };
        let (s2, h2, o2) = (store.clone(), handles.clone(), opts.clone());
        let this = self.with_gated_tools(|gate| workflow_replay::tools(s2, h2, gate, o2));
        let _ = this.sh.router.workflows.set(crate::router::WorkflowWiring {
            store,
            handles,
            opts,
        });
        this
    }

    /// A saved workflow was edited or deleted: drop the routes cached for it
    /// (K1) and rebuild the router's candidates at the next turn.
    pub fn workflow_changed(&self, name: &str) {
        self.sh.router.workflow_changed(name);
    }

    /// Cache the route a succeeded run took (`POST /v1/runs/{id}/remember`):
    /// the same request text then goes straight there (K1).  A run whose model
    /// ran a saved workflow (`workflow_run`) remembers that workflow.  Returns
    /// the remembered route as JSON (tagged by `kind`).
    ///
    /// # Errors
    /// [`LoopError::NotFound`] for an unknown run, [`LoopError::Router`] when
    /// the run is not eligible (not succeeded, a subagent, no route or
    /// workflow, router disabled) or the cache refuses it.
    pub fn remember_route(&self, run_id: RunId) -> Result<serde_json::Value> {
        let route = self.sh.remember_route(run_id)?;
        Ok(serde_json::to_value(route).unwrap_or(serde_json::Value::Null))
    }

    /// Whether [`AgentLoop::remember_route`] would accept `run_id` (same
    /// checks, nothing is cached).
    #[must_use]
    pub fn can_remember(&self, run_id: RunId) -> bool {
        self.sh.can_remember(run_id)
    }

    /// Subscribe to the live event stream of all runs (events are also
    /// appended to each run's NDJSON log).
    #[must_use]
    pub fn subscribe(&self) -> broadcast::Receiver<StreamItem> {
        self.sh.events.subscribe()
    }

    /// Append `event` to `run_id`'s durable event log and broadcast it on
    /// [`Self::subscribe`]. Used for post-run actions (such as checkpoint restore)
    /// when `run_id` is no longer active.
    pub fn emit_run_event(&self, run_id: RunId, event: Event) {
        if let Some(ctx) = self.sh.runs.lock().get(&run_id).cloned() {
            self.sh.emit(&ctx, event);
            return;
        }
        let parent_run_id = self
            .sh
            .storage
            .get_run(run_id)
            .ok()
            .flatten()
            .and_then(|r| r.parent_run_id);
        let journal = self
            .sh
            .cfg
            .journal
            .get_or_init(|| storage::EventJournal::fs(Arc::clone(&self.sh.storage)));
        let gate = self.sh.emit_gate.lock();
        journal.flush();
        let next_seq = storage::read_event_log(self.sh.storage.data_dir(), run_id)
            .map_or(0, |v| v.last().map_or(0, |e| e.seq + 1));
        let env = protocol::Envelope::new(next_seq, event).with_parent(parent_run_id);
        let gseq = self.sh.gseq.fetch_add(1, Ordering::SeqCst) + 1;
        journal.append(storage::JournalRecord {
            gseq,
            run_id,
            envelope: env.clone(),
        });
        let ticket = self.sh.send_gate.lock();
        drop(gate);
        journal.flush();
        let _ = self.sh.events.send(StreamItem {
            gseq,
            run_id,
            envelope: env,
        });
        drop(ticket);
    }

    /// The durable runtime (state queries, etc.).
    #[must_use]
    pub fn runtime(&self) -> &Arc<Runtime> {
        &self.rt
    }

    /// Start a turn for a human message and return its run id immediately;
    /// the turn runs in the background.
    ///
    /// # Errors
    /// Fails if the chat / bot profile is missing, the chat already has an
    /// active turn ([`LoopError::Busy`]) or storage fails.
    pub fn run_turn(&self, chat_id: ChatId, user_message: &str) -> Result<RunId> {
        self.run_turn_as(chat_id, user_message, InitiatorKind::Human)
    }

    /// Like [`Self::run_turn`] with an explicit initiator kind (policy rules
    /// can depend on it, ADR-0012).
    ///
    /// # Errors
    /// As [`Self::run_turn`].
    pub fn run_turn_as(
        &self,
        chat_id: ChatId,
        user_message: &str,
        initiator: InitiatorKind,
    ) -> Result<RunId> {
        self.start_turn(chat_id, user_message, &kind_for(initiator), None, None)
    }

    /// Start one session of mission `mission_id`: an ordinary turn in the mission's
    /// chat whose first message is `brief`, built by the missions supervisor from
    /// the ledger. The run kind is `turn:mission:<id>` (so the loop knows to offer
    /// the `mission_*` tools and to start from an untrusted-exposure state: the
    /// ledger holds text earlier sessions copied from pages and mails).
    ///
    /// The brief is stored with the source `mission_brief`, never `owner`: it carries
    /// ledger text that earlier sessions copied from pages and mails, so it must not count
    /// as the owner's words (named sites, typed URLs, "words the owner typed") anywhere
    /// the approval code reads them. Only the goal the owner wrote when starting the mission
    /// is tagged `owner` (by the route). The run's initiator is [`InitiatorKind::Mission`]:
    /// the Full level's unattended autonomy comes from the narrow waivers of
    /// `Shared::mission_full_started`, whose bot is checked to be at the Full level before
    /// every session ([`Self::bot_is_full`]); the brief fences every ledger value as data
    /// (`missions::brief`).
    ///
    /// # Errors
    /// As [`Self::run_turn`]; [`LoopError::Busy`] while the chat has an active turn.
    pub fn run_mission_session(
        &self,
        chat_id: ChatId,
        mission_id: &str,
        brief: &str,
    ) -> Result<RunId> {
        self.start_turn_from(
            chat_id,
            brief,
            &missions::run_kind(mission_id),
            None,
            None,
            "mission_brief",
        )
    }

    /// Wire missions into this loop: the ledger store (for parking CAPTCHA / 2FA items
    /// and the one-batch question rule) and the `mission_*` tools, whose mission is found
    /// from the calling run's kind. `checks` tells `mission_wait` which mail identity and
    /// webhooks the bot has (`None`: timers only). Returns how many tools were registered.
    pub fn enable_missions(
        &self,
        store: &Arc<missions::MissionStore>,
        clock: &Arc<dyn missions::supervisor::Clock>,
        checks: Option<&Arc<dyn missions::wake::WakeChecks>>,
    ) -> usize {
        self.set_mission_store(Arc::clone(store));
        let storage = Arc::clone(&self.sh.storage);
        let resolve: missions::tools::Resolver = Arc::new(move |run_id| {
            let id = Uuid::parse_str(run_id).ok()?;
            let run = storage.get_run(RunId(id)).ok().flatten()?;
            missions::mission_of_kind(&run.kind).map(str::to_owned)
        });
        let registry = self.sh.tools.clone();
        // `mission_create` is the chat-side door into missions; it is not one of the session
        // tools (it is offered only to the owner's Full-level chat, see `mission_start`).
        registry.register(Arc::new(crate::mission_start::tool(Arc::downgrade(
            &self.sh,
        ))));
        missions::tools::tools(store, &resolve, clock, checks)
            .into_iter()
            .filter(|t| registry.register(Arc::clone(t)))
            .count()
    }

    /// Model calls one run may make before the step guard closes it (the length of a
    /// mission session; the supervisor chains the next one).
    #[must_use]
    pub fn session_max_steps(&self) -> u32 {
        self.sh.cfg.guards.max_steps
    }

    /// Whether the bot's permission preset is the Full level (a mission runs
    /// unattended only there).
    #[must_use]
    pub fn bot_is_full(&self, bot: BotId) -> bool {
        self.sh
            .profile_for(bot)
            .is_ok_and(|p| p.permissions.mode() == permission_engine::AutonomyMode::Full)
    }

    /// What a finished run did, for the missions supervisor: model calls made,
    /// whether a safety limit closed it, and its spend when the model has a known price.
    #[must_use]
    pub fn session_stats(&self, run_id: RunId) -> SessionStats {
        let steps = self.sh.storage.list_steps(run_id).unwrap_or_default();
        let model: Vec<ModelOut> = steps
            .iter()
            .filter(|s| s.name == STEP_MODEL)
            .filter_map(step_output::<ModelOut>)
            .collect();
        // Subagents (and their own subagents) spend the mission's budget too: a session
        // cannot escape `max_model_steps` or `max_cost_usd` by delegating the work.
        let descendants: Vec<ModelOut> = crate::subagent::descendant_runs(&self.sh.storage, run_id)
            .into_iter()
            .flat_map(|kid| self.sh.storage.list_steps(kid).unwrap_or_default())
            .filter(|s| s.name == STEP_MODEL)
            .filter_map(|s| step_output::<ModelOut>(&s))
            .collect();
        let cost_usd = model
            .iter()
            .chain(&descendants)
            .filter_map(|m| {
                let u = m.usage.as_ref()?;
                self.sh
                    .price_for(&m.model)
                    .map(|p| p.cost(u.prompt_tokens, u.completion_tokens, u.cached_tokens))
            })
            .sum();
        SessionStats {
            model_steps: u32::try_from(model.len() + descendants.len()).unwrap_or(u32::MAX),
            guard_stopped: model.last().is_some_and(|m| m.stopped_by_guard),
            cost_usd,
        }
    }

    /// Whether this bot's model is a coding CLI (the executor, a fallback, or the default
    /// provider the executor falls back to). Such a bot cannot take a run that comes from
    /// outside (a signed webhook): a CLI session runs its own tools outside the per-call gate,
    /// so the daemon refuses to start one on text a stranger sent (see `exec_cli_watched`).
    #[must_use]
    pub fn bot_runs_on_cli(&self, bot: BotId) -> bool {
        let Ok(profile) = self.sh.profile_for(bot) else {
            return false;
        };
        let models = &profile.models;
        std::iter::once(&models.executor)
            .chain(&models.fallback)
            .any(|m| m.starts_with("cli:"))
            || (!models.executor.contains('/')
                && self.sh.providers.read().default_id().starts_with("cli:"))
    }

    /// The closing answer of a mission session whose bot runs its own tools through a CLI
    /// (`native_tools`). Such a session cannot call the `mission_*` tools, so its work never
    /// shows in the ledger; the answer is the only account of it. `None` for any other bot,
    /// or when the session said nothing.
    #[must_use]
    pub fn native_session_summary(&self, run_id: RunId) -> Option<String> {
        let run = self.sh.storage.get_run(run_id).ok().flatten()?;
        let profile = self.sh.profile_for(run.bot_id).ok()?;
        if profile.engine.mode != cli_provider::EngineMode::NativeTools {
            return None;
        }
        let steps = self.sh.storage.list_steps(run_id).ok()?;
        let last = steps
            .iter()
            .rev()
            .filter(|s| s.name == STEP_MODEL)
            .find_map(step_output::<ModelOut>)?;
        let text = last.text.trim();
        (!text.is_empty()).then(|| text.to_owned())
    }

    /// Human-only replay entry: parameter values never enter persisted turn
    /// text, route inputs or model context. Lost memory (restart) fails closed.
    ///
    /// # Errors
    /// Invalid parameters, missing redaction, or the usual turn-start errors.
    pub fn run_workflow(
        &self,
        chat_id: ChatId,
        name: &str,
        params: BTreeMap<String, String>,
    ) -> Result<RunId> {
        if self.sh.cfg.safe_mode {
            return Err(LoopError::Router(
                "workflows are disabled in safe mode".into(),
            ));
        }
        let chat = self
            .sh
            .storage
            .get_chat(chat_id)?
            .ok_or_else(|| LoopError::NotFound("chat".into()))?;
        if !self
            .sh
            .profile_for(chat.bot_id)
            .map_err(LoopError::Profile)?
            .router
            .enabled
        {
            return Err(LoopError::Router(
                "workflow commands require the bot router".into(),
            ));
        }
        let wiring = self
            .sh
            .router
            .workflows
            .get()
            .ok_or_else(|| LoopError::Router("workflows unavailable".into()))?;
        let wf = wiring
            .store
            .for_bot(&chat.bot_id.to_string())
            .and_then(|store| store.get(name))
            .map_err(|_| LoopError::Router("workflow unavailable for this bot".into()))?;
        wf.bind_params(
            &params
                .iter()
                .map(|(k, v)| (k.clone(), serde_json::Value::String(v.clone())))
                .collect(),
        )
        .map_err(|_| LoopError::Router("invalid workflow parameters".into()))?;
        let redactor = self
            .sh
            .cfg
            .redactor
            .as_ref()
            .ok_or_else(|| LoopError::Router("redaction unavailable".into()))?;
        // The shared redactor deliberately ignores short strings. Refuse them
        // here instead of allowing credentials in echoed errors or approvals.
        if params.values().any(|v| v.len() < 6) {
            return Err(LoopError::Router(
                "runtime values must contain at least six bytes for safe redaction".into(),
            ));
        }
        for value in params.values() {
            redactor.register(value);
        }
        let ticket = Uuid::now_v7().to_string();
        self.sh.router.human_replays.lock().insert(
            ticket.clone(),
            crate::router::HumanReplay {
                bot: chat.bot_id,
                run: None,
                name: name.to_owned(),
                params,
            },
        );
        let result = self.start_turn(
            chat_id,
            &format!("Run workflow {name}"),
            &kind_for(InitiatorKind::Human),
            Some(ScheduleWork::Workflow {
                name: name.to_owned(),
                params: BTreeMap::from([("__human_replay".into(), ticket.clone())]),
            }),
            None,
        );
        if result.is_err() {
            self.sh.router.human_replays.lock().remove(&ticket);
        }
        result
    }

    /// Registry restricted to the tools visible to this bot.
    ///
    /// # Errors
    /// The bot profile is missing or invalid.
    pub fn workflow_recording_tools(&self, bot: BotId) -> Result<ToolRegistry> {
        let profile = self.sh.profile_for(bot).map_err(LoopError::Profile)?;
        let registry = ToolRegistry::new();
        for spec in self.sh.visible_specs(&profile, bot) {
            if let Some(tool) = self.sh.tools.get(&spec.name) {
                registry.register(tool);
            }
        }
        Ok(registry)
    }

    /// Whether every user message of this top-level run came from the owner
    /// (desktop app or the paired admin desktop). Token-only clients,
    /// Telegram and peers do not count. Fails closed.
    #[must_use]
    pub fn workflow_run_owner_started(&self, run: &storage::Run) -> bool {
        crate::approval::owner_started_run(&self.sh.storage, run.id, run.parent_run_id)
    }

    /// Whether this run carried untrusted or private content before or while
    /// it ran, rebuilt from storage (parent chain, child runs, prior chat
    /// provenance, persisted exposure facts). The in-memory taint set is lost
    /// on restart and is not shared with subagents, so a recording must not
    /// rely on it. Fails closed when the run has no chat.
    #[must_use]
    pub fn workflow_run_carried_exposure(&self, run: &storage::Run) -> bool {
        let Some(chat_id) = run.chat_id else {
            return true;
        };
        let mut taint = self.sh.initial_taint(run, chat_id);
        // `initial_taint` only sees the bounded model-context window; a
        // tainted earlier message may have scrolled out of it. Recording
        // looks at every earlier message and fails closed on a storage error.
        match self
            .sh
            .storage
            .chat_exposure_until(chat_id, run.id, run.created_at_ms)
        {
            Ok((untrusted, private, _)) => taint.exposure.observe(untrusted, private),
            Err(_) => return true,
        }
        taint.exposure != permission_engine::ContentExposure::clean()
    }

    /// Test strings with the loop's current known-value and pattern redactor.
    #[must_use]
    pub fn workflow_contains_secret(&self, value: &str) -> bool {
        self.sh
            .cfg
            .redactor
            .as_ref()
            .is_some_and(|r| r.contains_secret(value))
    }

    /// Start an external MCP task in a fresh, isolated chat. The credential id
    /// is public attribution, never the bearer. Every tool requires one-time
    /// owner approval, including reads and inherited child calls.
    ///
    /// # Errors
    /// Existing chat history, unavailable bot, invalid task, or storage error.
    pub fn run_external(
        &self,
        chat_id: ChatId,
        credential_id: Uuid,
        work: ScheduleWork,
    ) -> Result<RunId> {
        if self.sh.cfg.safe_mode && !matches!(work, ScheduleWork::Prompt(_)) {
            return Err(LoopError::Profile(
                "tool calls are disabled in safe mode".into(),
            ));
        }
        let text = match &work {
            ScheduleWork::Prompt(text) => text.clone(),
            ScheduleWork::Tool { .. } => "External agent requested a computer tool call.".into(),
            ScheduleWork::Workflow { .. } => {
                return Err(LoopError::Profile(
                    "external workflow directives are not supported".into(),
                ));
            }
        };
        let directive = (!matches!(work, ScheduleWork::Prompt(_))).then_some(work);
        self.start_turn(
            chat_id,
            &text,
            &format!("turn:external_agent:{credential_id}"),
            directive,
            None,
        )
    }

    /// Start a run on behalf of schedule `schedule_id` (initiator
    /// [`InitiatorKind::Schedule`]) and return its run id; the run goes on in
    /// the background.  `work` says what it does: a normal prompt turn, a saved
    /// workflow replayed through the loop's permission gate, or one tool call
    /// through the same gate.  Approvals apply as for any run; when nobody
    /// answers within [`LoopConfig::schedule_approval_timeout`] the run
    /// pauses (resumable with [`Self::resume`]).  `RunStarted` carries the
    /// `schedule_id`.
    ///
    /// # Errors
    /// As [`Self::run_turn`].
    pub fn run_scheduled(
        &self,
        chat_id: ChatId,
        schedule_id: TaskId,
        work: ScheduleWork,
    ) -> Result<RunId> {
        if self.sh.cfg.safe_mode && !matches!(work, ScheduleWork::Prompt(_)) {
            return Err(LoopError::Profile(
                "scheduled tools and workflows are disabled in safe mode".into(),
            ));
        }
        let text = match &work {
            ScheduleWork::Prompt(t) => t.clone(),
            ScheduleWork::Workflow { name, params } => {
                format!("Scheduled: run the saved workflow `{name}` with {params:?}.")
            }
            ScheduleWork::Tool { name, input } => {
                format!("Scheduled: call the tool `{name}` with {input}.")
            }
        };
        let directive = (!matches!(work, ScheduleWork::Prompt(_))).then_some(work);
        self.start_turn(
            chat_id,
            &text,
            &kind_for_schedule(schedule_id),
            directive,
            None,
        )
    }

    /// Like [`Self::run_scheduled`] for occurrence `due_ms` of the schedule, attempt
    /// `attempt`. The key `schedule:due:attempt` is stored in the run's durable
    /// `kind`: starting the same key again (a retry after a restart, a double
    /// click) returns the EXISTING run instead of creating a second one.
    ///
    /// # Errors
    /// As [`Self::run_scheduled`].
    pub fn run_scheduled_occurrence(
        &self,
        chat_id: ChatId,
        schedule_id: TaskId,
        due_ms: i64,
        attempt: u32,
        work: ScheduleWork,
    ) -> Result<RunId> {
        let kind = occurrence_kind(false, schedule_id, due_ms, attempt);
        if let Some(run) = self.existing_occurrence_run(chat_id, &kind)? {
            return Ok(run);
        }
        let text = Self::scheduled_text(&work);
        let directive = (!matches!(work, ScheduleWork::Prompt(_))).then_some(work);
        self.start_turn(chat_id, &text, &kind, directive, None)
    }

    /// [`Self::run_scheduled_external`] with the idempotency key of
    /// [`Self::run_scheduled_occurrence`].
    ///
    /// # Errors
    /// As [`Self::run_scheduled_external`].
    pub fn run_scheduled_external_occurrence(
        &self,
        chat_id: ChatId,
        schedule_id: TaskId,
        due_ms: i64,
        attempt: u32,
        work: ScheduleWork,
        note: Option<&str>,
    ) -> Result<RunId> {
        let kind = occurrence_kind(true, schedule_id, due_ms, attempt);
        if let Some(run) = self.existing_occurrence_run(chat_id, &kind)? {
            return Ok(run);
        }
        self.run_scheduled_external_kind(chat_id, work, note, &kind)
    }

    fn scheduled_text(work: &ScheduleWork) -> String {
        match work {
            ScheduleWork::Prompt(t) => t.clone(),
            ScheduleWork::Workflow { name, params } => {
                format!("Scheduled: run the saved workflow `{name}` with {params:?}.")
            }
            ScheduleWork::Tool { name, input } => {
                format!("Scheduled: call the tool `{name}` with {input}.")
            }
        }
    }

    /// The run already started under occurrence key `kind`, if any.
    fn existing_occurrence_run(&self, chat_id: ChatId, kind: &str) -> Result<Option<RunId>> {
        if !is_occurrence_kind(kind) {
            return Ok(None);
        }
        let Some(chat) = self.sh.storage.get_chat(chat_id)? else {
            return Ok(None);
        };
        Ok(self
            .sh
            .storage
            .find_run_by_kind(chat.user_id, kind)?
            .map(|r| r.id))
    }

    /// Start a run from an incoming webhook. `envelope` is data (a JSON
    /// string), not a tool directive. The kind is `incoming_webhook`, which
    /// [`initiator_of`](crate::shared::initiator_of) treats as an external
    /// schedule: the router does not parse it, and tool approvals stay
    /// once-only.
    ///
    /// The chat must be empty. Each delivery uses its own chat.
    ///
    /// # Errors
    /// Existing chat history or any other run-start error.
    pub fn run_incoming_webhook(
        &self,
        chat_id: ChatId,
        hook_id: Uuid,
        envelope: &str,
    ) -> Result<RunId> {
        let kind = format!("turn:incoming_webhook:{hook_id}:{}", Uuid::now_v7());
        self.start_turn_from(chat_id, envelope, &kind, None, None, "incoming_webhook")
    }

    /// Start a run for one received e-mail in its own new chat. Like a signed
    /// webhook: `envelope` is JSON `{"instruction", "payload"}`; the instruction
    /// is the owner's channel instruction (the only task text) and the payload
    /// is the mail, delivered as an untrusted data block. The run is tainted
    /// from its first model call and uses the external-schedule rules (every
    /// tool asks, no standing grants).
    ///
    /// # Errors
    /// Existing chat history or any other run-start error.
    pub fn run_incoming_email(&self, chat_id: ChatId, envelope: &str) -> Result<RunId> {
        let kind = format!("turn:incoming_email:{}", Uuid::now_v7());
        self.start_turn_from(chat_id, envelope, &kind, None, None, "incoming_email")
    }

    /// Start an externally supplied scheduled run in a new, isolated chat.
    /// The durable initiator survives resume and is inherited by all children.
    ///
    /// # Errors
    /// Existing chat history or normal run-start errors.
    pub fn run_scheduled_external(
        &self,
        chat_id: ChatId,
        schedule_id: TaskId,
        work: ScheduleWork,
        note: Option<&str>,
    ) -> Result<RunId> {
        self.run_scheduled_external_kind(
            chat_id,
            work,
            note,
            &format!("turn:external_schedule:{schedule_id}"),
        )
    }

    /// Start an owner-authored registry prompt with its already wrapped event.
    /// The daemon supplies the complete instruction/data boundary. Keep the
    /// external-schedule approval floor and isolation, but bypass the legacy
    /// router's second JSON envelope so previews match model input exactly.
    /// The durable suffix preserves this boundary on restart and resume.
    ///
    /// # Errors
    /// Existing chat history or normal run-start errors.
    pub fn run_trigger_prompt(
        &self,
        chat_id: ChatId,
        schedule_id: TaskId,
        occurrence: Option<(i64, u32)>,
        prompt: &str,
    ) -> Result<RunId> {
        let base = occurrence.map_or_else(
            || format!("turn:external_schedule:{schedule_id}"),
            |(due, attempt)| occurrence_kind(true, schedule_id, due, attempt),
        );
        let kind = format!("{base}:registry");
        if let Some(run) = self.existing_occurrence_run(chat_id, &kind)? {
            return Ok(run);
        }
        self.run_scheduled_external_kind(
            chat_id,
            ScheduleWork::Prompt(prompt.to_owned()),
            None,
            &kind,
        )
    }

    fn run_scheduled_external_kind(
        &self,
        chat_id: ChatId,
        work: ScheduleWork,
        note: Option<&str>,
        kind: &str,
    ) -> Result<RunId> {
        // A tool or workflow directive is dropped under safe mode; say so instead of
        // starting a turn that silently does nothing.
        if self.sh.cfg.safe_mode && !matches!(work, ScheduleWork::Prompt(_)) {
            return Err(LoopError::Profile(
                "scheduled tools and workflows are disabled in safe mode".into(),
            ));
        }
        if !self.sh.storage.list_messages(chat_id)?.is_empty() {
            return Err(LoopError::Profile(
                "external schedule requires an empty chat".into(),
            ));
        }
        let mut text = match &work {
            ScheduleWork::Prompt(text) => text.clone(),
            ScheduleWork::Workflow { name, params } => {
                format!("Scheduled workflow {name}: {params:?}")
            }
            ScheduleWork::Tool { name, input } => format!("Scheduled tool {name}: {input}"),
        };
        if let Some(note) = note {
            text.push_str("\n\n");
            text.push_str(note);
        }
        let directive = (!matches!(work, ScheduleWork::Prompt(_))).then_some(work);
        self.start_turn(chat_id, &text, kind, directive, None)
    }

    /// `handoff`: the just-concluded run that still holds the chat's `active`
    /// slot; the new turn takes the slot over from it without a gap in which
    /// another start could slip in.
    fn start_turn(
        &self,
        chat_id: ChatId,
        user_message: &str,
        kind: &str,
        directive: Option<ScheduleWork>,
        handoff: Option<RunId>,
    ) -> Result<RunId> {
        let source = match initiator_of(kind) {
            InitiatorKind::Schedule | InitiatorKind::ExternalSchedule => "schedule",
            InitiatorKind::ExternalAgent => "external_agent",
            InitiatorKind::Channel => "channel",
            _ => "unknown",
        };
        self.start_turn_from(chat_id, user_message, kind, directive, handoff, source)
    }

    #[allow(clippy::too_many_arguments)]
    fn start_turn_from(
        &self,
        chat_id: ChatId,
        user_message: &str,
        kind: &str,
        directive: Option<ScheduleWork>,
        handoff: Option<RunId>,
        source: &'static str,
    ) -> Result<RunId> {
        // `@Y` in the user's own message: Y answers this turn in this chat (up
        // to three bots, one after the other). Only human turns are parsed.
        if directive.is_none()
            && initiator_of(kind) == InitiatorKind::Human
            && let Some((first, rest)) = self.mention_targets(chat_id, user_message)
        {
            self.sh.mention_chain.lock().remove(&chat_id);
            let msg_id = Uuid::now_v7();
            let run = self.start_turn_as_bot(
                chat_id,
                user_message,
                &kind_for_mention(msg_id),
                None,
                handoff,
                Some(first),
                false,
                source,
            )?;
            if !rest.is_empty() {
                self.sh
                    .mention_chain
                    .lock()
                    .insert(chat_id, rest.into_iter().map(|b| (b, msg_id)).collect());
            }
            return Ok(run);
        }
        // A plain turn ends any leftover chain of an earlier message.
        self.sh.mention_chain.lock().remove(&chat_id);
        self.start_turn_as_bot(
            chat_id,
            user_message,
            kind,
            directive,
            handoff,
            None,
            false,
            source,
        )
    }

    /// Bots (existing, with a usable profile) the user's `text` calls with `@`,
    /// first one split from the rest; `None` when it calls nobody else.
    fn mention_targets(&self, chat_id: ChatId, text: &str) -> Option<(BotId, Vec<BotId>)> {
        let chat = self.sh.storage.get_chat(chat_id).ok().flatten()?;
        let bots: Vec<(BotId, String)> = self
            .sh
            .storage
            .list_bots(chat.user_id)
            .ok()?
            .into_iter()
            .filter(|b| self.sh.profile_for(b.id).is_ok())
            .map(|b| (b.id, b.name))
            .collect();
        let mut all = crate::mention::resolve(&bots, chat.bot_id, text).into_iter();
        let first = all.next()?;
        Some((first, all.collect()))
    }

    #[allow(clippy::too_many_arguments)]
    fn start_turn_as_bot(
        &self,
        chat_id: ChatId,
        user_message: &str,
        kind: &str,
        directive: Option<ScheduleWork>,
        handoff: Option<RunId>,
        as_bot: Option<BotId>,
        reuse_user_message: bool,
        source: &'static str,
    ) -> Result<RunId> {
        if self.sh.providers.read().setup_required() {
            return Err(LoopError::SetupRequired);
        }
        if self.sh.shutting_down.load(Ordering::SeqCst) {
            return Err(LoopError::ShuttingDown);
        }
        let chat = self
            .sh
            .storage
            .get_chat(chat_id)?
            .ok_or_else(|| LoopError::NotFound(format!("chat {chat_id}")))?;
        // A mentioned bot runs in this chat with its own profile; the chat stays
        // the owner's chat with `chat.bot_id`.
        let run_bot = as_bot.unwrap_or(chat.bot_id);
        self.sh.profile_for(run_bot).map_err(LoopError::Profile)?;
        {
            let messages = self.sh.storage.list_messages(chat_id)?;
            if messages.iter().any(|m| m.role == "external_schedule") {
                return Err(LoopError::Profile(
                    "external schedule chat is isolated; start a new chat".into(),
                ));
            }
            if messages.iter().any(|m| m.role == "external_agent") {
                return Err(LoopError::Profile(
                    "external task chats cannot accept follow-up messages; start a new chat".into(),
                ));
            }
        }
        let run_id = {
            let mut active = self.sh.active.lock();
            // Same occurrence key twice (concurrent retries, retry after a
            // restart): hand back the run that already exists.
            if is_occurrence_kind(kind)
                && let Some(existing) = self.sh.storage.find_run_by_kind(chat.user_id, kind)?
            {
                return Ok(existing.id);
            }
            if active
                .get(&chat_id)
                .is_some_and(|held| Some(*held) != handoff)
            {
                return Err(LoopError::Busy(chat_id));
            }
            // Check under the same lock as turn creation: a fast concurrent
            // human/external turn must not race the history isolation boundary.
            let messages = self.sh.storage.list_messages(chat_id)?;
            if matches!(
                initiator_of(kind),
                InitiatorKind::ExternalAgent | InitiatorKind::ExternalSchedule
            ) && !messages.is_empty()
            {
                return Err(LoopError::Profile(
                    "external tasks require a fresh chat".into(),
                ));
            }
            if messages
                .iter()
                .any(|m| m.role == "external_agent" || m.role == "external_schedule")
            {
                return Err(LoopError::Profile(
                    "external task chats cannot be reused; start a new chat".into(),
                ));
            }
            let run_id = self
                .rt
                .create_run(chat.user_id, run_bot, Some(chat_id), kind)?;
            if !reuse_user_message {
                self.insert_user_message(
                    chat.user_id,
                    chat_id,
                    run_id,
                    user_message,
                    mention_message_id(kind),
                    source,
                )?;
            }
            if let Some(d) = directive {
                if let ScheduleWork::Workflow { params, .. } = &d
                    && let Some(ticket) = params.get("__human_replay")
                    && let Some(replay) = self.sh.router.human_replays.lock().get_mut(ticket)
                {
                    replay.run = Some(run_id);
                }
                self.sh.directives.lock().insert(run_id, d);
            }
            active.insert(chat_id, run_id);
            run_id
        };
        self.spawn(run_id, Start::Fresh);
        Ok(run_id)
    }

    /// Route a user message: starts a turn when the chat is idle; otherwise
    /// `Steer` injects it before the running turn's next model call and
    /// `Queue` runs it as the next turn (07 #1).
    ///
    /// # Errors
    /// As [`Self::run_turn`] when a new turn has to start.
    pub fn send_user_message(
        &self,
        chat_id: ChatId,
        text: &str,
        mode: MessageMode,
    ) -> Result<Delivery> {
        self.send_user_message_from(chat_id, text, mode, "unknown")
    }

    /// Route a message with server-authenticated origin, recorded before execution.
    /// # Errors
    /// As [`Self::send_user_message`].
    pub fn send_user_message_from(
        &self,
        chat_id: ChatId,
        text: &str,
        mode: MessageMode,
        source: &'static str,
    ) -> Result<Delivery> {
        if let Some(run_id) = self.stop_command_target(chat_id, text) {
            self.cancel(run_id)?;
            return Ok(Delivery::Stopped(run_id));
        }
        // Refresh may read the OS secret store. Prepare without holding the
        // active/run-state locks, then validate the current run and `closed`
        // below. Persist and queue exactly the same redacted representation.
        let steering = (mode == MessageMode::Steer).then(|| {
            self.sh.refresh_redactor();
            self.sh.redact(text.to_owned())
        });
        // The owner writes while a turn of theirs waits on an approval: look at the message
        // instead of leaving it behind the approval (decided before the active lock is taken).
        let redirect = self.approval_redirect_of(chat_id, source);
        let mut redirected_run = None;
        {
            let active = self.sh.active.lock();
            if self
                .sh
                .storage
                .list_messages(chat_id)?
                .iter()
                .any(|m| m.role == "external_agent" || m.role == "external_schedule")
            {
                return Err(LoopError::Profile(
                    "external task chats cannot accept follow-up messages; start a new chat".into(),
                ));
            }
            if let Some(&run_id) = active.get(&chat_id) {
                if let Some((target, skipped)) = redirect
                    && target == run_id
                {
                    // The approval is denied (not approved) by the stop below, the message
                    // starts the next turn the moment this run has ended, and that turn is
                    // told the previous action did not run.
                    self.sh.redirected.lock().insert(run_id);
                    self.sh.turn_notes.lock().insert(
                        chat_id,
                        TurnNote {
                            at_ms: now_ms(),
                            skipped,
                        },
                    );
                    self.sh
                        .queued
                        .lock()
                        .entry(chat_id)
                        .or_default()
                        .push_back(QueuedMessage {
                            text: text.to_owned(),
                            source,
                            initiator: InitiatorKind::Human,
                        });
                    redirected_run = Some(run_id);
                } else if let Some(content) = steering {
                    let ctx = self.sh.runs.lock().get(&run_id).cloned();
                    if let Some(ctx) = ctx {
                        let mut st = ctx.state.lock();
                        if !st.closed {
                            let stored = self.insert_redacted_user_message(
                                ctx.user_id,
                                chat_id,
                                run_id,
                                content,
                                None,
                                source,
                            )?;
                            st.steer.push_back(stored);
                            return Ok(Delivery::Steered(run_id));
                        }
                    }
                }
                if redirected_run.is_none() {
                    // The kind is read now, from the run that is active now, and
                    // travels with the message until its turn starts.
                    let initiator = self
                        .sh
                        .storage
                        .get_run(run_id)?
                        .map_or(InitiatorKind::Human, |r| initiator_of(&r.kind));
                    self.sh
                        .queued
                        .lock()
                        .entry(chat_id)
                        .or_default()
                        .push_back(QueuedMessage {
                            text: text.to_owned(),
                            source,
                            initiator,
                        });
                    return Ok(Delivery::Queued(initiator));
                }
            }
        }
        if let Some(run_id) = redirected_run {
            // Stop's own path: the token is cancelled first, then every open card of the run
            // (and of its subagents) is denied with the "wrote a new message" reason, so no
            // tool runs. When the run has ended the queued message starts the next turn.
            let _ = self.cancel(run_id);
            return Ok(Delivery::Redirected(run_id));
        }
        Ok(Delivery::NewTurn(self.start_turn_from(
            chat_id,
            text,
            &kind_for(InitiatorKind::Human),
            None,
            None,
            source,
        )?))
    }

    /// The turn to skip when the owner writes: the chat's active turn is the owner's own, one of
    /// its tool approvals (its own or a subagent's) is still open, and the message comes from the
    /// owner's own app. A question or a credential request is answered, not skipped, and a turn
    /// that a webhook, a mail, a schedule or another agent started is never touched.
    fn approval_redirect_of(
        &self,
        chat_id: ChatId,
        source: &'static str,
    ) -> Option<(RunId, Vec<String>)> {
        if !matches!(source, "owner" | "peer_admin") {
            return None;
        }
        let run_id = *self.sh.active.lock().get(&chat_id)?;
        let run = self.sh.storage.get_run(run_id).ok().flatten()?;
        if initiator_of(&run.kind) != InitiatorKind::Human {
            return None;
        }
        let mut tree = vec![run_id];
        let mut next = 0;
        while let Some(&id) = tree.get(next) {
            next += 1;
            for kid in self.sh.storage.list_child_runs(id).ok()? {
                tree.push(kid.id);
            }
        }
        let open: Vec<uuid::Uuid> = self
            .sh
            .pending
            .lock()
            .values()
            .filter(|p| p.kind == PendingKind::Approval && tree.contains(&p.run_id))
            .map(|p| p.approval_id)
            .collect();
        if open.is_empty() {
            return None;
        }
        let mut skipped = Vec::new();
        for id in tree {
            for a in self.sh.storage.list_approvals(id).ok()? {
                if open.contains(&a.id) && skipped.len() < 5 {
                    skipped.push(truncate_utf8(&a.summary, 200).to_owned());
                }
            }
        }
        Some((run_id, skipped))
    }

    /// Re-run the chat's last user turn as a NEW run (regenerate), or replace
    /// the last user message with `new_text` and run it (edit & resend).
    ///
    /// Only the owner's own desktop message that is still the last user
    /// message, with every run of that turn terminal and no run active in the
    /// chat. The old user message and its answers are marked superseded (kept
    /// in storage, left out of the model context and of the prompt's exposure
    /// provenance); the new user message is stored with source `owner`.
    /// Side effects of the old run are NOT undone. If the new run cannot start,
    /// the old messages are restored.
    ///
    /// # Errors
    /// [`LoopError::NotLastMessage`], [`LoopError::NotResendable`],
    /// [`LoopError::Busy`], or the normal turn-start errors.
    pub fn resend_last_turn(
        &self,
        chat_id: ChatId,
        message_id: Uuid,
        new_text: Option<&str>,
    ) -> Result<RunId> {
        if self.sh.active.lock().contains_key(&chat_id) {
            return Err(LoopError::Busy(chat_id));
        }
        let messages = self.sh.storage.list_messages(chat_id)?;
        let Some(idx) = messages.iter().rposition(|m| m.role == "user") else {
            return Err(LoopError::NotLastMessage);
        };
        let last = &messages[idx];
        if last.id != message_id {
            return Err(LoopError::NotLastMessage);
        }
        if self.sh.storage.message_source(last.id)? != "owner" {
            return Err(LoopError::NotResendable(
                "only your own messages can be edited",
            ));
        }
        let turn = &messages[idx..];
        if turn[1..].iter().any(|m| m.role != "assistant") {
            return Err(LoopError::NotResendable("the turn holds other messages"));
        }
        for run_id in turn.iter().filter_map(|m| m.run_id).collect::<HashSet<_>>() {
            let terminal = self
                .sh
                .storage
                .get_run(run_id)?
                .and_then(|r| RunState::parse(&r.state))
                .is_some_and(RunState::is_terminal);
            if !terminal {
                return Err(LoopError::NotResendable(
                    "the previous run has not finished",
                ));
            }
        }
        let text = match new_text {
            Some(t) => {
                let (_, ids) = crate::attachments::split_marker(&last.content);
                crate::attachments::with_marker(t, &ids)
            }
            None => last.content.clone(),
        };
        let ids: Vec<Uuid> = turn.iter().map(|m| m.id).collect();
        self.sh.storage.set_messages_superseded(&ids, true)?;
        // Keep the replaced text out of memory recall / session search too.
        if let Some(m) = self.sh.cfg.memory.as_ref().filter(|m| m.enabled) {
            let _ = m.store.unindex_messages(&ids);
        }
        match self.start_turn_from(
            chat_id,
            &text,
            &kind_for(InitiatorKind::Human),
            None,
            None,
            "owner",
        ) {
            Ok(run) => Ok(run),
            Err(e) => {
                let _ = self.sh.storage.set_messages_superseded(&ids, false);
                Err(e)
            }
        }
    }

    /// Whether a finished run executed any tool that is not read-only, i.e.
    /// whether redoing its turn could repeat an effect on the outside world.
    /// Conservative: any step not marked replay-safe counts except the user
    /// message and the nudge, so tool batches, CLI-engine model steps (the CLI
    /// runs its own shell/file tools inside them), workflows and commands.
    ///
    /// # Errors
    /// Fails on storage errors.
    pub fn run_used_non_read_tools(&self, run_id: RunId) -> Result<bool> {
        Ok(self
            .sh
            .storage
            .list_steps(run_id)?
            .iter()
            .any(|s| !s.idempotent && s.name != STEP_USER && s.name != STEP_NUDGE))
    }

    /// The running turn of `chat_id` when `text` is the `/stop` command and
    /// the bot's router is enabled (K0 is deterministic: no ladder needed).
    fn stop_command_target(&self, chat_id: ChatId, text: &str) -> Option<RunId> {
        let run_id = *self.sh.active.lock().get(&chat_id)?;
        let is_stop = matches!(
            agent_router::ladder::rules::slash_command(text),
            Some(agent_router::ladder::Route::Command(c)) if c.name == "stop"
        );
        if !is_stop {
            return None;
        }
        let chat = self.sh.storage.get_chat(chat_id).ok().flatten()?;
        let profile = self.sh.profile_for(chat.bot_id).ok()?;
        profile.router.enabled.then_some(run_id)
    }

    /// Approve a pending tool call (the id from `ApprovalNeeded`).
    ///
    /// # Errors
    /// [`LoopError::NoPendingApproval`] if it is not waiting (already decided
    /// or lost in a restart).
    pub fn approve(&self, call_id: ToolCallId, scope: ApprovalScope, by: UserId) -> Result<()> {
        self.refuse_if_stopped(call_id)?;
        // Server-side, for every channel: an approval that carries details (a
        // schedule) or whose tool is always-ask is given once, never as a grant.
        // The run-scoped control scope is the one non-Once scope a once-only
        // card may carry, and only when the daemon built it with an eligible
        // control target. It is refused everywhere else, for every client.
        // "Allow for this task" is accepted only where the daemon offered it (one MCP tool,
        // not always-ask, not a floor, not a program start after untrusted content). A
        // tool-wide standing grant is refused for an MCP tool once the run read private data.
        let refused = self
            .sh
            .pending
            .lock()
            .get(&call_id)
            .is_some_and(|p| match scope {
                ApprovalScope::RunControl => !p.grantable,
                ApprovalScope::RunTool => !p.run_tool,
                ApprovalScope::Always | ApprovalScope::AlwaysCategory if p.always_refused => true,
                _ => scope != ApprovalScope::Once && p.once_only,
            });
        if refused {
            return Err(LoopError::OnceOnly(call_id));
        }
        self.take_pending(call_id, &[PendingKind::Approval])?
            .tx
            .send(Verdict::Approved {
                scope,
                by,
                remote: false,
            })
            .map_err(|_| LoopError::NoPendingApproval(call_id))
    }

    /// Approve a pending money ask once from the phone approval page (ADR
    /// `phone-money-approval-adr.md`). Only a money card bound to its checkout is taken. The call then runs with
    /// `PaymentApproval::Remote`, which covers one click on the approved checkout's pay button,
    /// checked against the approved total in the click's own page task; anything else the call
    /// would do on a payment surface is withheld.
    ///
    /// # Errors
    /// [`LoopError::NoPendingApproval`] if no money ask waits under `call_id`.
    pub fn approve_from_phone(&self, call_id: ToolCallId, by: UserId) -> Result<()> {
        self.refuse_if_stopped(call_id)?;
        let taken = {
            let mut pending = self.sh.pending.lock();
            match pending.entry(call_id) {
                std::collections::hash_map::Entry::Occupied(entry)
                    if entry.get().kind == PendingKind::Approval && entry.get().phone =>
                {
                    entry.remove()
                }
                _ => return Err(LoopError::NoPendingApproval(call_id)),
            }
        };
        taken
            .tx
            .send(Verdict::Approved {
                scope: ApprovalScope::Once,
                by,
                remote: true,
            })
            .map_err(|_| LoopError::NoPendingApproval(call_id))
    }

    /// Whether a card (approval or question) with this call id is waiting for the user right
    /// now. The approval list reads this, so a card whose wait is gone never shows as pending.
    #[must_use]
    pub fn is_pending(&self, call_id: ToolCallId) -> bool {
        self.sh.pending.lock().contains_key(&call_id)
    }

    /// The pending card is a taint-gate card whose "always for this chat" choice is a grant.
    /// Channels that carry owner authority (the desktop app) may give it; a bare API token or a
    /// peer may not (the HTTP route checks this before calling [`Self::approve`]).
    #[must_use]
    pub fn approval_is_gate_grant(&self, call_id: ToolCallId) -> bool {
        self.sh
            .pending
            .lock()
            .get(&call_id)
            .is_some_and(|p| p.gate_grant)
    }

    /// The pending card asks to move money (the money floor). A chat channel must not approve
    /// it; the phone approval page may, with the owner's second factor.
    #[must_use]
    pub fn approval_is_money(&self, call_id: ToolCallId) -> bool {
        self.sh
            .pending
            .lock()
            .get(&call_id)
            .is_some_and(|p| p.kind == PendingKind::Approval && p.money)
    }

    /// The checkout screenshot of a pending money ask (bytes, MIME type), while it waits.
    #[must_use]
    pub fn checkout_screenshot(&self, call_id: ToolCallId) -> Option<(Vec<u8>, &'static str)> {
        if !self.approval_is_money(call_id) {
            return None;
        }
        self.sh.checkout_shots.lock().get(&call_id).cloned()
    }

    /// Deny a pending tool call; the model receives a denial message.
    ///
    /// # Errors
    /// As [`Self::approve`].
    pub fn deny(&self, call_id: ToolCallId, by: UserId, reason: Option<String>) -> Result<()> {
        // A question can be declined too; a credential or handover card only through its
        // own owner-only route.
        self.take_pending(call_id, &[PendingKind::Approval, PendingKind::Question])?
            .tx
            .send(Verdict::Denied { by, reason })
            .map_err(|_| LoopError::NoPendingApproval(call_id))
    }

    /// Answer a pending question card (the id from `QuestionAsked`).
    ///
    /// # Errors
    /// [`LoopError::NoPendingApproval`] if no question is waiting under that id.
    pub fn answer_question(&self, call_id: ToolCallId, answer: &str) -> Result<()> {
        self.refuse_if_stopped(call_id)?;
        self.take_pending(call_id, &[PendingKind::Question])?
            .tx
            .send(Verdict::Answered {
                answer: answer.to_owned(),
            })
            .map_err(|_| LoopError::NoPendingApproval(call_id))
    }

    /// The form a parked `secret_request` shows (names and flags, never a value).
    /// `None` when no request waits under `call_id`.
    #[must_use]
    pub fn secret_request(&self, call_id: ToolCallId) -> Option<crate::SecretRequestInfo> {
        let info = self
            .sh
            .secret_requests
            .lock()
            .get(&call_id)
            .filter(|info| tokio::time::Instant::now() < info.deadline)
            .cloned()?;
        // Like the claim: a mission's form is hidden once its mission is over.
        if let Some(target) = &info.mission
            && !self.mission_open(&target.mission_id)
        {
            return None;
        }
        Some(info)
    }

    /// Whether the mission exists and is not in a terminal state.
    fn mission_open(&self, id: &str) -> bool {
        self.sh
            .mission_store
            .read()
            .as_ref()
            .and_then(|store| store.get(id).ok().flatten())
            .is_some_and(|m| !m.state.is_terminal())
    }

    /// Claim a waiting `secret_request` for submission: exactly one caller gets
    /// it (a second submit or a cancel then finds nothing). Put it back with
    /// [`Self::restore_secret_request`] if storing failed.
    #[must_use]
    pub fn claim_secret_request(&self, call_id: ToolCallId) -> Option<crate::SecretRequestInfo> {
        let mut requests = self.sh.secret_requests.lock();
        let info = requests.get(&call_id)?;
        if tokio::time::Instant::now() >= info.deadline {
            return None;
        }
        if let Some(target) = &info.mission {
            // No run waits on a mission's form, so there is no parked call to check: the
            // mission must still be open, or the answer would store a value for nothing.
            if !self.mission_open(&target.mission_id) {
                requests.remove(&call_id);
                return None;
            }
            return requests.remove(&call_id);
        }
        drop(requests);
        self.refuse_if_stopped(call_id).ok()?;
        let pending = self.sh.pending.lock();
        if pending.get(&call_id)?.kind != PendingKind::Secret {
            return None;
        }
        let mut requests = self.sh.secret_requests.lock();
        if tokio::time::Instant::now() >= requests.get(&call_id)?.deadline {
            return None;
        }
        requests.remove(&call_id)
    }

    /// Undo [`Self::claim_secret_request`] after a failed store, so the owner can
    /// fix the form and submit again.
    pub fn restore_secret_request(&self, call_id: ToolCallId, info: crate::SecretRequestInfo) {
        if info.mission.is_some() {
            if tokio::time::Instant::now() < info.deadline {
                self.sh.secret_requests.lock().insert(call_id, info);
            }
            return;
        }
        let pending = self.sh.pending.lock();
        if pending.contains_key(&call_id) {
            self.sh.secret_requests.lock().insert(call_id, info);
        }
    }

    /// End a `secret_request`: `stored` after the submit route wrote the value to
    /// the vault, otherwise cancelled. The model learns only which one.
    ///
    /// # Errors
    /// [`LoopError::NoPendingApproval`] if the request already ended.
    pub fn finish_secret_request(
        &self,
        call_id: ToolCallId,
        stored: bool,
        by: UserId,
    ) -> Result<()> {
        if stored {
            self.refuse_if_stopped(call_id)?;
        }
        self.sh.secret_requests.lock().remove(&call_id);
        let verdict = if stored {
            Verdict::SecretStored
        } else {
            Verdict::Denied { by, reason: None }
        };
        self.take_pending(call_id, &[PendingKind::Secret])?
            .tx
            .send(verdict)
            .map_err(|_| LoopError::NoPendingApproval(call_id))
    }

    /// The facts of a parked `browser_handover` (run and kind, never a code).
    /// `None` when none waits under `call_id`.
    #[must_use]
    pub fn handover(&self, call_id: ToolCallId) -> Option<crate::HandoverInfo> {
        if let Some(info) = self.sh.handovers.lock().get(&call_id).cloned() {
            return Some(info);
        }
        let store = self.sh.mission_store.read().clone()?;
        let row = store.live_handover(&call_id.0.to_string()).ok().flatten()?;
        Some(mission_handover_info(&row, None, storage::now_ms()))
    }

    /// Claim a waiting handover for an answer: exactly one caller gets it. Put it
    /// back with [`Self::restore_handover`] when the answer failed (a wrong code
    /// field, a CAPTCHA that is still there) so the owner can try again.
    ///
    /// A mission's parked CAPTCHA is claimed in the mission ledger (it outlives the run that
    /// asked): a bounded lease, granted only before the deadline and while no other answer
    /// holds one. The returned info carries the lease's fencing token.
    #[must_use]
    pub fn claim_handover(&self, call_id: ToolCallId) -> Option<crate::HandoverInfo> {
        if !self.sh.handovers.lock().contains_key(&call_id) {
            let store = self.sh.mission_store.read().clone()?;
            let now = storage::now_ms();
            let claim = store
                .claim_live_handover(&call_id.0.to_string(), now)
                .ok()
                .flatten()?;
            return Some(mission_handover_info(
                &claim.handover,
                Some(claim.token),
                now,
            ));
        }
        self.refuse_if_stopped(call_id).ok()?;
        let pending = self.sh.pending.lock();
        if pending.get(&call_id)?.kind != PendingKind::Handover {
            return None;
        }
        let mut handovers = self.sh.handovers.lock();
        if tokio::time::Instant::now() >= handovers.get(&call_id)?.deadline {
            return None;
        }
        handovers.remove(&call_id)
    }

    /// Undo [`Self::claim_handover`] after a failed answer. A mission's CAPTCHA that ran out
    /// meanwhile is not put back: its item fails now, and only then is the bot's browser let go.
    pub fn restore_handover(&self, call_id: ToolCallId, info: crate::HandoverInfo) {
        if info.mission.is_some() {
            let (Some(store), Some(token)) = (self.sh.mission_store.read().clone(), info.lease)
            else {
                return;
            };
            let key = call_id.0.to_string();
            if let Ok(missions::Unclaim::Expired(_)) =
                store.unclaim_live_handover(&key, token, storage::now_ms())
            {
                builtin_tools::handover_hub().release_parked(&key);
            }
            return;
        }
        if self.sh.pending.lock().contains_key(&call_id) {
            self.sh.handovers.lock().insert(call_id, info);
        }
    }

    /// End a handover a run waits on: `done` after the daemon typed the code or saw the page
    /// move on, otherwise the owner gave up. The model learns only which one. A mission's
    /// parked CAPTCHA ends through [`Self::finish_parked_handover`] instead.
    ///
    /// # Errors
    /// [`LoopError::NoPendingApproval`] if the request already ended.
    pub fn finish_handover(&self, call_id: ToolCallId, done: bool, by: UserId) -> Result<()> {
        self.sh.handovers.lock().remove(&call_id);
        let verdict = if done {
            Verdict::HandoverDone
        } else {
            Verdict::Denied { by, reason: None }
        };
        let pending = self.take_pending(call_id, &[PendingKind::Handover])?;
        if !done {
            builtin_tools::handover_hub().disarm(&pending.run_id.to_string());
        }
        pending
            .tx
            .send(verdict)
            .map_err(|_| LoopError::NoPendingApproval(call_id))
    }

    /// Settle a mission's parked CAPTCHA claimed with [`Self::claim_handover`], in one ledger
    /// transaction that checks the lease and the deadline: `done` puts its item back to `todo`
    /// (a later session continues on that page), otherwise the item fails; past the deadline it
    /// fails as timed out. Only after that transaction committed is the bot's browser unlocked.
    /// A lease that no longer holds changes nothing and keeps the lock ([`missions::Settle::Lost`]).
    ///
    /// # Errors
    /// [`LoopError::NoPendingApproval`] when `info` holds no lease or the ledger failed (the
    /// browser stays locked; the lease runs out and the supervisor settles it at the deadline).
    pub fn finish_parked_handover(
        &self,
        call_id: ToolCallId,
        info: &crate::HandoverInfo,
        done: bool,
    ) -> Result<missions::Settle> {
        let key = call_id.0.to_string();
        let store = self
            .sh
            .mission_store
            .read()
            .clone()
            .ok_or(LoopError::NoPendingApproval(call_id))?;
        let token = info.lease.ok_or(LoopError::NoPendingApproval(call_id))?;
        let note = if done {
            "The owner finished the CAPTCHA on the page. That page is the main tab of your browser now: take a fresh browser_snapshot and continue from it; do not open the site from scratch."
        } else {
            "the owner cancelled the hand-over on the page"
        };
        let settled = store
            .finish_live_handover(&key, token, done, note, storage::now_ms())
            .map_err(|_| LoopError::NoPendingApproval(call_id))?;
        if settled.handover().is_some() {
            builtin_tools::handover_hub().release_parked(&key);
        }
        Ok(settled)
    }

    /// Let go of every bot browser locked for a mission's CAPTCHA whose hand-over the ledger has
    /// settled (it ran out, a restart lost it, the owner settled its item by hand, or an answer
    /// settled it but did not get to unlock). The hub is read first, so a lock committed after
    /// that read is never let go by this sweep; a hand-over this ledger does not know is left
    /// alone. Returns the call ids still held afterwards: the ledger must not prune their rows.
    #[must_use]
    pub fn sweep_parked_handovers(&self) -> Vec<String> {
        let hub = builtin_tools::handover_hub();
        let held = hub.committed_parked();
        if !held.is_empty()
            && let Some(store) = self.sh.mission_store.read().clone()
            // A ledger error keeps every lock: the next sweep tries again.
            && let Ok(settled) = store.settled_live_handovers(&held)
        {
            for key in settled {
                hub.release_parked(&key);
            }
        }
        hub.held_pages()
    }

    /// The [`tool_registry::Elicitor`] to install into the MCP bridge: a server's
    /// form is shown to the owner of the run whose tool call is in flight.
    #[must_use]
    pub fn elicitor(&self) -> Arc<dyn tool_registry::Elicitor> {
        Arc::new(crate::elicitation::LoopElicitor {
            sh: Arc::downgrade(&self.sh),
        })
    }

    /// The fields of a parked MCP elicitation form, `None` when none waits under
    /// `call_id` (the id from `ElicitationRequested`).
    #[must_use]
    pub fn elicitation(
        &self,
        call_id: ToolCallId,
    ) -> Option<Vec<protocol::event::ElicitationField>> {
        self.sh
            .elicitations
            .lock()
            .get(&call_id)
            .map(|i| i.fields.clone())
    }

    /// Answer a parked MCP elicitation form. An `Accept` is checked against the
    /// form first; one that does not fit leaves the form waiting. The answer goes
    /// to the server only, never to the model.
    ///
    /// # Errors
    /// [`crate::ElicitationRefusal::Gone`] when no form waits (or its run was
    /// stopped), [`crate::ElicitationRefusal::Invalid`] when the answer does not fit.
    pub fn finish_elicitation(
        &self,
        call_id: ToolCallId,
        answer: tool_registry::ElicitationAnswer,
    ) -> std::result::Result<(), crate::ElicitationRefusal> {
        use crate::ElicitationRefusal::{Gone, Invalid};
        use tool_registry::ElicitationAnswer::{Accept, Cancel, Parked};
        let fields = self.elicitation(call_id).ok_or(Gone)?;
        let answer = match answer {
            Accept(content) => {
                self.refuse_if_stopped(call_id).map_err(|_| Gone)?;
                let redactor = self.sh.cfg.redactor.as_ref();
                Accept(crate::elicitation::validate(&fields, content, redactor).map_err(Invalid)?)
            }
            // Only the loop parks a form, never a caller.
            Parked(_) => Cancel,
            other => other,
        };
        self.sh.elicitations.lock().remove(&call_id);
        self.take_pending(call_id, &[PendingKind::Elicitation])
            .map_err(|_| Gone)?
            .tx
            .send(Verdict::Elicited(answer))
            .map_err(|_| Gone)
    }

    /// Reconcile portable computer state against this daemon and its paired desktops.
    /// Persist the public local identity so a regenerated key produces a one-time audit notice.
    ///
    /// # Errors
    /// Fails on storage errors. Call before starting the scheduler or resuming runs.
    ///
    /// `paired_ids` is `None` when the paired-device list is unknown (the peer
    /// stack is not running): `pc` scopes are then left untouched, because
    /// nothing positively says they are foreign; they simply do not match
    /// while the PC is unreachable.
    pub fn reconcile_computer_identity(
        &self,
        local_id: &str,
        paired_ids: Option<&[String]>,
    ) -> Result<()> {
        // A `server:<key>` scope belongs to a paired HOST (not a remote desktop):
        // it holds while that server is paired now; no link layer or an unknown
        // key fails closed.
        let server_links = self.sh.server_links.read().clone();
        let valid_scope = |scope: &str| {
            scope.split_once(':').is_some_and(|(kind, id)| {
                if kind == "server" {
                    return server_links
                        .as_ref()
                        .is_some_and(|links| links.link(id).is_some());
                }
                id == local_id
                    || (kind == "pc"
                        && paired_ids.is_none_or(|ids| ids.iter().any(|paired| paired == id)))
            })
        };
        let mut computer_users = HashSet::new();
        let orphaned: Vec<_> = {
            let mut grants = self.sh.grants.lock();
            grants
                .always
                .iter_mut()
                .filter_map(|grant| {
                    if !grant.inert
                        && grant
                            .computer
                            .as_deref()
                            .is_some_and(|scope| !valid_scope(scope))
                    {
                        grant.inert = true;
                        Some(grant.clone())
                    } else {
                        None
                    }
                })
                .collect()
        };
        for grant in orphaned {
            let Some(bot) = self.sh.storage.get_bot(grant.bot_id)? else {
                continue;
            };
            computer_users.insert(bot.user_id);
            let mut detail = grant_detail(&grant);
            detail["reason"] = serde_json::json!(
                "computer identity no longer belongs to this daemon or a paired desktop; approve again"
            );
            self.sh.storage.append_audit(
                bot.user_id,
                None,
                "system",
                AUDIT_GRANT_INERT,
                &detail,
            )?;
        }
        let paused = self
            .sh
            .storage
            .list_runs_by_state(RunState::Paused.as_str())?;
        for run in &paused {
            if run.computer_target.is_some() {
                computer_users.insert(run.user_id);
            }
        }
        {
            let grants = self.sh.grants.lock();
            for grant in grants.always.iter().filter(|g| g.computer.is_some()) {
                if let Some(bot) = self.sh.storage.get_bot(grant.bot_id)? {
                    computer_users.insert(bot.user_id);
                }
            }
        }
        record_computer_identity(&self.sh.storage, local_id, &computer_users)?;
        for run in paused {
            // A never-bound initial PC wait may still select its first paired PC.
            let invalid = match (run.computer_target.as_deref(), run.computer_node.as_deref()) {
                (None, _) | (_, Some("local")) => true,
                (Some(kind), Some(id)) => !valid_scope(&format!("{kind}:{id}")),
                _ => false,
            };
            if invalid {
                let reason = "Cannot resume: stored computer identity is unknown or no longer belongs to this daemon or a paired desktop (identity changed or state imported); start a new run";
                self.cancel_wait_pc_timer(run.id);
                self.rt.fail_paused(run.id, reason)?;
                crate::usage::finish(&self.sh, run.id);
                self.sh.storage.append_audit(
                    run.user_id,
                    Some(run.id),
                    "system",
                    "run.computer_identity_unavailable",
                    &serde_json::json!({ "reason": reason }),
                )?;
            }
        }
        Ok(())
    }

    /// Whether a site host already counts as allowed (a grant for its origin or an approved
    /// navigation). The favicon route fetches nothing for any other host.
    #[must_use]
    pub fn site_allowed(&self, host: &str) -> bool {
        self.sh.site_allowed(host)
    }

    /// The persisted "always allow" rules of a bot.
    #[must_use]
    pub fn list_grants(&self, bot_id: BotId) -> Vec<Grant> {
        self.sh
            .grants
            .lock()
            .always
            .iter()
            .filter(|g| g.bot_id == bot_id)
            .cloned()
            .collect()
    }

    /// Remove one "always allow" rule (audited).  Returns whether it existed.
    ///
    /// # Errors
    /// Fails if the bot is unknown or the audit entry cannot be written.
    pub fn revoke_grant(&self, bot_id: BotId, target: &GrantTarget) -> Result<bool> {
        let bot = self
            .sh
            .storage
            .get_bot(bot_id)?
            .ok_or_else(|| LoopError::NotFound(format!("bot {bot_id}")))?;
        let removed = {
            let mut g = self.sh.grants.lock();
            let before = g.always.len();
            g.always
                .retain(|x| !(x.bot_id == bot_id && x.target == *target));
            g.always.len() != before
        };
        if removed {
            let probe = Grant {
                bot_id,
                target: target.clone(),
                granted_at_ms: 0,
                computer: None,
                inert: false,
            };
            self.sh.storage.append_audit(
                bot.user_id,
                None,
                "user",
                AUDIT_GRANT_REVOKED,
                &grant_detail(&probe),
            )?;
        }
        Ok(removed)
    }

    /// The per-site / per-app rules of a bot (expired ones included, so the owner sees them).
    #[must_use]
    pub fn list_profile_rules(&self, bot_id: BotId) -> Vec<permission_engine::ProfileRule> {
        self.sh
            .profile_rules
            .lock()
            .iter()
            .filter(|(b, _)| *b == bot_id)
            .map(|(_, r)| r.clone())
            .collect()
    }

    /// Add a per-site / per-app rule (audited). The route that calls this is owner-only: an
    /// `allow` rule is an explicit owner grant.
    ///
    /// # Errors
    /// Fails if the bot is unknown, the rule is not valid (see
    /// [`permission_engine::ProfileRule::new`]), the bot holds too many rules, or the audit
    /// entry cannot be written.
    pub fn add_profile_rule(
        &self,
        bot_id: BotId,
        new: &permission_engine::profiles::NewRule<'_>,
    ) -> Result<permission_engine::ProfileRule> {
        let bot = self
            .sh
            .storage
            .get_bot(bot_id)?
            .ok_or_else(|| LoopError::NotFound(format!("bot {bot_id}")))?;
        // A program key is brought to the form a running program is matched by (`.exe`
        // added, short 8.3 and junction paths resolved on this computer); a key that cannot
        // be is refused, never stored as a block that could not match.
        let resolved_app;
        let new = if new.kind == permission_engine::SubjectKind::App {
            resolved_app = crate::site_profiles::resolve_app_key(new.raw_key)
                .map_err(|e| LoopError::Profile(e.to_string()))?;
            &permission_engine::profiles::NewRule {
                raw_key: &resolved_app,
                ..new.clone()
            }
        } else {
            new
        };
        let rule =
            permission_engine::ProfileRule::new(Uuid::now_v7().to_string(), new, storage::now_ms())
                .map_err(|e| LoopError::Profile(e.to_string()))?;
        let mut all = self.sh.profile_rules.lock();
        if all.iter().filter(|(b, _)| *b == bot_id).count()
            >= crate::site_profiles::MAX_RULES_PER_BOT
        {
            return Err(LoopError::Profile("too many site and program rules".into()));
        }
        // Audit first: a rule that cannot be recorded must not be in force.
        self.sh.storage.append_audit(
            bot.user_id,
            None,
            "user",
            crate::site_profiles::AUDIT_PROFILE_SET,
            &serde_json::json!({ "bot_id": bot_id.to_string(), "rule": rule }),
        )?;
        all.push((bot_id, rule.clone()));
        drop(all);
        // A rule is part of the policy: bump the revision and fail closed every approval card
        // that is already open and that this rule now blocks (same lock order as a policy
        // change: the exec gate first, never while holding the rule list).
        let _gate = self.sh.exec_gate.lock();
        crate::approval::on_global_policy_replaced(&self.sh);
        Ok(rule)
    }

    /// Remove one rule (audited). Returns whether it existed.
    ///
    /// # Errors
    /// Fails if the bot is unknown or the audit entry cannot be written.
    pub fn remove_profile_rule(&self, bot_id: BotId, rule_id: &str) -> Result<bool> {
        let bot = self
            .sh
            .storage
            .get_bot(bot_id)?
            .ok_or_else(|| LoopError::NotFound(format!("bot {bot_id}")))?;
        let mut all = self.sh.profile_rules.lock();
        if !all.iter().any(|(b, r)| *b == bot_id && r.id == rule_id) {
            return Ok(false);
        }
        self.sh.storage.append_audit(
            bot.user_id,
            None,
            "user",
            crate::site_profiles::AUDIT_PROFILE_REMOVED,
            &serde_json::json!({ "bot_id": bot_id.to_string(), "rule_id": rule_id }),
        )?;
        all.retain(|(b, r)| !(*b == bot_id && r.id == rule_id));
        Ok(true)
    }

    /// Sites and programs this bot's recent approvals were for (newest first), to offer
    /// "always allow this on this site".
    ///
    /// # Errors
    /// Fails if the bot is unknown.
    pub fn recent_approval_subjects(
        &self,
        bot_id: BotId,
    ) -> Result<Vec<crate::site_profiles::ApprovalSubject>> {
        let bot = self
            .sh
            .storage
            .get_bot(bot_id)?
            .ok_or_else(|| LoopError::NotFound(format!("bot {bot_id}")))?;
        Ok(crate::site_profiles::recent_subjects(
            &self.sh.storage,
            bot.user_id,
            bot_id,
            20,
        ))
    }

    /// Whether a guard (step limit, token budget, repeat detector) ended the
    /// run through the graceful closing call.
    ///
    /// # Errors
    /// Fails on storage errors.
    pub fn stopped_by_guard(&self, run_id: RunId) -> Result<bool> {
        Ok(self
            .sh
            .storage
            .list_steps(run_id)?
            .iter()
            .filter(|s| s.name == STEP_MODEL)
            .filter_map(step_output::<ModelOut>)
            .any(|m| m.stopped_by_guard))
    }

    /// Wait for background work (memory extraction) started so far.
    pub async fn flush_background(&self) {
        let handles: Vec<_> = self.sh.bg.lock().drain(..).collect();
        for h in handles {
            let _ = h.await;
        }
    }

    /// A card of a run the owner stopped can no longer be approved, answered or
    /// completed: it is closed as denied and the caller sees it as gone.
    fn refuse_if_stopped(&self, call_id: ToolCallId) -> Result<()> {
        let run = self.sh.pending.lock().get(&call_id).map(|p| p.run_id);
        if let Some(run) = run
            && self.sh.run_is_stopped(run)
        {
            self.sh.deny_open_for_stop(run);
            return Err(LoopError::NoPendingApproval(call_id));
        }
        Ok(())
    }

    fn take_pending(&self, call_id: ToolCallId, kinds: &[PendingKind]) -> Result<Pending> {
        let mut pending = self.sh.pending.lock();
        match pending.entry(call_id) {
            std::collections::hash_map::Entry::Occupied(entry)
                if kinds.contains(&entry.get().kind) =>
            {
                Ok(entry.remove())
            }
            _ => Err(LoopError::NoPendingApproval(call_id)),
        }
    }

    /// Cancel a run (in-flight step becomes `Interrupted`); unfinished
    /// subagents of the run are cancelled too.
    ///
    /// Queued messages stay queued. They are not started when this run ends.
    /// A drive task that never polls the cancel token is finished by a
    /// supervisor after one second.
    ///
    /// # Errors
    /// Fails if the run is terminal or storage fails.
    pub fn cancel(&self, run_id: RunId) -> Result<()> {
        self.cancel_user(run_id, true)
    }

    /// `supervise` arms the one-second hard stop. [`Self::force_cancel`] passes
    /// `false` so a forced stop does not arm another supervisor.
    fn cancel_user(&self, run_id: RunId, supervise: bool) -> Result<()> {
        self.sh.user_stopped.lock().insert(run_id);
        // The stop signal comes before anything that can release work the run is
        // waiting on (a handover, a `wait`, the run's computer). Released work
        // ends its step on another thread; if the token were still live the
        // drive loop would record that as a failed or finished step, or plan the
        // next model call, and only then see the stop.
        let signalled = self.rt.signal_cancel(run_id);
        builtin_tools::handover_hub().forget(&run_id.to_string());
        self.cancel_wait_pc_timer(run_id);
        // A `wait` in flight ends now (Stop must not sit out the pause).
        builtin_tools::wait::cancel_run_waits(&run_id.to_string());
        self.sh.run_computers.lock().remove(&run_id);
        self.sh.directives.lock().remove(&run_id);
        #[cfg(test)]
        self.sh.run_stop_released_hook();
        let idle_paused = !self.sh.tasks.lock().contains_key(&run_id)
            && self.rt.state(run_id).ok() == Some(RunState::Paused);
        // The token is cancelled first: releasing an approval wakes the step,
        // and a woken step must already find the run stopped (no further model
        // call). It also keeps this call from racing the drive task to the
        // terminal state.
        // A run this Stop just signalled may already have wound down to
        // `Cancelled`; asking the runtime again would report that as a stop of a
        // finished run.
        let result = if signalled {
            Ok(())
        } else {
            self.rt.cancel(run_id)
        };
        // Every open card of the run is denied now (a forced stop concludes
        // before the aborted task unwinds; the denial is recorded once either way).
        self.sh.deny_open_for_stop(run_id);
        // A cancelled parent takes its subagents with it.
        self.cancel_descendants(run_id, supervise);
        crate::usage::finish(&self.sh, run_id);
        if result.is_ok() && idle_paused {
            self.sh.concluded.lock().insert(run_id);
            self.sh.user_stopped.lock().remove(&run_id);
            if let Ok(Some(run)) = self.sh.storage.get_run(run_id)
                && let Some(chat_id) = run.chat_id
            {
                let mut active = self.sh.active.lock();
                if active.get(&chat_id) == Some(&run_id) {
                    active.remove(&chat_id);
                }
            }
            if let Some(ctx) = self.ctx_of(run_id) {
                self.sh.emit(
                    &ctx,
                    Event::RunFinished(RunFinished {
                        run_id,
                        error: Some("cancelled".into()),
                    }),
                );
                self.sh.runs.lock().remove(&run_id);
                self.sh.run_computers.lock().remove(&run_id);
            }
        }
        if supervise && self.rt.state(run_id).is_ok_and(|s| !s.is_terminal()) {
            self.arm_stop_supervisor(run_id);
        }
        if result.is_err() {
            self.sh.user_stopped.lock().remove(&run_id);
        }
        result?;
        Ok(())
    }

    /// If the run is still going a second after Stop, abort its drive task.
    /// A `std::thread::sleep` (or any wait that never polls the token) cannot
    /// leave the run `running`.
    pub(crate) fn arm_stop_supervisor(&self, run_id: RunId) {
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let this = self.clone();
        handle.spawn(async move {
            tokio::time::sleep(Duration::from_secs(1)).await;
            let live = this
                .rt
                .state(run_id)
                .is_ok_and(|state| !state.is_terminal());
            if live {
                let _ = this.force_cancel(run_id);
            }
        });
    }

    /// Hard stop: the polite [`Self::cancel`] first, then the drive task of the run
    /// and of its subagents is aborted. Dropping the task drops what it was
    /// awaiting (a provider request, a shell or CLI process tree, a browser or
    /// desktop action) even where that work ignores the cancel token. The run is
    /// then finished as `Cancelled` here, because an aborted task never
    /// concludes itself.
    ///
    /// # Errors
    /// Fails if the run is terminal (and was not drivable) or storage fails.
    pub fn force_cancel(&self, run_id: RunId) -> Result<()> {
        let polite = self.cancel_user(run_id, false);
        self.force_stop_tree(run_id, None);
        let run = self
            .sh
            .storage
            .get_run(run_id)?
            .ok_or(RuntimeError::NotFound(run_id))?;
        if RunState::parse(&run.state).is_some_and(RunState::is_terminal) {
            // Concluded by the polite path or by the abort just now.
            if self.sh.runs.lock().contains_key(&run_id) {
                self.conclude(run_id, &Ok(RunState::Cancelled));
            }
            return Ok(());
        }
        polite
    }

    /// Abort the drive tasks of `run_id` and its descendants and mark them cancelled.
    fn force_stop_tree(&self, run_id: RunId, parent: Option<RunId>) {
        if let Ok(kids) = self.sh.storage.list_child_runs(run_id) {
            for kid in kids {
                self.force_stop_tree(kid.id, Some(run_id));
            }
        }
        let task = self.sh.tasks.lock().remove(&run_id);
        if let Some(task) = &task {
            task.abort();
        }
        let changed = self.rt.finish_aborted(run_id).unwrap_or(false);
        if changed {
            crate::usage::finish(&self.sh, run_id);
            if let Some(parent) = parent
                && let Some(pctx) = self.ctx_of(parent)
            {
                self.sh.emit(
                    &pctx,
                    crate::subagent::finished_event(run_id, parent, "cancelled", "cancelled", None),
                );
            }
        }
    }

    /// Startup recovery: every run left `Running` **or** `WaitingApproval` gets
    /// its unfinished steps marked `Interrupted` and becomes `Paused`; dangling
    /// approvals expire.  A `Running` run gets the pause reason
    /// [`task_runtime::RESTART_PAUSE_REASON`]; a `WaitingApproval` one (parked on
    /// a person) gets none, so it is never resumed by itself.  Nothing is
    /// replayed or resumed (the daemon also calls this while it shuts down); see
    /// [`Self::auto_resume_after_restart`] for the resume.
    ///
    /// # Errors
    /// Fails on storage errors.
    pub fn recover(&self) -> Result<Vec<RunId>> {
        let mut ids = self.rt.recover()?;
        let st = &self.sh.storage;
        for run in st.list_runs_by_state(RunState::WaitingApproval.as_str())? {
            st.relabel_steps(
                run.id,
                StepStatus::Intent.as_str(),
                StepStatus::Interrupted.as_str(),
            )?;
            for a in st.list_approvals(run.id)? {
                if a.decision.is_none() {
                    st.decide_approval(a.id, "expired")?;
                }
            }
            st.update_run_state(run.id, RunState::Paused.as_str(), None)?;
            st.append_audit(
                run.user_id,
                Some(run.id),
                "system",
                "run.recovered",
                &serde_json::json!({ "was": "waiting_approval" }),
            )?;
            ids.push(run.id);
        }
        self.reconcile_waiting_for_pc_runs()?;
        Ok(ids)
    }

    /// Re-arm timeout watchers for every persisted `waiting_for_pc` run (and
    /// expire any whose deadline has already elapsed). Safe to call both before
    /// and inside a Tokio runtime.
    ///
    /// # Errors
    /// Fails on storage errors.
    pub fn reconcile_waiting_for_pc_runs(&self) -> Result<()> {
        let limit = self.sh.cfg.wait_for_pc_timeout;
        for run in self
            .sh
            .storage
            .list_paused_runs_with_reason(computer_target::WAIT_FOR_PC_REASON)?
        {
            let elapsed = Duration::from_millis(
                u64::try_from(
                    storage::now_ms().saturating_sub(run.paused_at_ms.unwrap_or(run.updated_at_ms)),
                )
                .unwrap_or(0),
            );
            if elapsed >= limit {
                self.fail_waiting_pc_run(run.id, limit);
            } else {
                self.spawn_wait_pc_timer(run.id, limit.saturating_sub(elapsed));
            }
        }
        Ok(())
    }

    /// After a daemon restart, continue the runs the restart interrupted
    /// (paused with [`task_runtime::RESTART_PAUSE_REASON`], by a graceful
    /// shutdown or found `Running` after a crash) when their bot is at the Full
    /// level, at most `LoopConfig::max_auto_resumes` times per run (counted in
    /// the audit log, so a run that keeps crashing the daemon stops being
    /// resumed). Every other run stays paused and keeps its reason for the
    /// owner to resume.
    ///
    /// Only a node that drives runs may call it (the daemon does after it took
    /// the leader role and recovered a stale takeover). Nothing is continued
    /// while the loop shuts down, in locked deny-all mode, when the bot is no
    /// longer at the Full level (its profile is read again now; a bot's own
    /// permission preset outranks the workspace policy, so tightening that
    /// changes nothing here), for a run the owner stopped, for a run parked on
    /// a person (approval, question, secret, handover: those never carry the
    /// restart reason) or for a CLI-model session whose tool outcomes are unknown.
    /// The attempt is written to the audit log before the run starts and an
    /// audit log that cannot be read or written resumes nothing: the bound
    /// holds even when the run takes the daemon down at once.
    ///
    /// It is separate from [`Self::recover`] on purpose: recovery also runs
    /// during shutdown, where resuming would undo the pause. Subagent runs are
    /// left to their parent. Returns the resumed run ids.
    pub async fn auto_resume_after_restart(&self) -> Vec<RunId> {
        let limit = self.sh.cfg.max_auto_resumes;
        let mut resumed = Vec::new();
        if limit == 0
            || self.sh.shutting_down.load(Ordering::SeqCst)
            || self.sh.policy_locked.load(Ordering::SeqCst)
        {
            return resumed;
        }
        let Ok(paused) = self
            .sh
            .storage
            .list_paused_runs_with_reason(task_runtime::RESTART_PAUSE_REASON)
        else {
            return resumed;
        };
        for run in paused {
            if run.parent_run_id.is_some() || self.sh.user_stopped.lock().contains(&run.id) {
                continue;
            }
            if !self.may_continue_unattended(&run) {
                continue;
            }
            // Fail closed: no readable audit log, no resume.
            let Ok(rows) = self.sh.storage.list_audit_for_run(run.user_id, run.id) else {
                continue;
            };
            let count = |action: &str| rows.iter().filter(|r| r.action == action).count();
            let done = count(AUTO_RESUMED_ACTION).saturating_sub(count(AUTO_RESUME_UNUSED_ACTION));
            let done = u32::try_from(done).unwrap_or(u32::MAX);
            if done >= limit {
                let _ = self
                    .sh
                    .storage
                    .set_run_pause_reason(run.id, Some(task_runtime::RESTART_LIMIT_PAUSE_REASON));
                let _ = self.sh.storage.append_audit(
                    run.user_id,
                    Some(run.id),
                    "system",
                    "run.auto_resume_limit",
                    &serde_json::json!({ "attempts": done }),
                );
                continue;
            }
            // The attempt is on record before the run can do (or crash) anything.
            if self
                .sh
                .storage
                .append_audit(
                    run.user_id,
                    Some(run.id),
                    "system",
                    AUTO_RESUMED_ACTION,
                    &serde_json::json!({ "attempt": done + 1, "of": limit }),
                )
                .is_err()
            {
                continue;
            }
            for attempt in 0..5 {
                match self.resume(run.id) {
                    Ok(()) => {
                        resumed.push(run.id);
                        break;
                    }
                    Err(LoopError::StillFinishing(_)) if attempt < 4 => {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                    // Not configured yet, chat busy, shutting down...: it stays
                    // paused with its reason and the owner can resume it. The
                    // run never started, so the attempt is given back (if that
                    // cannot be written it stays counted).
                    Err(_) => {
                        let _ = self.sh.storage.append_audit(
                            run.user_id,
                            Some(run.id),
                            "system",
                            AUTO_RESUME_UNUSED_ACTION,
                            &serde_json::json!({}),
                        );
                        break;
                    }
                }
            }
        }
        resumed
    }

    /// Whether `run` may continue with nobody watching: its bot is at the Full
    /// level (read from the stored profile now, not from what it was when the
    /// run started) and it is not a CLI-model session that was cut off.
    fn may_continue_unattended(&self, run: &storage::Run) -> bool {
        let full = self
            .sh
            .profile_for(run.bot_id)
            .is_ok_and(|p| p.permissions.mode() == permission_engine::AutonomyMode::Full);
        full && self
            .sh
            .storage
            .list_steps(run.id)
            .is_ok_and(|history| !crate::exec::cli_session_interrupted(&history))
    }

    /// Resume any runs paused with `waiting_for_pc` whose target PC desktop is
    /// now online. Returns the run ids that were resumed.
    pub async fn resume_waiting_for_pc(&self) -> Vec<RunId> {
        if self.sh.shutting_down.load(Ordering::SeqCst) {
            return Vec::new();
        }
        let Ok(paused) = self
            .sh
            .storage
            .list_paused_runs_with_reason(computer_target::WAIT_FOR_PC_REASON)
        else {
            return Vec::new();
        };
        let mut resumed = Vec::new();
        for run in paused {
            let Ok(profile) = self.sh.profile_for(run.bot_id) else {
                continue;
            };
            let rc = self.sh.resolve_computer_for_run(&profile, Some(&run));
            if rc.wait_for_pc || rc.unavailable_reason.is_some() {
                continue;
            }
            for attempt in 0..5 {
                match self.resume(run.id) {
                    Ok(()) => {
                        resumed.push(run.id);
                        break;
                    }
                    Err(LoopError::StillFinishing(_)) if attempt < 4 => {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                    Err(_) => break,
                }
            }
        }
        resumed
    }

    fn cancel_wait_pc_timer(&self, run_id: RunId) {
        if let Some(tok) = self.sh.wait_pc_timers.lock().remove(&run_id) {
            tok.cancel();
        }
    }

    fn spawn_wait_pc_timer(&self, run_id: RunId, delay: Duration) {
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        self.cancel_wait_pc_timer(run_id);
        let tok = tokio_util::sync::CancellationToken::new();
        self.sh.wait_pc_timers.lock().insert(run_id, tok.clone());
        let this = self.clone();
        let limit = self.sh.cfg.wait_for_pc_timeout;
        handle.spawn(async move {
            tokio::select! {
                () = tok.cancelled() => return,
                () = tokio::time::sleep(delay) => {}
            }
            this.sh.wait_pc_timers.lock().remove(&run_id);
            if !tok.is_cancelled() {
                this.fail_waiting_pc_run(run_id, limit);
            }
        });
    }

    pub(crate) fn fail_waiting_pc_run(&self, run_id: RunId, timeout: Duration) {
        let Ok(Some(run)) = self.sh.storage.get_run(run_id) else {
            return;
        };
        if run.state != RunState::Paused.as_str()
            || run.pause_reason.as_deref() != Some(computer_target::WAIT_FOR_PC_REASON)
        {
            return;
        }
        let message = format!(
            "timed out waiting for PC desktop to come online after {}",
            format_wait_duration(timeout)
        );
        let ctx = self.ctx_of(run_id);
        if self.rt.fail_paused(run_id, &message).is_ok() {
            crate::usage::finish(&self.sh, run_id);
            self.sh.directives.lock().remove(&run_id);
            self.sh.run_computers.lock().remove(&run_id);
            if let Some(chat_id) = run.chat_id {
                let mut active = self.sh.active.lock();
                if active.get(&chat_id) == Some(&run_id) {
                    active.remove(&chat_id);
                }
            }
            let _ = self.sh.storage.append_audit(
                run.user_id,
                Some(run_id),
                "system",
                "run.wait_pc_timed_out",
                &serde_json::json!({
                    "timeout_ms": u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX),
                }),
            );
            if let Some(ctx) = &ctx {
                self.sh.emit(
                    ctx,
                    Event::Error(RunError {
                        run_id,
                        message: message.clone(),
                        recoverable: false,
                    }),
                );
                self.sh.emit(
                    ctx,
                    Event::RunFinished(RunFinished {
                        run_id,
                        error: Some(message),
                    }),
                );
            }
            self.sh.runs.lock().remove(&run_id);
            self.sh.run_computers.lock().remove(&run_id);
        }
    }

    /// Resume a `Paused` run in the background.  An interrupted model step is
    /// replayed; an interrupted tool call is **never** re-run (it may have had
    /// side effects): the model is told its outcome is unknown.
    ///
    /// # Errors
    /// Fails if the run does not exist, is not `Paused`, or its chat is busy.
    /// [`LoopError::StillFinishing`] if the previous drive task has not yet
    /// released its handle (retry; a second driver is not started).
    pub fn resume(&self, run_id: RunId) -> Result<()> {
        if self.sh.providers.read().setup_required() {
            return Err(LoopError::SetupRequired);
        }
        if self.sh.shutting_down.load(Ordering::SeqCst) {
            return Err(LoopError::ShuttingDown);
        }
        let run = self
            .sh
            .storage
            .get_run(run_id)?
            .ok_or_else(|| LoopError::NotFound(format!("run {run_id}")))?;
        let state = self.rt.state(run_id)?;
        if state != RunState::Paused {
            return Err(RuntimeError::IllegalTransition {
                from: state,
                to: RunState::Running,
            }
            .into());
        }
        // A subagent is not the chat's turn; its parent is.
        let mut reserved_chat = None;
        if run.parent_run_id.is_none()
            && let Some(chat) = run.chat_id
        {
            let mut active = self.sh.active.lock();
            if active.contains_key(&chat) {
                return Err(LoopError::Busy(chat));
            }
            active.insert(chat, run_id);
            reserved_chat = Some(chat);
        }
        // The finishing drive task still owns the map entry. Inserting here
        // would drop its `JoinHandle` (tokio detaches on drop) and that task's
        // later `remove` would then drop the resumed task.
        if !self.spawn(run_id, Start::Resume) {
            if let Some(chat) = reserved_chat {
                let mut active = self.sh.active.lock();
                if active.get(&chat) == Some(&run_id) {
                    active.remove(&chat);
                }
            }
            return Err(LoopError::StillFinishing(run_id));
        }
        Ok(())
    }

    /// Graceful shutdown (a restart must lose nothing).
    ///
    /// 1. Stops accepting new turns / resumes ([`LoopError::ShuttingDown`]).
    /// 2. Cancels in-flight model calls and runs parked on an approval or
    ///    question; their step is marked `Interrupted`.
    /// 3. Lets running *tool* steps finish for up to `grace`, then interrupts
    ///    what is left (an interrupted tool is never replayed on resume).
    /// 4. Every run that was live ends `Paused` (resumable after the next
    ///    start; dangling approvals expire), not `Cancelled`.
    /// 5. Flushes background memory tasks (bounded by `grace`, at least 1 s).
    ///
    /// Queued (not yet started) follow-up messages are in-memory only and are
    /// dropped.  Returns the runs that were paused.  Call
    /// [`Self::recover`] afterwards to checkpoint anything a crash left behind.
    pub async fn shutdown(&self, grace: Duration) -> Vec<RunId> {
        self.sh.shutting_down.store(true, Ordering::SeqCst);
        for (_, tok) in self.sh.wait_pc_timers.lock().drain() {
            tok.cancel();
        }
        let deadline = tokio::time::Instant::now() + grace;
        // Hard stop for the unwinding of interrupted runs.
        let hard = deadline + Duration::from_secs(5);
        let mut seen: HashSet<RunId> = HashSet::new();
        // Runs parked on a person (approval, question, secret, handover) when the
        // shutdown reached them: they wait for the owner, a restart does not resume them.
        let mut parked: HashSet<RunId> = HashSet::new();
        loop {
            let active = self.rt.active_runs();
            if active.is_empty() {
                break;
            }
            let now = tokio::time::Instant::now();
            if now >= hard {
                break;
            }
            for run in active {
                // The owner pressed Stop: that run ends `Cancelled`. Asking it to
                // pause as well would turn the stop into a restart pause.
                if self.sh.user_stopped.lock().contains(&run) {
                    continue;
                }
                seen.insert(run);
                if self.rt.state(run).ok() == Some(RunState::WaitingApproval) {
                    parked.insert(run);
                }
                // A finishing tool step is the only thing worth waiting for.
                let interrupt = now >= deadline || !self.tool_step_in_flight(run);
                self.rt.request_pause(run, interrupt);
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        // Let the drive tasks finish their bookkeeping (`conclude`).
        let handles: Vec<_> = self.sh.tasks.lock().drain().map(|(_, h)| h).collect();
        for h in handles {
            let left = hard.saturating_duration_since(tokio::time::Instant::now());
            let _ = tokio::time::timeout(left.max(Duration::from_millis(200)), h).await;
        }
        // A run that never reached `conclude` leaves its mail waits behind: no polling task
        // may outlive the loop.
        let live: Vec<RunId> = self.sh.runs.lock().keys().copied().collect();
        for run in live.into_iter().chain(seen.iter().copied()) {
            builtin_tools::wait::end_run_mail_waits(&run.to_string());
        }
        let mut paused = Vec::new();
        for run in seen {
            if self.rt.state(run).ok() != Some(RunState::Paused) {
                continue;
            }
            self.expire_approvals(run);
            if let Ok(Some(r)) = self.sh.storage.get_run(run) {
                // Paused by the restart, not by the owner: the next start may
                // continue it (a reason set by something else is kept). A run
                // that waited on a person keeps waiting: it is never stamped.
                if r.pause_reason.is_none() && !parked.contains(&run) {
                    let _ = self
                        .sh
                        .storage
                        .set_run_pause_reason(run, Some(task_runtime::RESTART_PAUSE_REASON));
                }
                let _ = self.sh.storage.append_audit(
                    r.user_id,
                    Some(run),
                    "system",
                    "run.paused_for_shutdown",
                    &serde_json::json!({}),
                );
            }
            paused.push(run);
        }
        let _ =
            tokio::time::timeout(grace.max(Duration::from_secs(1)), self.flush_background()).await;
        // Everything emitted so far (including the tail events of the runs just
        // paused) must be on disk before the process exits.
        self.flush_journal();
        paused
    }

    /// Make every event emitted so far durable (blocks until the journal
    /// writer has synced them).
    pub fn flush_journal(&self) {
        self.sh.flush_journal();
    }

    /// Journal write/sync failures since start (0 = healthy).
    #[must_use]
    pub fn journal_error_count(&self) -> u64 {
        self.sh.journal_error_count()
    }

    /// Whether the run's newest step is a tool step that is still executing
    /// (and the run is not parked waiting for the user).
    fn tool_step_in_flight(&self, run: RunId) -> bool {
        let st = &self.sh.storage;
        if st
            .get_run(run)
            .ok()
            .flatten()
            .is_some_and(|r| r.state == RunState::WaitingApproval.as_str())
        {
            return false;
        }
        st.list_steps(run)
            .ok()
            .and_then(|s| s.last().cloned())
            .is_some_and(|s| s.name == STEP_TOOLS && s.status == StepStatus::Intent.as_str())
    }

    fn expire_approvals(&self, run: RunId) {
        let st = &self.sh.storage;
        for a in st.list_approvals(run).unwrap_or_default() {
            if a.decision.is_none() {
                let _ = st.decide_approval(a.id, "expired");
            }
        }
    }

    /// The bot's permission picture: its stored policy merged with its
    /// persisted grants, per category (what a human-initiated call resolves to).
    ///
    /// # Errors
    /// [`LoopError::NotFound`] / [`LoopError::Profile`] when the bot or its
    /// profile is unusable.
    pub fn effective_policy(&self, bot_id: BotId) -> Result<EffectivePolicy> {
        let profile = self.sh.profile_for(bot_id).map_err(|e| {
            if e.contains("not found") {
                LoopError::NotFound(format!("bot {bot_id}"))
            } else {
                LoopError::Profile(e)
            }
        })?;
        let policy = profile.policy();
        let categories: BTreeMap<PermissionCategory, CategoryDecision> = [
            PermissionCategory::Fs,
            PermissionCategory::Shell,
            PermissionCategory::Desktop,
            PermissionCategory::Browser,
            PermissionCategory::Accounts,
            PermissionCategory::Messaging,
            PermissionCategory::Money,
            PermissionCategory::System,
            PermissionCategory::Remote,
            PermissionCategory::Script,
        ]
        .into_iter()
        .map(|c| {
            let (decision, via_grant, scopes) =
                self.sh.effective_category(bot_id, policy.as_ref(), c);
            (
                c,
                CategoryDecision {
                    decision,
                    via_grant,
                    scopes,
                },
            )
        })
        .collect();
        Ok(EffectivePolicy {
            mode: profile.permissions.mode(),
            policy,
            categories,
            grants: self.list_grants(bot_id),
        })
    }

    /// Wait until the background task of `run_id` (started by this handle) has
    /// finished and return the run state.
    ///
    /// A finished task drops its own map entry, so a missing handle still
    /// returns the persisted state.
    ///
    /// # Errors
    /// Fails if the run is unknown or storage fails.
    pub async fn wait(&self, run_id: RunId) -> Result<RunState> {
        let handle = self.sh.tasks.lock().remove(&run_id);
        if let Some(h) = handle {
            let _ = h.await;
        }
        Ok(self.rt.state(run_id)?)
    }

    // ---- internals ----

    fn insert_user_message(
        &self,
        user_id: UserId,
        chat_id: ChatId,
        run_id: RunId,
        text: &str,
        id: Option<Uuid>,
        source: &str,
    ) -> Result<String> {
        // A key pasted into the chat is stored (and replayed into every later
        // provider request) masked.
        self.sh.refresh_redactor();
        let content = self.sh.redact(text.to_owned());
        self.insert_redacted_user_message(user_id, chat_id, run_id, content, id, source)
    }

    fn insert_redacted_user_message(
        &self,
        user_id: UserId,
        chat_id: ChatId,
        run_id: RunId,
        content: String,
        id: Option<Uuid>,
        source: &str,
    ) -> Result<String> {
        let id = id.unwrap_or_else(Uuid::now_v7);
        let msg = DbMessage {
            id,
            user_id,
            chat_id,
            run_id: Some(run_id),
            role: match self
                .sh
                .storage
                .get_run(run_id)?
                .map(|run| initiator_of(&run.kind))
            {
                Some(InitiatorKind::ExternalAgent) => "external_agent",
                Some(InitiatorKind::ExternalSchedule) => "external_schedule",
                _ => "user",
            }
            .to_owned(),
            content: content.clone(),
            created_at_ms: now_ms(),
            exposure_untrusted: false,
            exposure_private: false,
            exposure_sources: Vec::new(),
        };
        self.sh.storage.insert_message(&msg)?;
        self.sh.storage.set_message_source(id, source)?;
        if let Some(m) = self.sh.cfg.memory.as_ref().filter(|m| m.enabled)
            && self
                .sh
                .storage
                .get_run(run_id)?
                .is_none_or(|r| self.sh.memory_settings(r.bot_id).enabled())
        {
            let _ = m.store.index_message(&msg);
        }
        Ok(content)
    }

    /// Start the drive task. Returns `false` when a handle for `run_id` is
    /// already in the map: the caller must not treat `insert` as taking
    /// ownership of that older live task.
    pub(crate) fn spawn(&self, run_id: RunId, start: Start) -> bool {
        // The task waits until its handle is in the map, then removes that
        // entry only when it is still its own handle. `wait` tolerates the
        // entry already being gone. The removed handle is dropped after the
        // map lock is released (dropping a `JoinHandle` detaches).
        let (tx, rx) = tokio::sync::oneshot::channel();
        let this = self.clone();
        let sh = Arc::clone(&this.sh);
        let mut tasks = self.sh.tasks.lock();
        if tasks.contains_key(&run_id) {
            return false;
        }
        let handle = tokio::spawn(async move {
            let _ = rx.await;
            let my_id = tokio::task::id();
            let after = this.clone();
            this.drive(run_id, start).await;
            #[cfg(test)]
            {
                let gate = sh.task_reap_gate.lock().clone();
                if let Some(gate) = gate {
                    sh.task_reap_entered.store(true, Ordering::SeqCst);
                    gate.wait().await;
                }
            }
            let finished = {
                let mut tasks = sh.tasks.lock();
                let mine = tasks.get(&run_id).is_some_and(|h| h.id() == my_id);
                if mine { tasks.remove(&run_id) } else { None }
            };
            drop(finished);
            if matches!(start, Start::Fresh)
                && !sh.shutting_down.load(Ordering::SeqCst)
                && sh.storage.get_run(run_id).ok().flatten().is_some_and(|r| {
                    r.state == RunState::Paused.as_str()
                        && r.pause_reason.as_deref() == Some(computer_target::WAIT_FOR_PC_REASON)
                })
            {
                tokio::spawn(async move {
                    let _ = after.resume_waiting_for_pc().await;
                });
            }
            #[cfg(test)]
            sh.task_reap_done.store(true, Ordering::SeqCst);
        });
        tasks.insert(run_id, handle);
        drop(tasks);
        let _ = tx.send(());
        true
    }

    // Boxed so the spawn / `conclude` / next-turn recursion has a nameable type.
    #[allow(clippy::too_many_lines)] // one ordered start-up pass; the order is the contract
    fn drive(self, run_id: RunId, start: Start) -> BoxFuture<'static, ()> {
        let activity = crate::usage::Activity::new(&self.sh, run_id);
        Box::pin(async move {
            let _activity = activity;
            let res = match start {
                Start::Fresh => {
                    let run = self.sh.storage.get_run(run_id).ok().flatten();
                    let is_child = run.as_ref().is_some_and(|r| r.parent_run_id.is_some());
                    let mut wait_for_pc = false;
                    let mut unavailable = None;
                    let mut prepare_timed_out = false;
                    let mut computer_notice = None;
                    if !is_child
                        && let Some(run) = &run
                        && let Ok(profile) = self.sh.profile_for(run.bot_id)
                    {
                        // Preparing the computer can take a while and the run has no
                        // cancel token yet: Stop in that window cancels the queued run in
                        // storage, so look for it here instead of finishing the wait.
                        let prepare = self.sh.prepare_run_computer(&profile, run);
                        tokio::pin!(prepare);
                        prepare_timed_out = loop {
                            tokio::select! {
                                done = &mut prepare => break done,
                                () = tokio::time::sleep(Duration::from_millis(200)) => {
                                    if self.rt.state(run_id).ok() == Some(RunState::Cancelled) {
                                        self.conclude(run_id, &Ok(RunState::Cancelled));
                                        return;
                                    }
                                }
                            }
                        };
                        let rc = self.sh.resolve_computer_for_run(&profile, None);
                        computer_notice.clone_from(&rc.notice);
                        wait_for_pc = rc.wait_for_pc;
                        unavailable.clone_from(&rc.unavailable_reason);
                        if let Err(e) = self.sh.bind_computer(run_id, &rc) {
                            let _ = self.rt.pause_queued(run_id, None);
                            self.conclude(run_id, &self.rt.fail_paused(run_id, &e.to_string()));
                            return;
                        }
                        self.sh.run_computers.lock().insert(run_id, rc);
                    }
                    // A child announces itself with `subagent_started` instead.
                    if !is_child && let Some(ctx) = self.ctx_of(run_id) {
                        self.sh.emit(
                            &ctx,
                            Event::RunStarted(RunStarted {
                                run_id,
                                chat_id: ctx.chat_id,
                                bot_id: ctx.bot_id,
                                schedule_id: ctx.schedule_id,
                            }),
                        );
                        if prepare_timed_out {
                            self.sh.emit(
                                &ctx,
                                Event::Error(RunError {
                                    run_id,
                                    message: COMPUTER_PREPARE_TIMEOUT_NOTICE.into(),
                                    recoverable: true,
                                }),
                            );
                        }
                        if let Some(message) = computer_notice {
                            self.sh.emit(
                                &ctx,
                                Event::Error(RunError {
                                    run_id,
                                    message,
                                    recoverable: true,
                                }),
                            );
                        }
                    }
                    if let Some(reason) = unavailable {
                        let result = self.rt.pause_queued(run_id, None);
                        if result.is_ok() {
                            self.conclude(run_id, &self.rt.fail_paused(run_id, &reason));
                        }
                        return;
                    }
                    if wait_for_pc {
                        let pause_res = self
                            .rt
                            .pause_queued(run_id, Some(computer_target::WAIT_FOR_PC_REASON));
                        if matches!(pause_res, Ok(RunState::Paused)) {
                            self.spawn_wait_pc_timer(run_id, self.sh.cfg.wait_for_pc_timeout);
                        }
                        pause_res
                    } else {
                        self.rt.start(run_id).await
                    }
                }
                Start::Resume => self.drive_resume(run_id).await,
            };
            // Stopped before the run could start: that is a stop, not an error.
            let res = match res {
                Err(RuntimeError::IllegalTransition { .. })
                    if self.rt.state(run_id).ok() == Some(RunState::Cancelled) =>
                {
                    Ok(RunState::Cancelled)
                }
                other => other,
            };
            self.conclude(run_id, &res);
        })
    }

    async fn drive_resume(&self, run_id: RunId) -> std::result::Result<RunState, RuntimeError> {
        self.cancel_wait_pc_timer(run_id);
        let run = self
            .sh
            .storage
            .get_run(run_id)?
            .ok_or(RuntimeError::NotFound(run_id))?;
        if run.parent_run_id.is_none()
            && let Ok(profile) = self.sh.profile_for(run.bot_id)
        {
            let provider = self.sh.computer_provider.read().clone();
            if crate::shared::Shared::computer_identity_unbound(&run, provider.as_deref()) {
                self.sh.identity_paused.lock().insert(run_id);
                self.emit_computer_notice(run_id, COMPUTER_IDENTITY_UNBOUND_NOTICE);
                return Ok(RunState::Paused);
            }
            let prepare_timed_out = self.sh.prepare_run_computer(&profile, &run).await;
            let rc = self.sh.resolve_computer_for_run(&profile, Some(&run));
            if let Some(reason) = rc.unavailable_reason.clone() {
                if prepare_timed_out {
                    self.sh.run_computers.lock().insert(run_id, rc);
                    self.emit_computer_notice(run_id, COMPUTER_PREPARE_TIMEOUT_NOTICE);
                }
                return self.rt.fail_paused(run_id, &reason);
            }
            self.sh.bind_computer(run_id, &rc)?;
            let computer_notice = rc.notice.clone();
            self.sh.run_computers.lock().insert(run_id, rc.clone());
            if prepare_timed_out {
                self.emit_computer_notice(run_id, COMPUTER_PREPARE_TIMEOUT_NOTICE);
            }
            if let Some(message) = computer_notice {
                self.emit_computer_notice(run_id, &message);
            }
            if rc.wait_for_pc {
                self.sh
                    .storage
                    .set_run_pause_reason(run_id, Some(computer_target::WAIT_FOR_PC_REASON))?;
                let elapsed = Duration::from_millis(
                    u64::try_from(
                        storage::now_ms()
                            .saturating_sub(run.paused_at_ms.unwrap_or(run.updated_at_ms)),
                    )
                    .unwrap_or(0),
                );
                self.spawn_wait_pc_timer(
                    run_id,
                    self.sh.cfg.wait_for_pc_timeout.saturating_sub(elapsed),
                );
                return Ok(RunState::Paused);
            }
        }
        // Re-plan before replaying an interrupted model request so accepted
        // corrections enter its durable history first.
        if self
            .ctx_of(run_id)
            .is_some_and(|ctx| !ctx.state.lock().steer.is_empty())
        {
            return self.rt.resume_skipping_interrupted(run_id).await;
        }
        match self.rt.resume(run_id).await {
            Err(RuntimeError::NeedsDecision(_)) => {
                self.rt.resume_skipping_interrupted(run_id).await
            }
            other => other,
        }
    }

    fn emit_computer_notice(&self, run_id: RunId, message: &str) {
        let Some(ctx) = self.ctx_of(run_id) else {
            return;
        };
        self.sh.emit(
            &ctx,
            Event::Error(RunError {
                run_id,
                message: message.to_owned(),
                recoverable: true,
            }),
        );
    }

    pub(crate) fn ctx_of(&self, run_id: RunId) -> Option<Arc<crate::shared::RunCtx>> {
        let run = self.sh.storage.get_run(run_id).ok().flatten()?;
        self.sh.ctx(&run).ok()
    }

    /// Persist the final answer, emit the closing events and start any queued turn.
    #[allow(clippy::too_many_lines)] // one terminal bookkeeping pass; the order is the contract
    fn conclude(&self, run_id: RunId, res: &std::result::Result<RunState, RuntimeError>) {
        // A paused run is resumed later, so it may pass through here again.
        // A finished run must not: the stop supervisor can conclude while the
        // drive task is still blocked, and that second call must not emit again.
        let finishing = !matches!(res, Ok(RunState::Paused));
        if finishing && !self.sh.concluded.lock().insert(run_id) {
            self.sh.user_stopped.lock().remove(&run_id);
            return;
        }
        let run = self.sh.storage.get_run(run_id).ok().flatten();
        // Whatever ended the run (done, failed, stopped, paused for a restart), nobody is left
        // to collect its background mail waits: stop their polling and free their slots.
        builtin_tools::wait::end_run_mail_waits(&run_id.to_string());
        if !matches!(res, Ok(RunState::Paused)) {
            builtin_tools::handover_hub().forget(&run_id.to_string());
            crate::usage::finish(&self.sh, run_id);
        }
        crate::compaction::forget_turn(run_id);
        if !matches!(res, Ok(RunState::Paused)) {
            // A finished run's spill files are no longer reachable by the
            // model; crashed runs are swept by age.
            let data_dir = self.sh.storage.data_dir();
            crate::compaction::remove_run_spill(data_dir, run_id);
            crate::compaction::sweep_spill(data_dir, crate::compaction::SPILL_RETENTION);
        }
        if let Some(parent) = run.as_ref().and_then(|r| r.parent_run_id) {
            self.conclude_child(run_id, parent, res);
            return;
        }
        self.sh
            .router
            .human_replays
            .lock()
            .retain(|_, replay| replay.run != Some(run_id));
        let ctx = self.ctx_of(run_id);
        if matches!(res, Ok(RunState::Paused)) {
            // Paused by `shutdown`: no `run_finished` (the run is resumable and
            // a finished marker in its log would end later followers), no
            // queued follow-up turn.
            let approval_timeout = self.sh.approval_paused.lock().remove(&run_id);
            let identity_unbound = self.sh.identity_paused.lock().remove(&run_id);
            let wait_pc = run.as_ref().and_then(|r| r.pause_reason.as_deref())
                == Some(computer_target::WAIT_FOR_PC_REASON);
            if let Some(ctx) = &ctx {
                let message = if approval_timeout {
                    "run paused: nobody answered the approval request in time; resume it with \
                     POST /v1/runs/{id}/resume"
                } else if identity_unbound {
                    "run paused: this computer's identity could not be read; it stays paused                      and can be resumed after the next restart"
                } else if wait_pc {
                    "run paused: waiting for PC desktop to come online"
                } else {
                    "run paused: the daemon is shutting down; resume it after the next start"
                };
                self.sh.emit(
                    ctx,
                    Event::Error(RunError {
                        run_id,
                        message: message.into(),
                        recoverable: true,
                    }),
                );
            }
            self.sh.runs.lock().remove(&run_id);
            self.sh.run_computers.lock().remove(&run_id);
            if let Some(chat_id) = run.as_ref().and_then(|r| r.chat_id) {
                let mut active = self.sh.active.lock();
                if active.get(&chat_id) == Some(&run_id) {
                    active.remove(&chat_id);
                }
            }
            return;
        }
        self.sh.router.tainted_runs.lock().remove(&run_id);
        let error: Option<String> = match res {
            Ok(RunState::Succeeded) => None,
            Ok(RunState::Failed) => Some(
                run.as_ref()
                    .and_then(|r| r.error.clone())
                    .unwrap_or_else(|| "failed".into()),
            ),
            Ok(RunState::Cancelled) => Some("cancelled".into()),
            Ok(other) => Some(format!("stopped in state {other}")),
            Err(e) => Some(e.to_string()),
        };
        // Provider errors can carry URLs with `?key=...`.
        let error = error.map(|e| self.sh.redact(e));
        if error.is_some()
            && let Some(chat_id) = run.as_ref().and_then(|r| r.chat_id)
        {
            // Stopped or failed: the remaining mentioned bots do not answer.
            self.sh.mention_chain.lock().remove(&chat_id);
        }
        if error.is_none()
            && let Some(run) = &run
            && let Some(chat_id) = run.chat_id
            && let Some(text) = self.final_text(run_id)
        {
            // The final answer is persisted, replayed into later requests and fed
            // to memory extraction: mask it as a whole (a secret split across
            // streamed deltas is only whole here).
            let text = self.sh.redact(text);
            let exposure = ctx.as_ref().map(|c| c.taint.lock().clone());
            let msg = DbMessage {
                id: Uuid::now_v7(),
                user_id: run.user_id,
                chat_id,
                run_id: Some(run_id),
                role: "assistant".to_owned(),
                content: text.clone(),
                created_at_ms: now_ms(),
                exposure_untrusted: exposure.as_ref().is_some_and(|t| t.exposure.untrusted),
                exposure_private: exposure.as_ref().is_some_and(|t| t.exposure.private),
                exposure_sources: exposure.map(|t| t.sources().to_vec()).unwrap_or_default(),
            };
            let _ = self.sh.storage.insert_message(&msg);
            if let Some(m) = self.sh.cfg.memory.as_ref().filter(|m| m.enabled)
                && self.sh.memory_settings(run.bot_id).enabled()
            {
                let _ = m.store.index_message(&msg);
            }
            self.enqueue_memory(run, &text);
            self.enqueue_summary(run);
        }
        if let Some(ctx) = &ctx {
            if let Some(message) = &error {
                self.sh.emit(
                    ctx,
                    Event::Error(RunError {
                        run_id,
                        message: message.clone(),
                        recoverable: false,
                    }),
                );
            }
            self.sh
                .emit(ctx, Event::RunFinished(RunFinished { run_id, error }));
        }
        self.sh.runs.lock().remove(&run_id);
        self.sh.run_computers.lock().remove(&run_id);

        let Some(run) = run else {
            self.sh.user_stopped.lock().remove(&run_id);
            return;
        };
        // Stop leaves queued messages where they are and frees the chat so a
        // later send is not Busy. It does not start them.
        // The one exception is a run the owner redirected by writing a new message: that
        // message is queued for exactly this moment and starts now.
        let redirected = self.sh.redirected.lock().remove(&run_id);
        if matches!(res, Ok(RunState::Cancelled)) && !redirected {
            self.release_chat_keep_queue(&run, run_id);
        } else {
            self.start_next_queued(&run, run_id);
        }
        self.sh.user_stopped.lock().remove(&run_id);
    }

    /// Free the chat slot without taking the next queued message.
    fn release_chat_keep_queue(&self, run: &storage::Run, run_id: RunId) {
        let Some(chat_id) = run.chat_id else {
            return;
        };
        let mut active = self.sh.active.lock();
        if active.get(&chat_id) == Some(&run_id) {
            active.remove(&chat_id);
        }
    }

    /// Release the chat after `run_id`, or hand it straight to the next queued
    /// message (see [`Self::start_turn`]'s `handoff`).
    fn start_next_queued(&self, run: &storage::Run, run_id: RunId) {
        let Some(chat_id) = run.chat_id else {
            return;
        };
        // Take the next queued message and keep the chat reserved (the slot
        // stays with this run) until its turn has started, so a concurrent
        // start cannot make the follow-up bounce off `Busy`.
        let (chained, next) = {
            let mut active = self.sh.active.lock();
            let (chained, next) = if active.get(&chat_id) == Some(&run_id) {
                // The rest of a multi-mention message goes before later messages.
                let chained = self
                    .sh
                    .mention_chain
                    .lock()
                    .get_mut(&chat_id)
                    .and_then(std::collections::VecDeque::pop_front);
                let next = if chained.is_some() {
                    None
                } else {
                    self.sh
                        .queued
                        .lock()
                        .get_mut(&chat_id)
                        .and_then(std::collections::VecDeque::pop_front)
                };
                if chained.is_none() && next.is_none() {
                    active.remove(&chat_id);
                }
                (chained, next)
            } else {
                (None, None)
            };
            drop(active);
            (chained, next)
        };
        if let Some((bot, msg_id)) = chained {
            let started = self.start_turn_as_bot(
                chat_id,
                "",
                &kind_for_mention(msg_id),
                None,
                Some(run_id),
                Some(bot),
                true,
                "unknown",
            );
            if started.is_err() {
                self.sh.mention_chain.lock().remove(&chat_id);
                let mut active = self.sh.active.lock();
                if active.get(&chat_id) == Some(&run_id) {
                    active.remove(&chat_id);
                }
            }
        } else if let Some(msg) = next {
            let started = self.start_turn_from(
                chat_id,
                &msg.text,
                &kind_for(msg.initiator),
                None,
                Some(run_id),
                msg.source,
            );
            if started.is_err() {
                // Never lose the follow-up: release the slot and put it back.
                {
                    let mut active = self.sh.active.lock();
                    if active.get(&chat_id) == Some(&run_id) {
                        active.remove(&chat_id);
                    }
                }
                self.sh
                    .queued
                    .lock()
                    .entry(chat_id)
                    .or_default()
                    .push_front(msg);
            }
        }
    }

    /// Hand the finished exchange to the memory pipeline (background task).
    fn enqueue_memory(&self, run: &storage::Run, final_text: &str) {
        if !self.sh.cfg.memory.as_ref().is_some_and(|m| m.enabled)
            || !self.sh.memory_settings(run.bot_id).enabled()
        {
            return;
        }
        if let Some(ex) = crate::memory::Exchange::of(&self.sh, run, final_text) {
            let sh = Arc::clone(&self.sh);
            let activity = crate::usage::Activity::new(&sh, run.id);
            let handle = tokio::spawn(async move {
                let _activity = activity;
                crate::memory::extract(sh, ex).await;
            });
            let mut bg = self.sh.bg.lock();
            bg.retain(|h| !h.is_finished());
            bg.push(handle);
        }
    }

    /// Fold the older part of a long chat into its rolling summary (background task, see
    /// `summary`). Cheap when the chat is under the thresholds: one count query. The chat is
    /// claimed here, before the task exists: a second turn that ends meanwhile spawns nothing.
    pub(crate) fn enqueue_summary(&self, run: &storage::Run) {
        let Some(chat) = run.chat_id else {
            return;
        };
        if run.parent_run_id.is_some()
            || missions::mission_of_kind(&run.kind).is_some()
            || !crate::summary::due(&self.sh, chat, run.bot_id)
        {
            return;
        }
        let Some(claim) = crate::summary::claim(&self.sh, chat) else {
            return;
        };
        let Ok(ctx) = self.sh.ctx(run) else {
            return;
        };
        let sh = Arc::clone(&self.sh);
        let activity = crate::usage::Activity::new(&sh, run.id);
        let handle = tokio::spawn(async move {
            let _activity = activity;
            crate::summary::run(sh, ctx, claim).await;
        });
        let mut bg = self.sh.bg.lock();
        bg.retain(|h| !h.is_finished());
        bg.push(handle);
    }

    fn final_text(&self, run_id: RunId) -> Option<String> {
        let steps = self.sh.storage.list_steps(run_id).ok()?;
        let last = steps.last()?;
        if let Some(text) = crate::router::routed_final_text(last) {
            return Some(text);
        }
        if last.name != STEP_MODEL || status_of(last) != Some(StepStatus::Succeeded) {
            return None;
        }
        step_output::<ModelOut>(last)
            .map(|m| m.text)
            .filter(|t| !t.is_empty())
    }
}

fn record_computer_identity(
    storage: &Storage,
    local_id: &str,
    computer_users: &HashSet<UserId>,
) -> Result<()> {
    for user in storage.list_users()? {
        let previous = storage
            .last_audit_by_action(user.id, "computer.identity")?
            .and_then(|e| e.detail["computer"].as_str().map(str::to_owned));
        // Users who never used computer tools get no identity row.
        if previous.is_none() && !computer_users.contains(&user.id) {
            continue;
        }
        if previous.as_deref() != Some(local_id) {
            storage.append_audit(user.id, None, "system", "computer.identity",
                    &serde_json::json!({
                        "computer": local_id, "previous": previous,
                        "reason": if previous.is_some() {
                            "Local computer identity changed; orphaned grants are inert and paused runs cannot resume"
                        } else {
                            "Local computer identity recorded"
                        },
                    }))?;
        }
    }
    Ok(())
}

fn load_grants(storage: &Storage) -> Grants {
    let mut grants = Grants::default();
    let mut inert_audited = HashSet::new();
    for user in storage.list_users().unwrap_or_default() {
        for e in storage.list_audit(user.id).unwrap_or_default() {
            if !matches!(
                e.action.as_str(),
                AUDIT_GRANT_ALWAYS | AUDIT_GRANT_REVOKED | AUDIT_GRANT_INERT
            ) {
                continue;
            }
            let bot = e.detail["bot_id"]
                .as_str()
                .and_then(|s| s.parse::<Uuid>().ok())
                .map(BotId);
            let (Some(bot_id), Some(target)) = (bot, grant_target(&e.detail)) else {
                continue;
            };
            if e.action == AUDIT_GRANT_INERT {
                inert_audited.insert((
                    bot_id,
                    target.clone(),
                    e.detail["computer"].as_str().map(str::to_owned),
                ));
                for g in &mut grants.always {
                    if g.bot_id == bot_id
                        && g.target == target
                        && g.computer.as_deref() == e.detail["computer"].as_str()
                    {
                        g.inert = true;
                    }
                }
                continue;
            }
            let computer = e.detail["computer"].as_str().map(str::to_owned);
            grants.always.retain(|g| {
                !(g.bot_id == bot_id
                    && g.target == target
                    && (e.action == AUDIT_GRANT_REVOKED || g.computer == computer))
            });
            if e.action == AUDIT_GRANT_ALWAYS {
                grants.always.push(Grant {
                    bot_id,
                    target,
                    granted_at_ms: e.ts_ms,
                    computer,
                    inert: false,
                });
            }
        }
    }
    let mut pending_inert = Vec::new();
    for g in &mut grants.always {
        if legacy_unscoped_computer(g)
            || g.computer
                .as_deref()
                .is_some_and(|scope| scope.ends_with(":local"))
        {
            g.inert = true;
            let key = (g.bot_id, g.target.clone(), g.computer.clone());
            if inert_audited.insert(key) {
                pending_inert.push(g.clone());
            }
        }
    }
    for grant in pending_inert {
        let Ok(Some(bot)) = storage.get_bot(grant.bot_id) else {
            continue;
        };
        let mut detail = grant_detail(&grant);
        detail["reason"] =
            serde_json::json!("legacy desktop/browser grant has no verifiable computer identity");
        let _ = storage.append_audit(bot.user_id, None, "system", AUDIT_GRANT_INERT, &detail);
    }
    grants
}

fn legacy_unscoped_computer(g: &Grant) -> bool {
    if g.computer.is_some() {
        return false;
    }
    match &g.target {
        GrantTarget::Category(category) => matches!(
            category,
            PermissionCategory::Desktop | PermissionCategory::Browser
        ),
        GrantTarget::Tool(name) | GrantTarget::Scoped { tool: name, .. } => {
            name.starts_with("desktop_") || name.starts_with("browser_")
        }
    }
}

fn format_wait_duration(d: Duration) -> String {
    let secs = d.as_secs();
    if secs >= 3600 && secs.is_multiple_of(3600) {
        format!("{}h", secs / 3600)
    } else if secs >= 60 && secs.is_multiple_of(60) {
        format!("{}m", secs / 60)
    } else if secs > 0 {
        format!("{secs}s")
    } else {
        format!("{}ms", d.as_millis())
    }
}

/// The facts of a mission's parked CAPTCHA, read from its ledger row.
fn mission_handover_info(
    row: &missions::ParkedHandover,
    lease: Option<i64>,
    now_ms: i64,
) -> crate::HandoverInfo {
    let left = u64::try_from(row.expires_at_ms.saturating_sub(now_ms)).unwrap_or(0);
    crate::HandoverInfo {
        run_id: RunId(uuid::Uuid::parse_str(&row.run_id).unwrap_or_default()),
        kind: protocol::event::HandoverKind::Captcha,
        bot_id: row.bot_id.clone(),
        mission: Some(crate::MissionTarget {
            mission_id: row.mission_id.clone(),
            item: row.item.clone(),
        }),
        deadline: tokio::time::Instant::now() + std::time::Duration::from_millis(left),
        lease,
    }
}

#[cfg(test)]
mod emit_tests {
    use super::*;
    use protocol::event::CheckpointRestored;

    #[test]
    fn emit_run_event_appends_durable_seq_and_broadcasts() {
        let dir = tempfile::tempdir().unwrap();
        let storage = Arc::new(Storage::open(dir.path()).unwrap());
        let run_id = RunId::new();
        let agent = AgentLoop::new(
            Arc::clone(&storage),
            ToolRegistry::new(),
            Providers::unconfigured(),
            LoopConfig::default(),
        );
        let mut rx = agent.subscribe();

        agent.emit_run_event(
            run_id,
            Event::CheckpointRestored(CheckpointRestored {
                partial: false,
                run_id,
                checkpoint_id: "cp-1".into(),
                safety_checkpoint_id: "cp-safe".into(),
                restored: vec!["/tmp/a.txt".into()],
            }),
        );
        agent.emit_run_event(
            run_id,
            Event::CheckpointRestored(CheckpointRestored {
                partial: false,
                run_id,
                checkpoint_id: "cp-2".into(),
                safety_checkpoint_id: "cp-safe-2".into(),
                restored: vec!["/tmp/b.txt".into()],
            }),
        );

        let first = rx.try_recv().unwrap();
        let second = rx.try_recv().unwrap();
        assert_eq!(first.run_id, run_id);
        assert_eq!(first.envelope.seq, 0);
        assert_eq!(second.envelope.seq, 1);
        assert!(second.gseq > first.gseq);

        let log = storage::read_event_log(dir.path(), run_id).unwrap();
        assert_eq!(log.len(), 2);
        assert_eq!(log[0].seq, 0);
        assert_eq!(log[1].seq, 1);
    }
}
