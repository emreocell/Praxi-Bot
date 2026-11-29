//! Loop configuration: guards, pricing, global policy.

use std::collections::HashMap;
use std::time::Duration;

use std::sync::Arc;

use memory_store::MemoryStore;
use parking_lot::RwLock;
use permission_engine::Policy;
use secret_store::{Redactor, SecretStore};
use storage::EventJournal;
use task_runtime::RetryPolicy;

/// Maximum number of tool definitions on a model request.
pub const DEFAULT_DIRECT_TOOL_LIMIT: usize = agent_router::DEFAULT_DISCOVERY_THRESHOLD;

/// Default [`LoopConfig::schedule_approval_timeout`]: 30 minutes.
pub const DEFAULT_SCHEDULE_APPROVAL_TIMEOUT: Duration = Duration::from_secs(30 * 60);

/// Default [`LoopConfig::approval_timeout`]: 10 minutes.
pub const DEFAULT_APPROVAL_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// Default [`LoopConfig::secret_request_timeout`]: 5 minutes.
pub const DEFAULT_SECRET_REQUEST_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// Default [`LoopConfig::mission_secret_request_timeout`]: 24 hours. A mission's request does not
/// hold a run, and the owner may be away from the desktop.
pub const DEFAULT_MISSION_SECRET_REQUEST_TIMEOUT: Duration = Duration::from_secs(24 * 60 * 60);

/// Default [`LoopConfig::mission_handover_timeout`]: 8 hours. The browser tab stays open while
/// the owner may solve a CAPTCHA or finish phone verification on the page.
pub const DEFAULT_MISSION_HANDOVER_TIMEOUT: Duration = Duration::from_secs(8 * 60 * 60);

/// Default [`LoopConfig::max_parked_handovers_per_mission`]: one page per mission waits for the
/// owner at a time (a bot has one live view; the next CAPTCHA site is given up meanwhile).
pub const DEFAULT_MAX_PARKED_HANDOVERS_PER_MISSION: u32 = 1;

/// Default [`LoopConfig::handover_timeout`]: 5 minutes (a code is valid for about that long).
pub const DEFAULT_HANDOVER_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// Default [`LoopConfig::max_handovers_per_run`].
pub const DEFAULT_MAX_HANDOVERS_PER_RUN: u32 = 4;

/// Default [`LoopConfig::max_secret_requests_per_run`].
pub const DEFAULT_MAX_SECRET_REQUESTS_PER_RUN: u32 = 3;

/// Per-turn safety limits.
#[derive(Debug, Clone)]
pub struct Guards {
    /// Maximum model calls in one turn.
    pub max_steps: u32,
    /// Timeout for a single tool call.
    pub tool_timeout: Duration,
    /// Timeout for one model call including all its provider retries.
    pub model_timeout: Duration,
    /// Identical consecutive tool calls at which a warning is injected.
    pub repeat_warn: u32,
    /// Identical consecutive tool calls at which the turn is stopped.
    pub repeat_stop: u32,
    /// Repetitions of a 2-3 call cycle with unchanged results at which a
    /// recovery hint is added to the tool result (`0` turns cycle detection off).
    pub cycle_warn: u32,
    /// Repetitions of such a cycle at which the turn is stopped.
    pub cycle_stop: u32,
    /// Token budget (prompt + completion, summed over the turn's model calls).
    pub max_tokens_per_turn: u64,
    /// Tool output above this many bytes is spilled to a file.
    pub spill_threshold_bytes: usize,
    /// Bytes of a spilled output kept inline as a preview.
    pub spill_preview_bytes: usize,
    /// Per observation scope (page, window, listing) this many of the newest
    /// tool results are re-sent in full on later model calls of a turn; older
    /// ones become a one-line marker. `0` turns the compaction off.
    pub keep_observations: usize,
    /// When the messages of a model call exceed this many bytes, the oldest
    /// tool results are cut to a short preview. `0` turns the budget off.
    pub turn_context_soft_bytes: usize,
    /// Most times the runtime continues a turn by itself when the model ended it
    /// with work left (a plan with open steps, or "shall I continue?" at the
    /// Full level). `0` turns auto-continue off. Always inside `max_steps`,
    /// `max_tokens_per_turn` and `auto_continue_window`.
    pub auto_continue_max: u32,
    /// Continuations in a row that produced no tool call before auto-continue gives up.
    pub auto_continue_idle: u32,
    /// Auto-continue stops this long after the turn started.
    pub auto_continue_window: Duration,
}

impl Default for Guards {
    fn default() -> Self {
        Self {
            max_steps: 40,
            tool_timeout: Duration::from_secs(120),
            model_timeout: Duration::from_secs(300),
            repeat_warn: 3,
            repeat_stop: 5,
            cycle_warn: 3,
            cycle_stop: 5,
            max_tokens_per_turn: 2_000_000,
            spill_threshold_bytes: 16 * 1024,
            spill_preview_bytes: 2 * 1024,
            keep_observations: 2,
            turn_context_soft_bytes: 96 * 1024,
            auto_continue_max: 25,
            auto_continue_idle: 2,
            auto_continue_window: Duration::from_secs(2 * 60 * 60),
        }
    }
}

/// Rolling summary of the older part of a long chat (see `summary`): when the messages the
/// model would get pass a threshold, the oldest are condensed into one pinned note and only
/// the recent ones stay verbatim. Everything is bounded: a round reads at most
/// `max_input_bytes`, writes at most `max_summary_bytes`, and a chat is summarised again only
/// after it has grown by about `trigger - keep` again. The per-bot switch is `history.summary`.
#[derive(Debug, Clone)]
pub struct HistorySummaryConfig {
    /// Summarise once the chat holds this many unsummarised messages (`0`: never by count).
    pub trigger_messages: usize,
    /// ... or this many bytes of them (`0`: never by size).
    pub trigger_bytes: usize,
    /// The newest messages that stay verbatim (a round never folds them in).
    pub keep_messages: usize,
    /// ... and at most this many bytes of them.
    pub keep_bytes: usize,
    /// Most bytes of messages one round sends to the model (each message is also cut).
    pub max_input_bytes: usize,
    /// Longest summary text kept; the model is asked for less.
    pub max_summary_bytes: usize,
    /// Most rounds after one turn (a very long imported chat catches up over several turns).
    pub max_rounds_per_turn: u32,
    /// Wait after a failed round before the chat is tried again.
    pub failure_cooldown: Duration,
    /// Time limit of one summariser call.
    pub call_timeout: Duration,
}

impl Default for HistorySummaryConfig {
    fn default() -> Self {
        Self {
            // Under the 256 messages / 64 KiB the context window holds: the summary kicks in
            // before anything scrolls out of it.
            trigger_messages: 160,
            trigger_bytes: 40 * 1024,
            keep_messages: 40,
            keep_bytes: 16 * 1024,
            max_input_bytes: 48 * 1024,
            max_summary_bytes: 6 * 1024,
            max_rounds_per_turn: 2,
            failure_cooldown: Duration::from_secs(30 * 60),
            call_timeout: Duration::from_secs(120),
        }
    }
}

/// USD price per million tokens for a model.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ModelPrice {
    /// Uncached prompt tokens.
    pub input_per_mtok: f64,
    /// Completion tokens.
    pub output_per_mtok: f64,
    /// Cached prompt tokens (falls back to `input_per_mtok`).
    pub cached_per_mtok: Option<f64>,
}

impl ModelPrice {
    /// Cost in USD for the given token counts.
    #[must_use]
    #[allow(clippy::cast_precision_loss)]
    pub fn cost(&self, prompt: u64, completion: u64, cached: Option<u64>) -> f64 {
        let cached = cached.unwrap_or(0).min(prompt);
        let fresh = prompt - cached;
        let cached_price = self.cached_per_mtok.unwrap_or(self.input_per_mtok);
        (fresh as f64 * self.input_per_mtok
            + cached as f64 * cached_price
            + completion as f64 * self.output_per_mtok)
            / 1_000_000.0
    }
}

/// Memory hook configuration (ADR-0017): recall before a turn, extraction after.
#[derive(Debug, Clone)]
pub struct MemoryConfig {
    /// The store.
    pub store: Arc<MemoryStore>,
    /// `memory.enabled`; defaults to `true` when a store is given.
    pub enabled: bool,
    /// Token budget of the recall block prepended to the user message.
    pub recall_budget_tokens: usize,
}

impl MemoryConfig {
    /// Enabled hook over `store` with an 800-token recall budget.
    #[must_use]
    pub fn new(store: Arc<MemoryStore>) -> Self {
        Self {
            store,
            enabled: true,
            recall_budget_tokens: 800,
        }
    }

    /// Open `<data_dir>/memory.db` with the keyless [`memory_store::HashEmbedder`]
    /// (384 dimensions; no API key or model download).
    ///
    /// # Errors
    /// Storage or migration failure when opening `memory.db`.
    pub fn open_default(data_dir: impl AsRef<std::path::Path>) -> memory_store::Result<Self> {
        let embedder = Arc::new(memory_store::HashEmbedder::new(384));
        let store = MemoryStore::open(data_dir, embedder)?;
        Ok(Self::new(Arc::new(store)))
    }
}

/// Refresh callback of a [`SharedRedactor`] (re-reads the secret sources).
pub type RedactorRefreshFn = Arc<dyn Fn(&SharedRedactor) + Send + Sync>;

#[derive(Default)]
struct RedactorInner {
    redactor: RwLock<Redactor>,
    /// Values registered by hand (`register`); they survive a refresh.
    pinned: parking_lot::Mutex<Vec<String>>,
    refresher: RwLock<Option<RedactorRefreshFn>>,
    #[cfg(test)]
    before_replace_publish: parking_lot::Mutex<Option<Box<dyn FnOnce() + Send>>>,
    #[cfg(test)]
    register_contended: parking_lot::Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

/// A [`Redactor`] that can be replaced while the loop runs (secrets are added
/// and rotated after startup).  Clones share the same underlying redactor, so
/// the daemon keeps a handle to refresh what the loop already uses.
///
/// Every registered secret is also masked in its JSON-escaped, URL-encoded and
/// base64 (standard and URL-safe) forms.
#[derive(Clone, Default)]
pub struct SharedRedactor(Arc<RedactorInner>);

impl std::fmt::Debug for SharedRedactor {
    // Never print the registered secret values.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SharedRedactor(..)")
    }
}

impl From<Redactor> for SharedRedactor {
    fn from(r: Redactor) -> Self {
        Self::new(r)
    }
}

pub use secret_store::secret_variants;

fn add_with_variants(r: &mut Redactor, value: &str) {
    for v in secret_variants(value) {
        r.add_secret(&v);
    }
}

impl SharedRedactor {
    /// Share `r`.
    #[must_use]
    pub fn new(r: Redactor) -> Self {
        let s = Self::default();
        *s.0.redactor.write() = r;
        s
    }

    /// Replace the redactor atomically (pinned values are kept).
    pub fn replace(&self, mut r: Redactor) {
        // Serialize copying and publication with registration. Releasing this
        // lock before the swap could overwrite a just-registered value.
        let pinned = self.0.pinned.lock();
        for v in pinned.iter() {
            add_with_variants(&mut r, v);
        }
        #[cfg(test)]
        if let Some(hook) = self.0.before_replace_publish.lock().take() {
            hook();
        }
        *self.0.redactor.write() = r;
        drop(pinned);
    }

    /// Mask `value` (and its encoded forms) from now on, immediately and
    /// across later refreshes.
    pub fn register(&self, value: &str) {
        if value.len() < secret_store::MIN_REDACTABLE_SECRET_BYTES {
            return;
        }
        {
            #[cfg(not(test))]
            let mut pinned = self.0.pinned.lock();
            #[cfg(test)]
            let mut pinned = self.0.pinned.try_lock().unwrap_or_else(|| {
                if let Some(hook) = self.0.register_contended.lock().take() {
                    hook();
                }
                self.0.pinned.lock()
            });
            if !pinned.iter().any(|p| p == value) {
                pinned.push(value.to_owned());
            }
        }
        add_with_variants(&mut self.0.redactor.write(), value);
    }

    /// Rebuild from every value in `store` plus `extra` literal secrets (the
    /// daemon token, the vault passphrase, environment keys), each with its
    /// encoded variants.  On a backend failure the previous redactor stays in
    /// place (fail closed: nothing already known is dropped) and the error is
    /// returned.
    ///
    /// # Errors
    /// Backend failures while reading the store.
    pub fn refresh_from_store(
        &self,
        store: Option<&dyn SecretStore>,
        extra: &[String],
    ) -> Result<(), secret_store::SecretError> {
        let mut r = Redactor::new();
        if let Some(s) = store {
            for value in s.all_values()? {
                add_with_variants(&mut r, value.expose());
            }
        }
        for e in extra {
            add_with_variants(&mut r, e);
        }
        self.replace(r);
        Ok(())
    }

    /// Install the callback [`Self::refresh_now`] runs.
    pub fn set_refresher(&self, f: RedactorRefreshFn) {
        *self.0.refresher.write() = Some(f);
    }

    /// Re-read the secret sources now (no-op without a refresher).
    pub fn refresh_now(&self) {
        let f = self.0.refresher.read().clone();
        if let Some(f) = f {
            f(self);
        }
    }

    /// Mask all known values and patterns in `text`.
    #[must_use]
    pub fn redact(&self, text: &str) -> String {
        self.0.redactor.read().redact(text)
    }

    /// Whether `text` contains anything that would be masked.
    #[must_use]
    pub fn contains_secret(&self, text: &str) -> bool {
        self.0.redactor.read().contains_secret(text)
    }
}

/// Lazily created (or injected) event journal of one loop.  Cloning yields a
/// fresh *empty* slot, so a cloned config never shares a writer with the loop
/// it was cloned from.
#[derive(Default)]
pub struct JournalSlot(std::sync::OnceLock<Arc<EventJournal>>);

impl Clone for JournalSlot {
    fn clone(&self) -> Self {
        Self::default()
    }
}

impl std::fmt::Debug for JournalSlot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("JournalSlot(..)")
    }
}

impl JournalSlot {
    /// A slot with `journal` preinstalled (custom sinks, tests).
    #[must_use]
    pub fn with_journal(journal: EventJournal) -> Self {
        let slot = Self::default();
        let _ = slot.0.set(Arc::new(journal));
        slot
    }

    pub(crate) fn get_or_init(&self, init: impl FnOnce() -> EventJournal) -> &Arc<EventJournal> {
        self.0.get_or_init(|| Arc::new(init()))
    }
}

/// Default total wait of a model step for a provider that keeps failing transiently (10 minutes).
pub const DEFAULT_TRANSIENT_OUTAGE_BUDGET: Duration = Duration::from_secs(10 * 60);

/// Default number of automatic resumes of one restart-interrupted run.
pub const DEFAULT_MAX_AUTO_RESUMES: u32 = 3;

/// Default max time a run waits for an offline PC node before failing (24 hours).
pub const DEFAULT_WAIT_FOR_PC_TIMEOUT: Duration = Duration::from_secs(24 * 60 * 60);

/// Configuration of an [`AgentLoop`](crate::AgentLoop).
#[derive(Debug, Clone)]
#[allow(clippy::struct_excessive_bools)] // Independent settings for the loop and replay.
pub struct LoopConfig {
    /// Root computer runs admitted at once on the small host; children share a slot.
    pub max_computer_runs: usize,
    /// Guards.
    pub guards: Guards,
    /// Workspace-wide policy (ADR-0012); bots override per category.
    pub global_policy: Policy,
    /// Retry policy for model steps (they are idempotent).
    pub model_retry: RetryPolicy,
    /// How long in total a model step may wait, with exponential backoff, for a
    /// provider that keeps failing for transient reasons (a rate limit with a
    /// long `Retry-After`, an outage, no network) before the run fails. It is
    /// wall time from the step's first attempt, so a provider's `Retry-After`
    /// served inside a call and the model timeouts count too; the waits
    /// themselves are separate from the short per-call retries of
    /// `model_retry`. `ZERO` fails the step as soon as the per-call retries
    /// are used up.
    pub transient_outage_budget: Duration,
    /// How often one run interrupted by a daemon restart is resumed automatically
    /// (Full-level bots only, see `AgentLoop::auto_resume_after_restart`); `0`
    /// turns the automatic resume off. A run that still does not finish stays
    /// paused for the owner.
    pub max_auto_resumes: u32,
    /// Prices keyed by the full model reference (`provider/model`).
    pub prices: HashMap<String, ModelPrice>,
    /// Tools with `Effect::Read` skip an `Ask` that comes from the policy level
    /// (never from the absolute floors).
    pub read_tools_skip_ask: bool,
    /// Response token cap sent to the provider.
    pub max_tokens: Option<u32>,
    /// Sampling temperature.
    pub temperature: Option<f64>,
    /// Direct-tool threshold for the legacy surface used by CLI sessions and replays.
    pub discovery_threshold: usize,
    /// Reproduce the original tool definitions for recorded model exchanges.
    pub legacy_tool_surface: bool,
    /// Thresholds and budgets of the K0-K3 decision ladder.
    pub ladder: agent_router::LadderConfig,
    /// Hard cap on the whole routing decision of a turn; when it is hit the
    /// turn goes to the main model (`Agent`, K4).
    pub router_budget: Duration,
    /// Masks secrets in tool outputs and emitted events when set.
    pub redactor: Option<SharedRedactor>,
    /// Memory hook; `None` = no memory.
    pub memory: Option<MemoryConfig>,
    /// Rolling summary of long chats.
    pub history_summary: HistorySummaryConfig,
    /// Optional bounded pre-retrieval decision; `None` adds no automatic search.
    pub knowledge_decider: Option<Arc<dyn crate::KnowledgeDecider>>,
    /// How long a schedule-started run waits for an approval (or a question
    /// answer) before it pauses (default [`DEFAULT_SCHEDULE_APPROVAL_TIMEOUT`]).
    pub schedule_approval_timeout: Duration,
    /// How long any other run waits for an approval (or a question answer) before the call is
    /// denied as `expired` and the run carries on (default [`DEFAULT_APPROVAL_TIMEOUT`]; zero =
    /// wait without limit).
    pub approval_timeout: Duration,
    /// The owner's global switch for `secret_request`: with `false` every request is
    /// refused (default `false` until the desktop form ships; the tool is also not
    /// offered, see `BuiltinConfig`).
    pub secret_requests: bool,
    /// Requests one run may make before further ones are refused (default
    /// [`DEFAULT_MAX_SECRET_REQUESTS_PER_RUN`]). A refused or cancelled request counts.
    pub max_secret_requests_per_run: u32,
    /// How long a `secret_request` form waits for the owner before it is cancelled
    /// (default [`DEFAULT_SECRET_REQUEST_TIMEOUT`]); never longer than `approval_timeout`
    /// when that is set.
    pub secret_request_timeout: Duration,
    /// How long the form of a mission's `secret_request` stays open (default
    /// `DEFAULT_MISSION_SECRET_REQUEST_TIMEOUT`). Nothing waits on it: the item is parked.
    pub mission_secret_request_timeout: Duration,
    /// How long a mission's CAPTCHA or phone-verification hand-over stays open (default
    /// [`DEFAULT_MISSION_HANDOVER_TIMEOUT`]). The browser tab is kept; nothing waits on it.
    pub mission_handover_timeout: Duration,
    /// CAPTCHA hand-overs one mission may keep parked for the owner at once (default
    /// [`DEFAULT_MAX_PARKED_HANDOVERS_PER_MISSION`]); a CAPTCHA over the cap gives its item up.
    pub max_parked_handovers_per_mission: u32,
    /// Handovers (a CAPTCHA, a one-time code) one run may ask the owner for
    /// (default [`DEFAULT_MAX_HANDOVERS_PER_RUN`]). A refused or cancelled one counts.
    pub max_handovers_per_run: u32,
    /// How long a handover card waits for the owner (default
    /// [`DEFAULT_HANDOVER_TIMEOUT`]); never longer than `approval_timeout` when set.
    pub handover_timeout: Duration,
    /// How long a run configured with `runtime.computer = "pc"` waits for a
    /// paired PC node before failing (default [`DEFAULT_WAIT_FOR_PC_TIMEOUT`]).
    pub wait_for_pc_timeout: Duration,
    /// Safe mode (decided once at process start): the model gets no tools and
    /// every tool call is refused as unknown, whatever the bot's profile says.
    pub safe_mode: bool,
    /// The Full level's single rule: everything runs without a card except money. When `false`
    /// a Full bot falls back to the older, narrower waivers (an owner-started run browses and
    /// runs allow-listed shell commands, everything else asks). A rollback switch for the
    /// operator; on by default.
    pub full_access_lane: bool,
    /// Why [`Self::full_access_lane`] is off although the operator did not ask for it: the
    /// setting could not be read ([`FullLaneSwitch::problem`]). Shown by the doctor.
    pub full_access_lane_problem: Option<String>,
    /// Where events are journaled.  Empty by default: the loop then creates a
    /// background writer over its own storage on first use.
    pub journal: JournalSlot,
    /// Shared root folder holding per-bot persistent workspaces (`None` = disabled).
    pub workspaces_root: Option<std::path::PathBuf>,
}

/// What the operator's switch for the Full access lane resolved to for one run of the daemon.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FullLaneSwitch {
    /// Whether the lane is on.
    pub enabled: bool,
    /// Why the lane is off although nobody switched it off: the setting could not be read.
    /// A switch that cannot be read is never read as "on", because the switch exists to turn the
    /// lane off.
    pub problem: Option<String>,
}

#[derive(Default, serde::Deserialize)]
struct SecurityFile {
    #[serde(default)]
    security: SecuritySection,
}

#[derive(Default, serde::Deserialize)]
struct SecuritySection {
    full_access_lane: Option<bool>,
}

/// The operator's switch for the Full access lane: `host.toml` `[security] full_access_lane =
/// false`, overridden by `BOT_FULL_ACCESS_LANE` (`on`/`1`/`true`/`yes` or `off`/`0`/`false`/`no`;
/// anything else is ignored). On when neither says otherwise, including when there is no
/// `host.toml`. A `host.toml` that exists but cannot be read or parsed (or has a wrong type
/// there) turns the lane **off** and says why in [`FullLaneSwitch::problem`]: the operator's
/// intent is unknown, and the safe reading of an unknown kill switch is "killed". Off: a bot at
/// the Full level falls back to the older, narrower waivers and everything else asks.
#[must_use]
pub fn full_access_lane_switch(
    host_file: std::io::Result<String>,
    env: Option<&str>,
) -> FullLaneSwitch {
    let on = |enabled| FullLaneSwitch {
        enabled,
        problem: None,
    };
    match env.map(|v| v.trim().to_ascii_lowercase()).as_deref() {
        Some("on" | "1" | "true" | "yes") => return on(true),
        Some("off" | "0" | "false" | "no") => return on(false),
        _ => {}
    }
    let problem = match host_file {
        Ok(text) => match toml::from_str::<SecurityFile>(&text) {
            Ok(file) => return on(file.security.full_access_lane.unwrap_or(true)),
            Err(e) => format!("host.toml is not valid: {}", e.message()),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return on(true),
        Err(e) => format!("host.toml could not be read: {e}"),
    };
    FullLaneSwitch {
        enabled: false,
        problem: Some(problem),
    }
}

impl Default for LoopConfig {
    fn default() -> Self {
        Self {
            max_computer_runs: 1,
            guards: Guards::default(),
            global_policy: Policy::approve_destructive(),
            model_retry: RetryPolicy {
                max_attempts: 3,
                initial_backoff_ms: 500,
                multiplier: 2,
                max_backoff_ms: 8_000,
            },
            transient_outage_budget: DEFAULT_TRANSIENT_OUTAGE_BUDGET,
            max_auto_resumes: DEFAULT_MAX_AUTO_RESUMES,
            prices: HashMap::new(),
            read_tools_skip_ask: true,
            max_tokens: None,
            temperature: None,
            discovery_threshold: DEFAULT_DIRECT_TOOL_LIMIT,
            legacy_tool_surface: false,
            ladder: agent_router::LadderConfig::default(),
            router_budget: Duration::from_secs(2),
            redactor: None,
            memory: None,
            history_summary: HistorySummaryConfig::default(),
            knowledge_decider: None,
            schedule_approval_timeout: DEFAULT_SCHEDULE_APPROVAL_TIMEOUT,
            approval_timeout: DEFAULT_APPROVAL_TIMEOUT,
            secret_requests: false,
            max_secret_requests_per_run: DEFAULT_MAX_SECRET_REQUESTS_PER_RUN,
            secret_request_timeout: DEFAULT_SECRET_REQUEST_TIMEOUT,
            mission_secret_request_timeout: DEFAULT_MISSION_SECRET_REQUEST_TIMEOUT,
            mission_handover_timeout: DEFAULT_MISSION_HANDOVER_TIMEOUT,
            max_parked_handovers_per_mission: DEFAULT_MAX_PARKED_HANDOVERS_PER_MISSION,
            max_handovers_per_run: DEFAULT_MAX_HANDOVERS_PER_RUN,
            handover_timeout: DEFAULT_HANDOVER_TIMEOUT,
            wait_for_pc_timeout: DEFAULT_WAIT_FOR_PC_TIMEOUT,
            safe_mode: false,
            full_access_lane: true,
            full_access_lane_problem: None,
            journal: JournalSlot::default(),
            workspaces_root: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concurrent_refresh_cannot_forget_a_newly_registered_secret() {
        use std::sync::mpsc;
        use std::thread;

        let handle = SharedRedactor::default();
        let secret = "new-credential-with-no-key-shaped-prefix";
        let (copied_tx, copied_rx) = mpsc::channel();
        let (publish_tx, publish_rx) = mpsc::channel();
        // Pause a real replace after it has copied the pinned values, before
        // publication. This forces the exact refresh/registration interleave.
        *handle.0.before_replace_publish.lock() = Some(Box::new(move || {
            copied_tx.send(()).unwrap();
            publish_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        }));
        let (progress_tx, progress_rx) = mpsc::channel();
        let blocked_tx = progress_tx.clone();
        *handle.0.register_contended.lock() = Some(Box::new(move || {
            // A correct refresh serializes registration until it publishes.
            // Signal contention so the test needs no sleep or race lottery.
            blocked_tx.send(()).unwrap();
        }));
        thread::scope(|scope| {
            let refreshing = handle.clone();
            let refresh = scope.spawn(move || refreshing.replace(Redactor::new()));
            copied_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            let registering = handle.clone();
            let registration = scope.spawn(move || {
                registering.register(secret);
                // In the broken implementation registration can finish while
                // replace is paused; the old snapshot then loses the secret.
                let _ = progress_tx.send(());
            });
            progress_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            publish_tx.send(()).unwrap();
            refresh.join().unwrap();
            registration.join().unwrap();
        });
        assert!(handle.contains_secret(secret));
        assert_eq!(handle.redact(secret), secret_store::REDACTED);
        for variant in secret_variants(secret) {
            assert!(handle.contains_secret(&variant), "variant was forgotten");
        }
        // Registration remains pinned across later refreshes as well.
        handle.replace(Redactor::new());
        assert!(handle.contains_secret(secret));
    }

    /// The refresh keeps no change detector, so no rewrite can hide from it: a
    /// same-length rotation (even within one mtime second), a new secret and a
    /// deleted one are all seen by the very next refresh.
    #[test]
    fn refresh_sees_same_size_rotations_new_and_deleted_secrets() {
        let dir = tempfile::tempdir().unwrap();
        let writer = secret_store::EncryptedFileStore::new(dir.path().join("s.enc"), "pw");
        let daemon = secret_store::EncryptedFileStore::new(dir.path().join("s.enc"), "pw");
        let (old, rotated, added) = (
            "rotated-credential-aaaa-0001",
            "rotated-credential-bbbb-0002",
            "added-later-credential-0003",
        );
        assert_eq!(old.len(), rotated.len());
        writer.set("k", old).unwrap();
        let handle = SharedRedactor::default();
        handle.refresh_from_store(Some(&daemon), &[]).unwrap();
        assert!(handle.contains_secret(old));

        writer.set("k", rotated).unwrap();
        writer.set("n", added).unwrap();
        handle.refresh_from_store(Some(&daemon), &[]).unwrap();
        assert!(handle.contains_secret(rotated) && handle.contains_secret(added));
        assert!(!handle.contains_secret(old), "a rotated-out value lingers");

        writer.delete("n").unwrap();
        handle.refresh_from_store(Some(&daemon), &[]).unwrap();
        assert!(!handle.contains_secret(added));
        assert!(handle.contains_secret(rotated));

        // An unreadable backend fails closed: the previous set stays.
        let wrong = secret_store::EncryptedFileStore::new(dir.path().join("s.enc"), "other");
        assert!(handle.refresh_from_store(Some(&wrong), &[]).is_err());
        assert!(handle.contains_secret(rotated));
    }

    #[test]
    fn cost_splits_cached_tokens() {
        let p = ModelPrice {
            input_per_mtok: 2.0,
            output_per_mtok: 10.0,
            cached_per_mtok: Some(0.5),
        };
        let c = p.cost(1_000_000, 100_000, Some(400_000));
        assert!((c - (1.2 + 0.2 + 1.0)).abs() < 1e-9);
    }
    /// The operator's kill switch: on by default, read from `host.toml` and the environment, and
    /// never read as "on" when it cannot be read (second review, finding 3).
    #[test]
    fn the_full_lane_switch_fails_closed_when_host_toml_cannot_be_read() {
        let file = |text: &str| -> std::io::Result<String> { Ok(text.to_owned()) };
        // On by default: no file, an empty file, or a file with no such setting.
        let missing = Err(std::io::Error::from(std::io::ErrorKind::NotFound));
        assert!(full_access_lane_switch(missing, None).enabled);
        assert!(full_access_lane_switch(file(""), None).enabled);
        assert!(full_access_lane_switch(file("[browser]\nhuman_like=true"), None).enabled);
        assert_eq!(
            full_access_lane_switch(file("[security]\nfull_access_lane=true"), None),
            FullLaneSwitch {
                enabled: true,
                problem: None
            }
        );
        // Switched off by the operator: not a problem, a choice.
        let off = full_access_lane_switch(file("[security]\nfull_access_lane=false"), None);
        assert!(!off.enabled && off.problem.is_none());
        assert!(!full_access_lane_switch(file(""), Some(" OFF ")).enabled);
        assert!(!full_access_lane_switch(file(""), Some("0")).enabled);
        // The environment is the explicit word and wins; anything else in it is ignored.
        assert!(
            full_access_lane_switch(file("[security]\nfull_access_lane=false"), Some("on")).enabled
        );
        assert!(
            !full_access_lane_switch(file("[security]\nfull_access_lane=false"), Some("garbage"))
                .enabled
        );

        // A file that cannot be read or parsed turns the lane OFF and says why.
        for broken in [
            "not toml [",
            "[security]\nfull_access_lane = \"false\"",
            "[security\nfull_access_lane = false",
            "[security]\nfull_access_lane = false\nfull_access_lane = true",
        ] {
            let got = full_access_lane_switch(file(broken), None);
            assert!(!got.enabled, "{broken}");
            assert!(
                got.problem
                    .as_deref()
                    .is_some_and(|p| p.contains("host.toml")),
                "{broken}: {got:?}"
            );
        }
        let denied = Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied));
        let got = full_access_lane_switch(denied, None);
        assert!(!got.enabled && got.problem.is_some());
        // An explicit environment word is the operator's, even next to a broken file.
        let got = full_access_lane_switch(file("not toml ["), Some("on"));
        assert!(got.enabled && got.problem.is_none());
    }
}
