//! Telegram ↔ Daemon bridge (`TelegramConfig`, `TelegramChannel`).

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use channel_api::control::{
    Control, OwnerId, Say, StopPress, canonical, keep_label, parse_stop_callback, say,
    stop_cancel_callback, stop_confirm_callback, stop_label,
};
use channel_api::notice::{
    Feedback, Flavor, NoticeLang, OwnerNotice, feedback, parse_reply, parse_retry_callback, render,
    reply_error_feedback, retry_callback,
};
use futures::FutureExt;
use futures::stream::{self, BoxStream, StreamExt};
use parking_lot::Mutex;
use protocol::{BotId, ChatId, Envelope, Event, RunId, ToolCallId};
use secret_store::{MemoryStore, Redactor, SecretRef, SecretStore, screen_inbound};
use serde_json::Value;
use tokio::sync::{Mutex as AsyncMutex, Notify, watch};
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::bot_api::{
    BotApiClient, DEFAULT_EDIT_INTERVAL, DEFAULT_TELEGRAM_API_URL, InlineKeyboardMarkup,
    ThrottledEditor, Update,
};
use crate::channel_trait::{
    Channel, ChannelCaps, ChatRef, IncomingKind, IncomingMessage, InlineButton, OutgoingMessage,
};
use crate::control::{Answer, ControlHub};
use crate::daemon_client::{
    ApprovalDecision, DaemonClient, DeliveryKind, format_approval_callback,
    format_question_callback, parse_approval_callback, parse_question_callback,
};
use crate::error::{Result, TelegramError};
use crate::inbox::{DeliveryReceipt, Inbox, MAX_ATTEMPTS};
use crate::messages::{Language, Message};
use crate::notices::{NoticeBook, follow_notices};
use crate::pairing::{
    PairAttempt, PairingStore, TELEGRAM_BOT_TOKEN_SECRET, UNPAIRED_REFUSAL_TEXT, load_bot_token,
};

/// Default `getUpdates` long-polling timeout in seconds.
pub const DEFAULT_POLL_TIMEOUT_SECS: u64 = 25;

/// Default base interval between local drains of the active run streams (and base of the
/// `getUpdates` error backoff). It never shortens the `getUpdates` long poll itself.
pub const DEFAULT_POLL_BACKOFF: Duration = Duration::from_millis(100);

/// Upper bound of the drain interval while active runs produce no events (e.g. waiting
/// for an approval for hours).
const MAX_IDLE_DRAIN_INTERVAL: Duration = Duration::from_millis(500);

/// Maximum number of simultaneously tracked run streams (parents plus subagent children).
const MAX_ACTIVE_RUNS: usize = 64;

/// Bound of the remembered "already attached" run ids.
const MAX_ATTACHED_RUNS: usize = 4096;

/// How long a message queued behind another run is searched for its own run.
const QUEUED_TTL: Duration = Duration::from_secs(30 * 60);

/// Minimum interval between daemon lookups for a queued message's run.
const QUEUED_CHECK_INTERVAL: Duration = Duration::from_secs(1);

/// Longest voice note transcribed (seconds).
const MAX_VOICE_SECS: u32 = 120;
/// Longest incoming text forwarded to the daemon (Telegram itself caps at 4096).
const MAX_INCOMING_CHARS: usize = 8192;

/// How long an approval card in this chat stays answerable. After this the
/// buttons stop working; the desktop app can still decide.
const APPROVAL_CARD_TTL_MS: i64 = 10 * 60 * 1000;

/// Maximum number of outstanding approval/question tokens remembered.
const MAX_PENDING_PROMPTS: usize = 1024;

/// Upper bound of the exponential error backoff.
const MAX_ERROR_BACKOFF: Duration = Duration::from_secs(30);

/// First wait after the fast 409 retries, then doubled until the cap.
const CONFLICT_RECOVERY_BASE: Duration = Duration::from_secs(30);
/// Slow conflict retries never poll more often than this.
const CONFLICT_RECOVERY_MAX: Duration = Duration::from_secs(5 * 60);

/// Exponential delay for polling again after a terminal Telegram 409.
/// `step` is 1 for the first slow attempt. Zero bases are rejected so a
/// misconfigured channel cannot tight-loop.
pub(crate) fn conflict_recovery_delay(step: u32, base: Duration, cap: Duration) -> Duration {
    let base = if base.is_zero() {
        CONFLICT_RECOVERY_BASE
    } else {
        base
    };
    let cap = cap.max(base);
    let shift = step.saturating_sub(1).min(16);
    base.saturating_mul(1u32 << shift).min(cap)
}

/// A continuously ready SSE stream must yield back to inbound polling.
const MAX_DRAIN_EVENTS: usize = 32;
const MAX_EVENTS_PER_RUN: usize = 8;
const MAX_DRAIN_TIME: Duration = Duration::from_millis(25);
const MAX_INBOX_PER_PASS: usize = 32;

/// Delay before the next poll after `err` (the `failures`-th consecutive failure).
pub(crate) fn poll_error_delay(err: &TelegramError, failures: u32, base: Duration) -> Duration {
    if let TelegramError::RateLimited { retry_after_secs } = err {
        Duration::from_secs((*retry_after_secs).clamp(1, 120))
    } else {
        let shift = failures.saturating_sub(1).min(16);
        base.saturating_mul(1u32 << shift).min(MAX_ERROR_BACKOFF)
    }
}

/// Current bridge lifecycle. Conflict keeps polling on a slow backoff until
/// `getUpdates` succeeds, or until the channel is restarted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChannelStatus {
    Running,
    Stopped,
    Conflict,
}

/// Configuration for [`TelegramChannel`].
#[derive(Clone)]
pub struct TelegramConfig {
    /// Secret store holding the Telegram bot token and other secrets to redact.
    pub secret_store: Arc<dyn SecretStore>,
    /// Called once when polling stops due to Telegram 409.
    pub on_conflict: Option<Arc<dyn Fn() + Send + Sync>>,
    /// Delay between the three bounded retries for overlapping long polls.
    pub conflict_backoff: Duration,
    /// First delay after those retries, before the next `getUpdates`.
    pub conflict_recovery_base: Duration,
    /// Cap for [`conflict_recovery_base`](Self::conflict_recovery_base). Several minutes.
    pub conflict_recovery_max: Duration,
    /// Secret reference pointing to the bot token inside `secret_store`.
    pub bot_token_secret: SecretRef,
    /// Base URL for the Telegram Bot API (defaults to `https://api.telegram.org`).
    pub api_base_url: String,
    /// Long-polling timeout passed to `getUpdates` when idle.
    pub poll_timeout_secs: u64,
    /// Base interval for draining active run streams and for the `getUpdates` error backoff.
    pub poll_backoff: Duration,
    /// Minimum interval between `editMessageText` calls for streaming answers (default 1 s).
    pub edit_interval: Duration,
    /// Wall-clock budget of one drain pass over the active runs.
    pub(crate) drain_budget: Duration,
    /// Optional path to persist paired user IDs and chat→bot mappings on disk.
    pub state_path: Option<PathBuf>,
    /// Optional default bot ID to use when a chat has not explicitly run `/use <bot>`.
    pub default_bot_id: Option<BotId>,
    /// Pre-paired Telegram user IDs loaded at startup.
    pub paired_users: Vec<i64>,
    /// Additional literal secret strings to register with the [`Redactor`].
    pub extra_redactor_secrets: Vec<String>,
    /// Desktop app language (`en`, `tr`, ...), used for a newly paired chat when
    /// Telegram sends no supported language code. `None` falls back to English.
    pub desktop_language: Option<String>,
}

impl fmt::Debug for TelegramConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TelegramConfig")
            .field("bot_token_secret", &self.bot_token_secret)
            .field("api_base_url", &self.api_base_url)
            .field("poll_timeout_secs", &self.poll_timeout_secs)
            .field("edit_interval", &self.edit_interval)
            .field("state_path", &self.state_path)
            .field("default_bot_id", &self.default_bot_id)
            .field("paired_users", &self.paired_users)
            .field("desktop_language", &self.desktop_language)
            .finish_non_exhaustive()
    }
}

impl TelegramConfig {
    /// Create a configuration reading [`TELEGRAM_BOT_TOKEN_SECRET`] from `secret_store`.
    ///
    /// # Panics
    /// Never: [`TELEGRAM_BOT_TOKEN_SECRET`] is a valid secret name.
    #[must_use]
    pub fn new(secret_store: Arc<dyn SecretStore>) -> Self {
        Self {
            secret_store,
            on_conflict: None,
            conflict_backoff: Duration::from_secs(15),
            conflict_recovery_base: CONFLICT_RECOVERY_BASE,
            conflict_recovery_max: CONFLICT_RECOVERY_MAX,
            bot_token_secret: SecretRef::new(TELEGRAM_BOT_TOKEN_SECRET)
                .expect("default telegram secret name is valid"),
            api_base_url: DEFAULT_TELEGRAM_API_URL.to_owned(),
            poll_timeout_secs: DEFAULT_POLL_TIMEOUT_SECS,
            poll_backoff: DEFAULT_POLL_BACKOFF,
            edit_interval: DEFAULT_EDIT_INTERVAL,
            drain_budget: MAX_DRAIN_TIME,
            state_path: None,
            default_bot_id: None,
            paired_users: Vec::new(),
            extra_redactor_secrets: Vec::new(),
            desktop_language: None,
        }
    }

    /// Convenience constructor for tests: creates a [`MemoryStore`] with `bot_token` stored.
    ///
    /// # Panics
    /// Panics if `bot_token` is empty.
    #[must_use]
    pub fn with_in_memory_token(bot_token: &str) -> Self {
        let store = Arc::new(MemoryStore::new());
        store
            .set(TELEGRAM_BOT_TOKEN_SECRET, bot_token)
            .expect("storing token in memory store succeeds");
        Self::new(store)
    }

    /// Override the [`SecretRef`] used to look up the bot token.
    #[must_use]
    pub fn with_token_secret(mut self, secret_ref: SecretRef) -> Self {
        self.bot_token_secret = secret_ref;
        self
    }

    /// Override the Telegram Bot API base URL (e.g. a local `wiremock` URI).
    #[must_use]
    pub fn with_api_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.api_base_url = base_url.into();
        self
    }

    /// Override the `getUpdates` long-polling timeout in seconds.
    #[must_use]
    pub fn with_poll_timeout_secs(mut self, secs: u64) -> Self {
        self.poll_timeout_secs = secs;
        self
    }

    /// Override the poll backoff duration.
    #[must_use]
    pub fn with_poll_backoff(mut self, backoff: Duration) -> Self {
        self.poll_backoff = backoff;
        self
    }

    /// Override the minimum interval between `editMessageText` calls.
    #[must_use]
    pub fn with_edit_interval(mut self, interval: Duration) -> Self {
        self.edit_interval = interval;
        self
    }

    /// Lift the wall-clock budget of a drain pass, so a test sees a run's events
    /// delivered by the event quotas alone, not by how fast the machine is.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn with_unbounded_drain_time(mut self) -> Self {
        self.drain_budget = Duration::from_secs(3600);
        self
    }

    /// Persist paired users and chat mappings to `path`.
    #[must_use]
    pub fn with_state_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.state_path = Some(path.into());
        self
    }

    /// Set the default [`BotId`] for chats that have not used `/use <bot>`.
    #[must_use]
    pub fn with_default_bot(mut self, bot_id: BotId) -> Self {
        self.default_bot_id = Some(bot_id);
        self
    }

    /// Pre-seed paired Telegram user IDs.
    #[must_use]
    pub fn with_paired_users(mut self, users: impl IntoIterator<Item = i64>) -> Self {
        self.paired_users = users.into_iter().collect();
        self
    }

    /// Desktop app language for newly paired chats without a supported Telegram
    /// language code. Unsupported values fall back to English.
    #[must_use]
    pub fn with_desktop_language(mut self, language: impl Into<String>) -> Self {
        self.desktop_language = Some(language.into());
        self
    }

    /// Register extra secret strings with the output [`Redactor`].
    #[must_use]
    pub fn with_extra_secrets(mut self, secrets: impl IntoIterator<Item = String>) -> Self {
        self.extra_redactor_secrets = secrets.into_iter().collect();
        self
    }
}

struct ActiveRun {
    telegram_chat_id: i64,
    run_id: RunId,
    stream: BoxStream<'static, Envelope>,
    editor: ThrottledEditor,
    answer_buf: String,
    tool_names: HashMap<ToolCallId, String>,
    finished: bool,
    /// Subagent run: only approvals, questions and errors are surfaced for it.
    is_child: bool,
    cancel: CancellationToken,
}

/// Result of [`TelegramChannel::attach_run`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AttachOutcome {
    Attached,
    /// The run is already streamed (a steered message returned the same run id).
    AlreadyFollowed,
    /// `MAX_ACTIVE_RUNS` is reached; nothing was subscribed.
    Full,
}

/// A user message queued behind an active run; its own run is attached once it starts.
struct QueuedTurn {
    daemon_chat: ChatId,
    /// Unix ms when the first still-unattached message was queued.
    queued_at_ms: i64,
    queued_at: Instant,
    last_check: Option<Instant>,
    count: usize,
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

/// The part of a streamed answer that is safe to show while it is still growing.
///
/// A secret split across two deltas has no complete match yet, so its leading characters
/// would slip through redaction and stay visible in Telegram. Withhold the trailing
/// (possibly unfinished) whitespace-delimited token; the full text is sent at the end.
pub(crate) fn safe_stream_prefix(text: &str) -> &str {
    text.char_indices()
        .rev()
        .find(|(_, c)| c.is_whitespace())
        .map_or("", |(i, c)| &text[..i + c.len_utf8()])
}

#[derive(Debug, Clone)]
struct PendingQuestion {
    telegram_chat_id: i64,
    options: Vec<String>,
}

#[derive(Default)]
struct RuntimeState {
    next_offset: Option<i64>,
    active_runs: Vec<ActiveRun>,
    run_controls: HashMap<RunId, (i64, CancellationToken)>,
    chat_active_run: HashMap<i64, RunId>,
    pending_questions: HashMap<ToolCallId, PendingQuestion>,
    chat_pending_question: HashMap<i64, ToolCallId>,
    /// Runs this bridge already attached to (never subscribe to the same run twice).
    attached_runs: HashSet<RunId>,
    /// Telegram chat -> messages queued behind a run, still waiting for their own run.
    queued: HashMap<i64, QueuedTurn>,
}

struct Inner {
    config: TelegramConfig,
    bot_api: BotApiClient,
    api_client: Arc<dyn DaemonClient>,
    pairing: PairingStore,
    redactor: Redactor,
    runtime: Mutex<RuntimeState>,
    inbox: Inbox,
    inbox_gate: AsyncMutex<()>,
    priority_gate: AsyncMutex<()>,
    drain_gate: AsyncMutex<()>,
    inbox_wake: Notify,
    priority_wake: Notify,
    clock_epoch_ms: i64,
    clock_started: Instant,
    #[cfg(test)]
    clock_offset_ms: std::sync::atomic::AtomicI64,
    /// Approval requests this bridge sent: `call_id` -> Telegram chat that received the buttons.
    /// A callback is only honoured for an entry issued to the pressing chat (anti-forgery).
    pending_approvals: Mutex<HashMap<ToolCallId, (i64, i64)>>,
    /// Approvals that carry details: only "approve once" may be pressed for
    /// them, whatever callback data arrives (the daemon refuses a grant too).
    once_only_approvals: Mutex<HashSet<ToolCallId>>,
    /// Approvals whose card fit one message and carries the run-scoped control
    /// grant button. Only these accept the run-control scope from this chat.
    run_control_approvals: Mutex<HashSet<ToolCallId>>,
    /// Key identifying the bot the persisted polling offset belongs to.
    offset_key: String,
    cancel: CancellationToken,
    status: watch::Sender<ChannelStatus>,
    /// Wakes the run loop when a run stream was added.
    wake: Notify,
    /// The owner notices pushed to this bot's chats (what `/answer` and the retry button name).
    notices: NoticeBook,
    /// Mission commands (`/missions`, `/pause`, ...): rate limit and stop confirmations.
    control: ControlHub,
}

/// Own streams outside the runtime lock. Dropping a cancelled drain restores all
/// still-live streams; a concurrent Stop marks their tokens and they are discarded.
struct ActiveRunsLease<'a> {
    inner: &'a Inner,
    runs: Vec<ActiveRun>,
}

impl Drop for ActiveRunsLease<'_> {
    fn drop(&mut self) {
        let mut rt = self.inner.runtime.lock();
        for run in self.runs.drain(..) {
            if run.finished || run.cancel.is_cancelled() {
                rt.run_controls.remove(&run.run_id);
                if rt.chat_active_run.get(&run.telegram_chat_id) == Some(&run.run_id) {
                    rt.chat_active_run.remove(&run.telegram_chat_id);
                }
            } else {
                rt.active_runs.push(run);
            }
        }
    }
}

fn permanent_delivery_error(error: &TelegramError) -> bool {
    match error {
        TelegramError::DaemonHttp { status, .. } => (400..500).contains(status) && *status != 429,
        TelegramError::TelegramApi {
            error_code: Some(code),
            ..
        } => (400..500).contains(code) && *code != 429,
        TelegramError::Config(_) | TelegramError::Malformed(_) => true,
        _ => false,
    }
}

/// Telegram channel bridge implementing [`Channel`] and driving the long-polling loop.
#[derive(Clone)]
pub struct TelegramChannel {
    inner: Arc<Inner>,
    task: Arc<Mutex<Option<JoinHandle<()>>>>,
}

impl fmt::Debug for TelegramChannel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TelegramChannel")
            .field("base_url", &self.inner.bot_api.base_url())
            .field("paired_users", &self.inner.pairing.paired_users().len())
            .finish_non_exhaustive()
    }
}

fn compact_one_line(text: &str, max_chars: usize) -> String {
    let single = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if single.chars().count() <= max_chars {
        single
    } else {
        let prefix: String = single.chars().take(max_chars.saturating_sub(1)).collect();
        format!("{prefix}…")
    }
}

fn compact_json(v: &Value, max_chars: usize) -> String {
    if v.is_null() {
        return String::new();
    }
    if let Some(obj) = v.as_object()
        && obj.is_empty()
    {
        return String::new();
    }
    let raw = serde_json::to_string(v).unwrap_or_default();
    compact_one_line(&raw, max_chars)
}

/// Only `https` (or plain `http` to a loopback host, for tests) may carry the bot token.
fn validate_base_url(url: &str) -> Result<()> {
    let lower = url.to_ascii_lowercase();
    let loopback = ["http://127.0.0.1", "http://localhost", "http://[::1]"]
        .iter()
        .any(|p| {
            lower.strip_prefix(p).is_some_and(|rest| {
                rest.is_empty() || rest.starts_with(':') || rest.starts_with('/')
            })
        });
    if lower.starts_with("https://") || loopback {
        Ok(())
    } else {
        Err(TelegramError::Config(
            "telegram api_base_url must use https (http is allowed for loopback only)".into(),
        ))
    }
}

/// Button labels follow the chat language; callback data never changes with it.
fn approval_markup(
    a: &protocol::event::ApprovalNeeded,
    offer_run_control: bool,
    language: Language,
) -> Option<InlineKeyboardMarkup> {
    let for_task = a
        .details
        .as_ref()
        .and_then(protocol::approval_text::control_grant_program)
        .map(|program| {
            InlineButton::new(
                Message::ApproveForTask { program: &program }.render(language),
                format_approval_callback(a.call_id, "run"),
            )
        });
    let row = channel_api::approval::approval_row(
        a.details.is_some(),
        offer_run_control,
        InlineButton::new(
            Message::ApproveOnce.render(language),
            format_approval_callback(a.call_id, "once"),
        ),
        for_task,
        InlineButton::new(
            Message::Always.render(language),
            format_approval_callback(a.call_id, "always"),
        ),
        InlineButton::new(
            Message::Deny.render(language),
            format_approval_callback(a.call_id, "deny"),
        ),
    );
    InlineKeyboardMarkup::from_rows(vec![row])
}

/// A spoken transcript, trimmed, with a pasted secret cut out. The flag is
/// `Some(only_secrets)` when one was. It takes the original by value so no copy of it
/// stays in the caller.
#[allow(clippy::needless_pass_by_value)] // by value on purpose: the original is dropped here
fn cut_secrets(text: String) -> (String, Option<bool>) {
    match screen_inbound(text.trim()) {
        Some(screened) => (screened.text, Some(screened.only_secrets)),
        None => (text.trim().to_owned(), None),
    }
}

/// The mission command in `text` (`/missions`, `/gorev yeni ...`, `/stop 1a2b3c4d`), in either
/// language; `None` for anything else, including a bare `/stop` (that stops the chat's run).
fn control_command(text: &str) -> Option<Control> {
    let rest = text.trim().strip_prefix('/')?;
    let (head, arg) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
    Control::parse(head.split('@').next().unwrap_or(head), arg)
}

/// Whether `text` is just `/name` (or its Turkish name, `/name@bot`), with nothing after it.
fn bare_command(text: &str, name: &str) -> bool {
    let Some(rest) = text.trim().strip_prefix('/') else {
        return false;
    };
    let head = rest.split('@').next().unwrap_or(rest);
    !rest.contains(char::is_whitespace) && canonical(head) == name
}

/// The text after `/answer` (or `/answer@bot`), if `text` is that command.
fn answer_arg(text: &str) -> Option<&str> {
    let t = text.trim();
    (t == "/answer" || t.starts_with("/answer ") || t.starts_with("/answer@")).then(|| {
        t.split_once(char::is_whitespace)
            .map_or("", |(_, rest)| rest.trim())
    })
}

impl TelegramChannel {
    /// Construct a [`TelegramChannel`] without spawning the background polling task.
    ///
    /// Resolves the bot token from `config.secret_store` and initialises the
    /// [`Redactor`] with all secrets currently in the store.
    ///
    /// # Errors
    /// Returns an error if the bot token is missing from `config.secret_store`,
    /// the store cannot be read, or the state file cannot be opened.
    pub fn new(config: TelegramConfig, api_client: Arc<dyn DaemonClient>) -> Result<Self> {
        validate_base_url(&config.api_base_url)?;
        let token = load_bot_token(&*config.secret_store, &config.bot_token_secret)?;
        let offset_key = token
            .expose()
            .split_once(':')
            .map_or("bot", |(id, _)| id)
            .to_owned();
        let mut redactor = Redactor::from_store(&*config.secret_store)?;
        redactor.add_secret(token.expose());
        for extra in &config.extra_redactor_secrets {
            redactor.add_secret(extra);
        }

        let pairing = match &config.state_path {
            Some(path) => PairingStore::open(path)?,
            None => PairingStore::in_memory(),
        };
        for &uid in &config.paired_users {
            pairing.add_paired_user(uid)?;
        }

        let inbox_path = config.state_path.as_ref().map(|path| {
            path.parent()
                .unwrap_or_else(|| std::path::Path::new("."))
                .join("telegram-inbox.jsonl")
        });
        let inbox = Inbox::open(inbox_path, &offset_key)?;
        let bot_api = BotApiClient::with_base_url(token, &config.api_base_url);
        let runtime = RuntimeState {
            next_offset: pairing.saved_offset(&offset_key),
            ..RuntimeState::default()
        };
        let inner = Arc::new(Inner {
            config,
            bot_api,
            pairing,
            redactor,
            runtime: Mutex::new(runtime),
            inbox,
            inbox_gate: AsyncMutex::new(()),
            priority_gate: AsyncMutex::new(()),
            drain_gate: AsyncMutex::new(()),
            inbox_wake: Notify::new(),
            priority_wake: Notify::new(),
            clock_epoch_ms: now_ms(),
            clock_started: Instant::now(),
            #[cfg(test)]
            clock_offset_ms: std::sync::atomic::AtomicI64::new(0),
            pending_approvals: Mutex::new(HashMap::new()),
            once_only_approvals: Mutex::new(HashSet::new()),
            run_control_approvals: Mutex::new(HashSet::new()),
            offset_key,
            cancel: CancellationToken::new(),
            status: watch::channel(ChannelStatus::Stopped).0,
            wake: Notify::new(),
            notices: NoticeBook::default(),
            control: ControlHub::new(Arc::clone(&api_client)),
            api_client,
        });

        Ok(Self {
            inner,
            task: Arc::new(Mutex::new(None)),
        })
    }

    /// Start the Telegram channel bridge in a background Tokio task.
    ///
    /// # Errors
    /// Returns an error if resolving the bot token or opening the state store fails.
    pub fn start(config: TelegramConfig, api_client: Arc<dyn DaemonClient>) -> Result<Self> {
        let channel = Self::new(config, api_client)?;
        channel.set_status(ChannelStatus::Running);
        let worker = channel.clone();
        let handle = tokio::spawn(async move {
            worker.run_loop().await;
        });
        *channel.task.lock() = Some(handle);
        Ok(channel)
    }

    /// Notify paired users in their private chats. The URI only opens a local chat.
    pub async fn notify_secret_request(&self, chat: protocol::ChatId) {
        self.notify_open_app(chat, Message::SecretRequestNotice)
            .await;
    }

    /// Tell paired users that an MCP server's form waits in the desktop chat. Same
    /// rules as [`Self::notify_secret_request`]: the form itself never leaves the app.
    pub async fn notify_elicitation(&self, chat: protocol::ChatId) {
        self.notify_open_app(chat, Message::ElicitationNotice).await;
    }

    async fn notify_open_app(&self, chat: protocol::ChatId, message: Message<'_>) {
        if self.status() != ChannelStatus::Running {
            return;
        }
        for user in self.pairing().paired_users() {
            let language = self.language(user);
            let notice = message.render(language);
            let locale = if language.code() == "tr" { "tr/" } else { "" };
            let launcher = channel_api::DESKTOP_CHAT_LAUNCHER;
            let link = format!("{launcher}{locale}open/#{chat}");
            let text = format!("{notice}\n{link}");
            if self
                .bot_api()
                .send_message(user, &text, None)
                .await
                .is_err()
            {
                eprintln!("telegram: could not send a secure request notice");
            }
        }
    }

    /// Underlying [`PairingStore`].
    #[must_use]
    pub fn pairing(&self) -> &PairingStore {
        &self.inner.pairing
    }

    /// Underlying [`BotApiClient`].
    #[must_use]
    pub fn bot_api(&self) -> &BotApiClient {
        &self.inner.bot_api
    }

    /// Generate a new one-time 6-digit pairing code valid for 10 minutes ([`crate::PAIR_CODE_TTL`]).
    #[must_use]
    pub fn create_pair_code(&self) -> String {
        self.inner.pairing.create_code()
    }

    /// Generate a new one-time 6-digit pairing code with a custom validity duration.
    #[must_use]
    pub fn create_pair_code_with_ttl(&self, ttl: Duration) -> String {
        self.inner.pairing.create_code_with_ttl(ttl)
    }

    /// Whether the given Telegram `user_id` is paired.
    #[must_use]
    pub fn is_paired(&self, user_id: i64) -> bool {
        self.inner.pairing.is_paired(user_id)
    }

    /// Redact `text` through the channel's [`Redactor`].
    #[must_use]
    pub fn redact(&self, text: &str) -> String {
        self.inner.redactor.redact(text)
    }

    fn redact_value(&self, v: &Value) -> Value {
        match v {
            Value::String(s) => Value::String(self.redact(s)),
            Value::Array(a) => Value::Array(a.iter().map(|x| self.redact_value(x)).collect()),
            Value::Object(o) => Value::Object(
                o.iter()
                    .map(|(k, x)| (self.redact(k), self.redact_value(x)))
                    .collect(),
            ),
            other => other.clone(),
        }
    }

    /// Current polling status, including an ownership conflict that is still retrying.
    #[must_use]
    pub fn status(&self) -> ChannelStatus {
        *self.inner.status.borrow()
    }

    fn set_status(&self, next: ChannelStatus) {
        let current = *self.inner.status.borrow();
        if current != next {
            // `send` drops the value when nobody is subscribed yet. Startup
            // sets Running before the poll task subscribes.
            self.inner.status.send_replace(next);
        }
    }

    /// Signal the background polling loop to stop.
    pub fn stop(&self) {
        self.inner.cancel.cancel();
        let current = *self.inner.status.borrow();
        if current != ChannelStatus::Conflict {
            self.set_status(ChannelStatus::Stopped);
        }
    }

    /// Stop the background polling loop and wait for it to exit.
    pub async fn shutdown(&self) {
        self.stop();
        let handle = self.task.lock().take();
        if let Some(h) = handle {
            let _ = h.await;
        }
    }

    fn inbox_now_ms(&self) -> i64 {
        let now = self.inner.clock_epoch_ms.saturating_add(
            i64::try_from(self.inner.clock_started.elapsed().as_millis()).unwrap_or(i64::MAX),
        );
        #[cfg(test)]
        let now = now.saturating_add(
            self.inner
                .clock_offset_ms
                .load(std::sync::atomic::Ordering::Relaxed),
        );
        now
    }

    #[cfg(test)]
    pub(crate) fn advance_retry_clock(&self, duration: Duration) {
        self.inner.clock_offset_ms.fetch_add(
            i64::try_from(duration.as_millis()).unwrap_or(i64::MAX),
            std::sync::atomic::Ordering::Relaxed,
        );
        self.inner.inbox_wake.notify_one();
        self.inner.priority_wake.notify_one();
    }

    #[cfg(test)]
    pub(crate) fn fail_inbox_writes(&self, enabled: bool) {
        self.inner.inbox.fail_writes(enabled);
    }

    /// Current language of a paired chat (English unless set; see `PairingStore`).
    fn language(&self, telegram_chat_id: i64) -> Language {
        self.inner.pairing.chat_language(telegram_chat_id)
    }

    fn report_error(&self, error: &TelegramError) {
        eprintln!("telegram: {}", self.redact(&error.to_string()));
    }

    /// Take durable ownership of the entire batch before acknowledging any update.
    ///
    /// This is the one place a pasted secret is cut out of a text message: the owner cannot be
    /// offered the "keep it out of the chat" card here, so BEFORE the inbox file is written (and
    /// before `receive` hands anything on) the text becomes its redacted form. Everything after
    /// this point (inbox, daemon, history, logs, retries) only ever sees the redacted text.
    fn handle_updates(&self, updates: &mut [Update]) -> Result<usize> {
        for update in updates.iter_mut() {
            update.cut_secrets();
        }
        self.inner.inbox.enqueue(updates, self.inbox_now_ms())?;
        let saved = if let Some(id) = updates.iter().map(|u| u.update_id).max() {
            self.advance_offset(id)
        } else {
            Ok(())
        };
        // Offset persistence can fail after a successful inbox fsync. Delivery still
        // proceeds from the inbox, and a restart safely deduplicates Telegram replays.
        self.inner.inbox_wake.notify_one();
        self.inner.priority_wake.notify_one();
        saved.map(|()| updates.len())
    }

    /// Polling, ordered delivery, priority Stop, and outbound streaming have separate
    /// futures. A slow Telegram send or inline 429 retry cannot suspend `getUpdates`
    /// or cancellation. All four futures terminate with the channel's token.
    async fn run_loop(&self) {
        tokio::join!(
            biased;
            self.poll_loop(),
            self.inbox_loop(true),
            self.inbox_loop(false),
            self.drain_loop(),
            self.notice_loop(),
        );
    }

    /// Follow the daemon's owner notices (a mission or background run that finished, failed or
    /// needs the owner) and push each to the paired chats.
    async fn notice_loop(&self) {
        let this = self.clone();
        follow_notices(
            Arc::clone(&self.inner.api_client),
            self.inner.cancel.clone(),
            self.inner
                .config
                .poll_backoff
                .max(Duration::from_millis(100)),
            move |notice| {
                let this = this.clone();
                Box::pin(async move { this.push_notice(&notice).await })
            },
        )
        .await;
    }

    fn notice_lang(&self, chat_id: i64) -> NoticeLang {
        if self.language(chat_id) == Language::TR {
            NoticeLang::Tr
        } else {
            NoticeLang::En
        }
    }

    /// Send one owner notice to every paired chat (a private chat has the user's id). A run
    /// this bridge already follows reports itself in its own chat, so it is not repeated.
    ///
    /// Returns whether the notice is handled: it reached every paired chat, or there was nobody
    /// (or no reason) to send it to. `false` when a send failed: the daemon is not told it was
    /// delivered and sends it again, and only the chats that did not get it are tried again.
    pub(crate) async fn push_notice(&self, notice: &OwnerNotice) -> bool {
        let followed = notice
            .run_id
            .as_deref()
            .and_then(|r| uuid::Uuid::parse_str(r).ok())
            .is_some_and(|r| self.inner.runtime.lock().attached_runs.contains(&RunId(r)));
        if followed {
            return true;
        }
        let mut all_sent = true;
        for chat_id in self.inner.pairing.paired_users() {
            // Sent here before (an earlier try failed for another chat): not twice.
            if self.inner.notices.knows(&notice.id, &chat_id.to_string()) {
                continue;
            }
            let lang = self.notice_lang(chat_id);
            let markup = notice
                .can_retry
                .then(|| {
                    InlineKeyboardMarkup::from_rows(vec![vec![InlineButton::new(
                        feedback(lang, Feedback::TryAgainLabel),
                        retry_callback(&notice.id),
                    )]])
                })
                .flatten();
            let text = render(notice, lang, Flavor::Plain);
            match self.send_redacted(chat_id, &text, markup.as_ref()).await {
                // Only a notice the owner was shown can be answered or retried from their chat.
                Ok(_) => self.inner.notices.remember(notice, &chat_id.to_string()),
                Err(e) => {
                    self.report_error(&e);
                    all_sent = false;
                }
            }
        }
        all_sent
    }

    /// `/answer <text>`: answer the questions of the newest notice shown to this user that still
    /// has some. Only the paired user, typing in their own private chat, can (a message that was
    /// forwarded from somewhere else carries someone else's words). Only questions are answered
    /// here; an approval is never decided from a chat.
    async fn handle_answer_command(
        &self,
        chat_id: i64,
        user_id: i64,
        forwarded: bool,
        text: &str,
    ) -> Result<()> {
        if !self.owns_chat(chat_id, user_id) {
            return Ok(());
        }
        let lang = self.notice_lang(chat_id);
        let say = |f: Feedback| {
            let text = feedback(lang, f);
            async move { self.send_redacted(chat_id, &text, None).await.map(|_| ()) }
        };
        if forwarded {
            return say(Feedback::Forwarded).await;
        }
        let owner = user_id.to_string();
        let Some(notice) = self.inner.notices.open_question(&owner) else {
            return say(Feedback::NothingOpen).await;
        };
        let replies = match parse_reply(text, &notice) {
            Ok(r) => r,
            Err(e) => return say(reply_error_feedback(e)).await,
        };
        match self
            .inner
            .api_client
            .answer_notice(&notice.id, &replies)
            .await
        {
            Ok((answered, skipped)) => {
                self.inner.notices.mark_answered(&notice.id, &owner);
                say(Feedback::Answered { answered, skipped }).await
            }
            Err(e) => {
                self.report_error(&e);
                say(Feedback::AnswerFailed).await
            }
        }
    }

    /// A mission command (`/missions`, `/mission`, `/pause`, `/resume`, `/stop <id>`,
    /// `/mission new`, `/help`). Only the paired user, typing in their own private chat, runs one
    /// (a message that was forwarded from somewhere else carries someone else's words).
    ///
    /// Never fails the update: a lost reply must not make the inbox run the command again, which
    /// would start a second mission.
    async fn handle_control(
        &self,
        chat_id: i64,
        user_id: i64,
        forwarded: bool,
        ctl: &Control,
    ) -> Result<()> {
        if !self.owns_chat(chat_id, user_id) {
            return Ok(());
        }
        let Some(owner) = OwnerId::telegram(user_id) else {
            return Ok(());
        };
        let lang = self.notice_lang(chat_id);
        let answer = if forwarded {
            Answer {
                text: say(lang, Flavor::Plain, &Say::Forwarded),
                confirm: None,
            }
        } else {
            let bot = if ctl.is_start() {
                self.resolve_bot_for_chat(chat_id).await.ok()
            } else {
                None
            };
            self.inner
                .control
                .handle(owner, ctl, lang, Flavor::Plain, bot)
                .await
        };
        self.send_control_answer(chat_id, lang, answer).await;
        Ok(())
    }

    async fn send_control_answer(&self, chat_id: i64, lang: NoticeLang, answer: Answer) {
        if answer.text.is_empty() {
            return;
        }
        let markup = answer.confirm.as_deref().and_then(|id| {
            InlineKeyboardMarkup::from_rows(vec![vec![
                InlineButton::new(stop_label(lang), stop_confirm_callback(id)),
                InlineButton::new(keep_label(lang), stop_cancel_callback(id)),
            ]])
        });
        if let Err(e) = self
            .send_redacted(chat_id, &answer.text, markup.as_ref())
            .await
        {
            self.report_error(&e);
        }
    }

    /// A press of "Stop it" or "Keep going" under a stop question: only the paired user, in their
    /// own chat, on a question this bridge asked a moment ago.
    async fn handle_stop_press(
        &self,
        chat_id: i64,
        user_id: i64,
        query_id: &str,
        press: &StopPress,
    ) -> Result<()> {
        let owner = OwnerId::telegram(user_id).filter(|_| self.owns_chat(chat_id, user_id));
        let Some(owner) = owner else {
            self.inner
                .bot_api
                .answer_callback_query(query_id, None)
                .await?;
            return Ok(());
        };
        let lang = self.notice_lang(chat_id);
        let answer = match press {
            StopPress::Confirm(id) => {
                self.inner
                    .control
                    .confirm_stop(owner, id, lang, Flavor::Plain)
                    .await
            }
            StopPress::Cancel(id) => self
                .inner
                .control
                .cancel_stop(owner, id, lang, Flavor::Plain),
        };
        self.inner
            .bot_api
            .answer_callback_query(query_id, None)
            .await?;
        self.send_control_answer(chat_id, lang, answer).await;
        Ok(())
    }

    /// The paired user, in their own private chat (the chat id of a private chat is the user's).
    fn owns_chat(&self, chat_id: i64, user_id: i64) -> bool {
        chat_id == user_id && self.inner.pairing.is_paired(user_id)
    }

    /// The "Try again" button of a notice: only the paired user, on a notice shown to them.
    async fn handle_retry_callback(
        &self,
        chat_id: i64,
        user_id: i64,
        query_id: &str,
        notice_id: &str,
    ) -> Result<()> {
        let lang = self.notice_lang(chat_id);
        let ok = self.owns_chat(chat_id, user_id)
            && self.inner.notices.knows(notice_id, &user_id.to_string())
            && self.inner.api_client.retry_notice(notice_id).await.is_ok();
        let text = feedback(
            lang,
            if ok {
                Feedback::Retried
            } else {
                Feedback::RetryFailed
            },
        );
        self.inner
            .bot_api
            .answer_callback_query(query_id, Some(&self.redact(&text)))
            .await?;
        Ok(())
    }

    async fn poll_loop(&self) {
        let base = self.inner.config.poll_backoff;
        let mut failures = 0u32;
        let mut conflicts = 0u32;
        let mut delay = Duration::ZERO;
        loop {
            tokio::select! {
                biased;
                () = self.inner.cancel.cancelled() => return,
                () = tokio::time::sleep(delay) => {}
            }
            let offset = self.inner.runtime.lock().next_offset;
            let polled = tokio::select! {
                biased;
                () = self.inner.cancel.cancelled() => return,
                result = self.inner.bot_api.get_updates(offset, self.inner.config.poll_timeout_secs) => result,
            };
            let result = match polled {
                Ok(mut updates) => self.handle_updates(&mut updates),
                Err(error) => Err(error),
            };
            match result {
                Ok(count) => {
                    self.set_status(ChannelStatus::Running);
                    failures = 0;
                    conflicts = 0;
                    delay = if count == 0 { base } else { Duration::ZERO };
                }
                Err(TelegramError::Conflict) => {
                    conflicts += 1;
                    if conflicts <= 3 {
                        delay = self.inner.config.conflict_backoff;
                        continue;
                    }
                    let entered = *self.inner.status.borrow() != ChannelStatus::Conflict;
                    self.set_status(ChannelStatus::Conflict);
                    if entered {
                        if let Some(callback) = &self.inner.config.on_conflict {
                            callback();
                        }
                        self.report_error(&TelegramError::Conflict);
                    }
                    delay = conflict_recovery_delay(
                        conflicts.saturating_sub(3),
                        self.inner.config.conflict_recovery_base,
                        self.inner.config.conflict_recovery_max,
                    );
                }
                Err(error) => {
                    self.report_error(&error);
                    failures = failures.saturating_add(1);
                    delay = poll_error_delay(&error, failures, base);
                }
            }
        }
    }

    async fn wait_out_conflict(
        cancel: &CancellationToken,
        status: &mut watch::Receiver<ChannelStatus>,
    ) -> bool {
        loop {
            if cancel.is_cancelled() {
                return false;
            }
            if *status.borrow_and_update() != ChannelStatus::Conflict {
                return true;
            }
            tokio::select! {
                biased;
                () = cancel.cancelled() => return false,
                result = status.changed() => {
                    if result.is_err() {
                        return false;
                    }
                }
            }
        }
    }

    async fn inbox_loop(&self, priority: bool) {
        let wake = if priority {
            &self.inner.priority_wake
        } else {
            &self.inner.inbox_wake
        };
        let mut status = self.inner.status.subscribe();
        loop {
            if !Self::wait_out_conflict(&self.inner.cancel, &mut status).await {
                return;
            }
            let result = tokio::select! {
                biased;
                () = self.inner.cancel.cancelled() => return,
                result = self.process_pending(priority) => result,
            };
            if let Err(error) = result {
                self.report_error(&error);
            }
            let delay = self
                .inner
                .inbox
                .retry_delay(priority, self.inbox_now_ms())
                .unwrap_or(Duration::from_secs(3600))
                .max(self.inner.config.poll_backoff);
            tokio::select! {
                biased;
                () = self.inner.cancel.cancelled() => return,
                () = wake.notified() => {},
                () = tokio::time::sleep(delay) => {},
            }
        }
    }

    async fn process_pending(&self, priority: bool) -> Result<usize> {
        let gate = if priority {
            &self.inner.priority_gate
        } else {
            &self.inner.inbox_gate
        };
        let _guard = gate.lock().await;
        let mut processed = 0;
        let mut first_error = None;
        while processed < MAX_INBOX_PER_PASS {
            let Some(entry) = self.inner.inbox.next(priority, self.inbox_now_ms()) else {
                break;
            };
            if entry.attempts >= MAX_ATTEMPTS && !entry.delivered {
                self.dead_letter(entry.update_id).await?;
                processed += 1;
                continue;
            }
            self.inner
                .inbox
                .begin_attempt(entry.update_id, self.inbox_now_ms())?;
            let delivery = async {
                if entry.delivered && entry.delivery.is_none() {
                    return Ok(());
                }
                match entry.payload.into_incoming() {
                    Some(incoming) => self.handle_incoming(incoming).await,
                    None => Ok(()),
                }
            };
            let result = tokio::select! {
                biased;
                () = self.inner.cancel.cancelled() => return Ok(processed),
                result = delivery => result,
            };
            processed += 1;
            match result {
                Ok(()) => self.inner.inbox.done(entry.update_id)?,
                Err(error) => {
                    let terminal = permanent_delivery_error(&error)
                        || entry.attempts.saturating_add(1) >= MAX_ATTEMPTS;
                    first_error.get_or_insert(error);
                    if terminal {
                        self.dead_letter(entry.update_id).await?;
                    } else {
                        // Preserve delivery order: later normal messages wait behind a
                        // transient failure. The independent /stop worker is never blocked.
                        break;
                    }
                }
            }
        }
        first_error.map_or(Ok(processed), Err)
    }

    async fn dead_letter(&self, id: i64) -> Result<()> {
        if let Some(chat_id) = self.inner.inbox.dead(id)? {
            let notice = Message::CouldNotProcess { id }.render(self.language(chat_id));
            tokio::select! {
                biased;
                () = self.inner.cancel.cancelled() => {},
                result = self.send_redacted(chat_id, &notice, None) => {
                    if let Err(error) = result { self.report_error(&error); }
                }
            }
        }
        Ok(())
    }

    async fn drain_loop(&self) {
        let base = self.inner.config.poll_backoff;
        let mut interval = base;
        let mut status = self.inner.status.subscribe();
        loop {
            if !Self::wait_out_conflict(&self.inner.cancel, &mut status).await {
                return;
            }
            let needs_drain = {
                let rt = self.inner.runtime.lock();
                !rt.active_runs.is_empty() || !rt.queued.is_empty()
            };
            let wait = if needs_drain {
                interval
            } else {
                Duration::from_secs(3600)
            };
            tokio::select! {
                biased;
                () = self.inner.cancel.cancelled() => return,
                () = self.inner.wake.notified() => {},
                () = tokio::time::sleep(wait) => {},
            }
            let result = tokio::select! {
                biased;
                () = self.inner.cancel.cancelled() => return,
                result = self.drain_active_runs() => result,
            };
            interval = match result {
                Ok(0) => (interval * 2).min(MAX_IDLE_DRAIN_INTERVAL),
                Ok(_) => base,
                Err(error) => {
                    self.report_error(&error);
                    poll_error_delay(&error, 1, base)
                }
            };
        }
    }

    /// Only called after the corresponding batch has been fsynced to the inbox.
    fn advance_offset(&self, update_id: i64) -> Result<()> {
        let next = update_id.saturating_add(1);
        let mut rt = self.inner.runtime.lock();
        let merged = rt.next_offset.map_or(next, |current| current.max(next));
        let result = self
            .inner
            .pairing
            .save_offset(&self.inner.offset_key, merged);
        // Even if the pairing file cannot be saved, the inbox already owns delivery.
        // On restart an older offset causes harmless deduplicated replays.
        rt.next_offset = Some(merged);
        result
    }

    /// Poll once, durably record updates, process ready inbox items, then drain a
    /// bounded number of events. Retry delays are honoured across calls and restarts.
    ///
    /// # Errors
    /// Returns an error for an inbox/offset write or Telegram/daemon API failure.
    pub async fn poll_once(&self) -> Result<usize> {
        let (offset, timeout) = {
            let rt = self.inner.runtime.lock();
            (
                rt.next_offset,
                if rt.run_controls.is_empty() {
                    self.inner.config.poll_timeout_secs
                } else {
                    0
                },
            )
        };
        let mut updates = self.inner.bot_api.get_updates(offset, timeout).await?;
        let count = updates.len();
        let mut first_error = self.handle_updates(&mut updates).err();
        for priority in [true, false] {
            if let Err(error) = self.process_pending(priority).await {
                first_error.get_or_insert(error);
            }
        }
        if let Err(error) = self.drain_active_runs().await {
            first_error.get_or_insert(error);
        }
        first_error.map_or(Ok(count), Err)
    }

    /// Durably process one update and drain a bounded number of run events.
    /// Duplicate update IDs do not repeat a daemon side effect.
    ///
    /// # Errors
    /// Returns an error for an inbox/offset write or Telegram/daemon API failure.
    pub async fn handle_update(&self, mut update: Update) -> Result<()> {
        self.handle_updates(std::slice::from_mut(&mut update))?;
        let mut first_error = None;
        for priority in [true, false] {
            if let Err(error) = self.process_pending(priority).await {
                first_error.get_or_insert(error);
            }
        }
        if let Err(error) = self.drain_active_runs().await {
            first_error.get_or_insert(error);
        }
        first_error.map_or(Ok(()), Err)
    }

    /// Show an approval request. Details a tool attaches (a schedule) are shown
    /// in full before approval is offered; if that is impossible, approval is
    /// left to the desktop app. The buttons go on the last message only.
    #[allow(clippy::too_many_lines)] // one card: text, chunks, buttons, bookkeeping
    async fn send_approval(
        &self,
        chat_id: i64,
        is_child: bool,
        a: protocol::event::ApprovalNeeded,
    ) -> Result<()> {
        let tool = &a.tool_name;
        // Read at send time, so a card always follows the chat's current choice.
        let language = self.language(chat_id);
        let heading = Message::ApprovalHeading {
            tool,
            subagent: is_child,
        }
        .render(language);
        // A tool that attaches details (a schedule) must be shown in
        // full before anyone can approve it here; if that is not
        // possible, approval is left to the desktop app.
        // Buttons only for low-risk asks. Anything else (or an event that does not
        // say) is decided in the desktop app, and the card says so.
        // A payment never gets a button here, whatever its label says.
        let money = a
            .details
            .as_ref()
            .and_then(|d| d.get("money_movement"))
            .and_then(serde_json::Value::as_bool)
            == Some(true);
        let low_risk = !money
            && a.details
                .as_ref()
                .and_then(|d| d.get("risk"))
                .and_then(serde_json::Value::as_str)
                == Some("low");
        if !low_risk {
            // A money ask may be decided on the phone approval page (the PIN is asked there),
            // never here: the card carries a link and no button.
            // A link the redactor would cut (a nonce that happens to look like a secret) is
            // useless on the phone: such a card says "decide in the app" instead.
            let link = if money {
                self.inner
                    .api_client
                    .phone_approval_link(a.call_id)
                    .await
                    .ok()
                    .flatten()
                    .filter(|l| self.redact(&l.url) == l.url)
            } else {
                None
            };
            let text = match &link {
                Some(l) => Message::ApprovalPhoneLink { tool, url: &l.url }.render(language),
                None => Message::ApprovalDesktopOnly { tool }.render(language),
            };
            let _ = self.send_redacted(chat_id, &text, None).await;
            return Ok(());
        }
        let (body, offer) = match &a.details {
            None => (format!("{heading}\n{}", a.summary), true),
            // A plain low-risk ask carries only daemon facts: the summary is the card.
            Some(d)
                if ["kind", "egress", "computer_target"]
                    .iter()
                    .all(|k| d.get(k).is_none()) =>
            {
                (
                    format!(
                        "{heading}
{}",
                        a.summary
                    ),
                    true,
                )
            }
            Some(d) => match protocol::approval_text::describe_details(d) {
                Some(full) => {
                    let shown = format!("{heading}\n{full}");
                    // This channel's own redactor must not change what is shown
                    // either: the stored request holds the raw text.
                    if self.redact(&shown) == shown {
                        (shown, true)
                    } else {
                        (
                            Message::ApprovalMasked { tool }
                                .render(language)
                                .into_owned(),
                            false,
                        )
                    }
                }
                None => (
                    Message::ApprovalDetailsUnavailable { tool }
                        .render(language)
                        .into_owned(),
                    false,
                ),
            },
        };
        // Bound one approval to what a person can review in this chat. A
        // longer card stays on the desktop, with no Approve button here.
        let redacted = self.redact(&body);
        let chunks = protocol::approval_text::chunk_text(&redacted, 3500);
        if chunks.len() > 40 {
            let _ = self
                .send_redacted(
                    chat_id,
                    &Message::ApprovalTooLarge { tool }.render(language),
                    None,
                )
                .await;
            return Ok(());
        }
        let markup = if offer {
            {
                let mut pending = self.inner.pending_approvals.lock();
                if pending.len() >= MAX_PENDING_PROMPTS {
                    pending.clear();
                }
                pending.insert(a.call_id, (chat_id, self.inbox_now_ms()));
            }
            if a.details.is_some() {
                let mut once = self.inner.once_only_approvals.lock();
                if once.len() >= MAX_PENDING_PROMPTS {
                    once.clear();
                }
                once.insert(a.call_id);
            }
            let offer_run_control = chunks.len() == 1
                && a.details
                    .as_ref()
                    .is_some_and(protocol::approval_text::control_grant_offered);
            if offer_run_control {
                let mut run = self.inner.run_control_approvals.lock();
                if run.len() >= MAX_PENDING_PROMPTS {
                    run.clear();
                }
                run.insert(a.call_id);
            }
            approval_markup(&a, offer_run_control, language)
        } else {
            None
        };
        // Redact first, then split, so a secret cannot straddle two
        // messages; the buttons go on the last message only.
        // Telegram counts UTF-16 units.
        let last = chunks.len() - 1;
        for (i, chunk) in chunks.iter().enumerate() {
            let m = if i == last { markup.as_ref() } else { None };
            if let Err(e) = self.send_redacted(chat_id, chunk, m).await {
                // Never leave a button that approves something the user did
                // not get to read in full: forget this approval here (it stays
                // answerable from the desktop app) and say so.
                self.inner.pending_approvals.lock().remove(&a.call_id);
                self.inner.once_only_approvals.lock().remove(&a.call_id);
                self.inner.run_control_approvals.lock().remove(&a.call_id);
                eprintln!(
                    "telegram: approval {} for {} not offered here: message {} of {} failed: {e}",
                    a.call_id,
                    a.tool_name,
                    i + 1,
                    chunks.len()
                );
                let _ = self
                    .send_redacted(chat_id, &Message::ApprovalIncomplete.render(language), None)
                    .await;
                return Ok(());
            }
        }
        Ok(())
    }

    async fn send_redacted(
        &self,
        chat_id: i64,
        text: &str,
        reply_markup: Option<&InlineKeyboardMarkup>,
    ) -> Result<i64> {
        let clean = self.redact(text);
        let msg = self
            .inner
            .bot_api
            .send_message(chat_id, &clean, reply_markup)
            .await?;
        Ok(msg.message_id)
    }

    /// Tell the owner, without the value, that a secret was cut out of their message
    /// (`whole`: nothing else was left, so nothing was passed on).
    async fn tell_secret_cut(&self, chat_id: i64, whole: bool) -> Result<()> {
        self.send_redacted(
            chat_id,
            &Message::SecretRemoved { whole }.render(self.language(chat_id)),
            None,
        )
        .await?;
        Ok(())
    }

    pub(crate) async fn handle_incoming(&self, msg: IncomingMessage) -> Result<()> {
        let chat_id = msg.chat.0;
        let user_id = msg.user_id;

        if let IncomingKind::Text(ref text) = msg.kind {
            let trimmed = text.trim();
            if trimmed == "/pair" || trimmed.starts_with("/pair ") || trimmed.starts_with("/pair@")
            {
                return self
                    .handle_pair_command(chat_id, user_id, trimmed, msg.language_code.as_deref())
                    .await;
            }
        }

        // Security gate: only paired Telegram user IDs may interact with the bot.
        if !self.inner.pairing.is_paired(user_id) {
            if self.inner.pairing.should_send_refusal(user_id) {
                // Best effort: a failing refusal (blocked bot, 429) is never fatal.
                match msg.kind {
                    IncomingKind::Text(_)
                    | IncomingKind::Unsupported(_)
                    | IncomingKind::Voice { .. } => {
                        let _ = self
                            .send_redacted(chat_id, UNPAIRED_REFUSAL_TEXT, None)
                            .await;
                    }
                    IncomingKind::Callback { ref query_id, .. } => {
                        let _ = self
                            .inner
                            .bot_api
                            .answer_callback_query(query_id, Some(UNPAIRED_REFUSAL_TEXT))
                            .await;
                    }
                }
            }
            return Ok(());
        }

        let forwarded = msg.forwarded;
        match msg.kind {
            IncomingKind::Text(text) => {
                // `text` is already redacted (see `handle_updates`); only the owner's notice is left.
                if let Some(whole) = msg.secret_cut {
                    self.tell_secret_cut(chat_id, whole).await?;
                    if whole {
                        // Nothing is left to pass on, and a retry must not forward the bare marker.
                        self.inner.inbox.delivered(msg.update_id, None)?;
                        return Ok(());
                    }
                    // Told once: a retry of this update must not tell again.
                    self.inner.inbox.secret_notified(msg.update_id)?;
                }
                if let Some(arg) = answer_arg(&text) {
                    return self
                        .handle_answer_command(chat_id, user_id, forwarded, arg)
                        .await;
                }
                if let Some(ctl) = control_command(&text) {
                    return self.handle_control(chat_id, user_id, forwarded, &ctl).await;
                }
                self.handle_paired_text(chat_id, &text, msg.update_id).await
            }
            IncomingKind::Voice {
                file_id,
                duration_secs,
            } => {
                self.handle_voice(chat_id, &file_id, duration_secs, msg.update_id)
                    .await
            }
            IncomingKind::Unsupported(label) => {
                self.send_redacted(
                    chat_id,
                    &Message::Unsupported { label: &label }.render(self.language(chat_id)),
                    None,
                )
                .await?;
                Ok(())
            }
            IncomingKind::Callback { query_id, data, .. } => {
                if let Some(notice_id) = parse_retry_callback(&data) {
                    return self
                        .handle_retry_callback(chat_id, user_id, &query_id, notice_id)
                        .await;
                }
                if let Some(press) = parse_stop_callback(&data) {
                    return self
                        .handle_stop_press(chat_id, user_id, &query_id, &press)
                        .await;
                }
                self.handle_callback(chat_id, &query_id, &data, msg.update_id)
                    .await
            }
        }
    }

    async fn handle_pair_command(
        &self,
        chat_id: i64,
        user_id: i64,
        raw: &str,
        telegram_language: Option<&str>,
    ) -> Result<()> {
        let code = raw
            .split_once(char::is_whitespace)
            .map_or("", |(_, rest)| rest.trim());
        if code.is_empty() {
            self.send_redacted(
                chat_id,
                &Message::PairUsage.render(self.language(chat_id)),
                None,
            )
            .await?;
            return Ok(());
        }

        // Used only if this pairs a new user; existing chats keep their language.
        let desktop = self
            .inner
            .config
            .desktop_language
            .as_deref()
            .and_then(Language::from_tag);
        let language = Language::for_new_pairing(telegram_language, desktop);
        let reply = match self
            .inner
            .pairing
            .redeem_code_in_chat(user_id, code, chat_id, language)?
        {
            PairAttempt::Paired => Message::Paired,
            PairAttempt::AlreadyPaired => Message::AlreadyPaired,
            PairAttempt::Expired => Message::PairExpired,
            PairAttempt::InvalidCode => Message::PairInvalid,
            // Locked-out guesser: stay silent.
            PairAttempt::RateLimited => return Ok(()),
        };
        // Read after redeeming: a new pairing has just stored its chat's language.
        // A chat that is not paired has none and stays English.
        self.send_redacted(chat_id, &reply.render(self.language(chat_id)), None)
            .await?;
        Ok(())
    }

    /// A paired user's voice note: transcribed on this computer, shown back so a mishearing is
    /// visible, then handled exactly like typed text (approvals still need the buttons).
    async fn handle_voice(
        &self,
        chat_id: i64,
        file_id: &str,
        duration_secs: u32,
        update_id: i64,
    ) -> Result<()> {
        let lang = self.language(chat_id);
        let say = |m: Message<'static>| {
            let text = m.render(lang).into_owned();
            async move { self.send_redacted(chat_id, &text, None).await }
        };
        if duration_secs > MAX_VOICE_SECS {
            say(Message::VoiceTooLong).await?;
            return Ok(());
        }
        let audio = match self.inner.bot_api.download_voice(file_id).await {
            Ok(a) => a,
            Err(e) => {
                self.report_error(&e);
                say(Message::VoiceFailed).await?;
                return Ok(());
            }
        };
        let transcript = match self
            .inner
            .api_client
            .transcribe_voice(audio, "audio/ogg")
            .await
        {
            Ok(Some(t)) => t,
            Ok(None) => {
                say(Message::VoiceUnavailable).await?;
                return Ok(());
            }
            Err(e) => {
                self.report_error(&e);
                say(Message::VoiceFailed).await?;
                return Ok(());
            }
        };
        // The transcript is consumed here: from now on only the redacted text exists, the
        // echo below included (Telegram would otherwise keep a spoken secret as text).
        let (text, cut) = cut_secrets(transcript);
        if text.is_empty() {
            say(Message::VoiceEmpty).await?;
            return Ok(());
        }
        // What was heard, so the owner can correct a mistake before anything happens.
        self.send_redacted(chat_id, &format!("🎤 {text}"), None)
            .await?;
        if let Some(whole) = cut {
            self.tell_secret_cut(chat_id, whole).await?;
            if whole {
                self.inner.inbox.delivered(update_id, None)?;
                return Ok(());
            }
        }
        // A spoken sentence is never a slash command (/stop, /use ...): those must be typed.
        let text = if text.starts_with('/') {
            format!("🎤 {text}")
        } else {
            text
        };
        self.handle_paired_text(chat_id, &text, update_id).await
    }

    async fn handle_paired_text(&self, chat_id: i64, text: &str, update_id: i64) -> Result<()> {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Ok(());
        }
        if trimmed.chars().count() > MAX_INCOMING_CHARS {
            self.send_redacted(
                chat_id,
                &Message::InputTooLong.render(self.language(chat_id)),
                None,
            )
            .await?;
            return Ok(());
        }

        if trimmed == "/bots" || trimmed.starts_with("/bots@") {
            return self.handle_bots_command(chat_id).await;
        }
        if trimmed == "/use" || trimmed.starts_with("/use ") || trimmed.starts_with("/use@") {
            let arg = trimmed
                .split_once(char::is_whitespace)
                .map_or("", |(_, rest)| rest.trim());
            return self.handle_use_command(chat_id, arg).await;
        }
        if bare_command(trimmed, "stop") {
            return self.handle_stop_command(chat_id, update_id).await;
        }
        if bare_command(trimmed, "status") {
            return self.handle_status_command(chat_id).await;
        }
        if trimmed == "/lang" || trimmed.starts_with("/lang ") || trimmed.starts_with("/lang@") {
            let arg = trimmed
                .split_once(char::is_whitespace)
                .map_or("", |(_, rest)| rest.trim());
            return self.handle_lang_command(chat_id, arg).await;
        }

        // A retry after daemon acknowledgement resumes the original delivery. A
        // question arriving in the meantime must not reinterpret the accepted text.
        if self
            .inner
            .inbox
            .get(update_id)
            .is_some_and(|entry| entry.delivery.is_some())
        {
            return self.forward_user_message(chat_id, trimmed, update_id).await;
        }

        // If the chat has a pending `ask_user` question, free text answers it.
        let pending_q = self
            .inner
            .runtime
            .lock()
            .chat_pending_question
            .get(&chat_id)
            .copied();
        if let Some(call_id) = pending_q {
            self.inner
                .api_client
                .answer_question(call_id, trimmed)
                .await?;
            self.inner.inbox.delivered(update_id, None)?;
            let mut rt = self.inner.runtime.lock();
            rt.chat_pending_question.remove(&chat_id);
            rt.pending_questions.remove(&call_id);
            return Ok(());
        }

        self.forward_user_message(chat_id, trimmed, update_id).await
    }

    /// `/lang tr` or `/lang en` stores this chat's language; anything else shows
    /// the current one. The reply uses the new language only after it is saved.
    async fn handle_lang_command(&self, chat_id: i64, arg: &str) -> Result<()> {
        let Some(language) = Language::from_code(arg) else {
            let current = self.language(chat_id);
            let usage = Message::LanguageUsage { current }.render(current);
            self.send_redacted(chat_id, &usage, None).await?;
            return Ok(());
        };
        self.inner.pairing.set_chat_language(chat_id, language)?;
        self.send_redacted(chat_id, &Message::LanguageSet.render(language), None)
            .await?;
        Ok(())
    }

    async fn handle_bots_command(&self, chat_id: i64) -> Result<()> {
        let bots = self.inner.api_client.list_bots().await?;
        if bots.is_empty() {
            self.send_redacted(
                chat_id,
                &Message::NoBots.render(self.language(chat_id)),
                None,
            )
            .await?;
            return Ok(());
        }
        let active = self
            .inner
            .pairing
            .bot_for_chat(chat_id)
            .or(self.inner.config.default_bot_id)
            .or_else(|| bots.first().map(|b| b.id));

        let mut lines = Vec::with_capacity(bots.len() + 1);
        lines.push(
            Message::AvailableBots
                .render(self.language(chat_id))
                .into_owned(),
        );
        for b in &bots {
            let mark = if Some(b.id) == active { "*" } else { "•" };
            lines.push(format!("{mark} {} ({})", b.name, b.id));
        }
        self.send_redacted(chat_id, &lines.join("\n"), None).await?;
        Ok(())
    }

    async fn handle_use_command(&self, chat_id: i64, query: &str) -> Result<()> {
        if query.is_empty() {
            self.send_redacted(
                chat_id,
                &Message::UseUsage.render(self.language(chat_id)),
                None,
            )
            .await?;
            return Ok(());
        }
        let bots = self.inner.api_client.list_bots().await?;
        let needle = query.to_lowercase();
        let found = bots
            .iter()
            .find(|b| b.name.to_lowercase() == needle || b.id.to_string() == needle)
            .or_else(|| {
                bots.iter().find(|b| {
                    b.name.to_lowercase().contains(&needle) || b.id.to_string().starts_with(&needle)
                })
            });

        let Some(bot) = found else {
            self.send_redacted(
                chat_id,
                &Message::BotNotFound { query }.render(self.language(chat_id)),
                None,
            )
            .await?;
            return Ok(());
        };

        self.inner.pairing.set_bot_for_chat(chat_id, bot.id)?;
        self.send_redacted(
            chat_id,
            &Message::BotSwitched {
                name: &bot.name,
                id: &bot.id.to_string(),
            }
            .render(self.language(chat_id)),
            None,
        )
        .await?;
        Ok(())
    }

    async fn handle_stop_command(&self, chat_id: i64, update_id: i64) -> Result<()> {
        let saved_target = self
            .inner
            .inbox
            .get(update_id)
            .filter(|entry| entry.stop_chat_id.is_some())
            .map(|entry| entry.cancel_run);
        let active_run = saved_target.unwrap_or_else(|| {
            self.inner
                .runtime
                .lock()
                .chat_active_run
                .get(&chat_id)
                .copied()
        });
        // Persist the cancellation target before removing it from live state. A failed
        // daemon cancellation can then retry the same run, including after a restart.
        self.inner.inbox.stop(update_id, chat_id, active_run)?;
        {
            let mut rt = self.inner.runtime.lock();
            rt.chat_active_run.remove(&chat_id);
            rt.run_controls.retain(|_, (chat, cancel)| {
                if *chat == chat_id {
                    cancel.cancel();
                    false
                } else {
                    true
                }
            });
            rt.active_runs.retain(|r| r.telegram_chat_id != chat_id);
            rt.queued.remove(&chat_id);
        }

        if let Some(run_id) = active_run {
            self.inner.api_client.cancel_run(run_id).await?;
            self.inner.inbox.delivered(update_id, None)?;
            let run = run_id.to_string();
            let text = Message::RunStoppedId { run: &run }.render(self.language(chat_id));
            self.send_redacted(chat_id, &text, None).await?;
        } else {
            self.inner.inbox.delivered(update_id, None)?;
            self.send_redacted(
                chat_id,
                &Message::NoActiveRun.render(self.language(chat_id)),
                None,
            )
            .await?;
        }
        Ok(())
    }

    async fn handle_status_command(&self, chat_id: i64) -> Result<()> {
        let st = self.inner.api_client.status().await?;
        let active_bot = self
            .inner
            .pairing
            .bot_for_chat(chat_id)
            .or(self.inner.config.default_bot_id);
        let active_run = {
            let rt = self.inner.runtime.lock();
            rt.chat_active_run.get(&chat_id).copied()
        };

        let bot = active_bot.map(|id| id.to_string());
        let run = active_run.map(|id| id.to_string());
        let msg = Message::Status {
            status: &st.status,
            version: &st.version,
            uptime_secs: st.uptime_secs,
            pending: st.pending_approvals,
            bot: bot.as_deref(),
            run: run.as_deref(),
        }
        .render(self.language(chat_id));
        let extra = self
            .inner
            .control
            .status_lines(self.notice_lang(chat_id), Flavor::Plain)
            .await;
        self.send_redacted(chat_id, &format!("{msg}\n{extra}"), None)
            .await?;
        Ok(())
    }

    async fn resolve_bot_for_chat(&self, chat_id: i64) -> Result<BotId> {
        if let Some(bot_id) = self.inner.pairing.bot_for_chat(chat_id) {
            return Ok(bot_id);
        }
        if let Some(bot_id) = self.inner.config.default_bot_id {
            self.inner.pairing.set_bot_for_chat(chat_id, bot_id)?;
            return Ok(bot_id);
        }
        let bots = self.inner.api_client.list_bots().await?;
        let first = bots
            .first()
            .ok_or_else(|| TelegramError::Daemon("no bots configured on the daemon".into()))?;
        self.inner.pairing.set_bot_for_chat(chat_id, first.id)?;
        Ok(first.id)
    }

    async fn resolve_daemon_chat(&self, telegram_chat_id: i64, bot_id: BotId) -> Result<ChatId> {
        if let Some(chat_id) = self.inner.pairing.thread_for(telegram_chat_id, bot_id) {
            return Ok(chat_id);
        }
        let title = format!("telegram:{telegram_chat_id}");
        let created = self
            .inner
            .api_client
            .create_chat(bot_id, Some(&title))
            .await?;
        self.inner
            .pairing
            .set_thread_for(telegram_chat_id, bot_id, created.id)?;
        Ok(created.id)
    }

    async fn deliver_user_message(
        &self,
        telegram_chat_id: i64,
        text: &str,
        update_id: i64,
    ) -> Result<Option<DeliveryReceipt>> {
        if self.inner.inbox.cancelled(update_id, telegram_chat_id)
            && self
                .inner
                .inbox
                .get(update_id)
                .is_none_or(|entry| !entry.delivered)
        {
            // A priority Stop may arrive in the same poll batch as a not-yet-started
            // message. Honour that cancellation instead of starting it afterwards.
            return Ok(None);
        }
        let receipt = if let Some(receipt) = self
            .inner
            .inbox
            .get(update_id)
            .and_then(|entry| entry.delivery)
        {
            receipt
        } else {
            let bot_id = match self.resolve_bot_for_chat(telegram_chat_id).await {
                Ok(id) => id,
                Err(TelegramError::Daemon(message)) if message.contains("no bots configured") => {
                    self.send_redacted(
                        telegram_chat_id,
                        &Message::NoBotsOnDaemon.render(self.language(telegram_chat_id)),
                        None,
                    )
                    .await?;
                    return Ok(None);
                }
                Err(error) => return Err(error),
            };
            let daemon_chat = self.resolve_daemon_chat(telegram_chat_id, bot_id).await?;
            let sent_at_ms = now_ms();
            let outcome = self
                .inner
                .api_client
                .send_message_idempotent(daemon_chat, text, &format!("tg:{update_id}"))
                .await?;
            let receipt = DeliveryReceipt {
                daemon_chat,
                outcome,
                sent_at_ms,
            };
            // Commit the daemon acknowledgement BEFORE subscription or Telegram output.
            // The daemon must honour the key to cover a crash before this local fsync.
            self.inner
                .inbox
                .delivered(update_id, Some(receipt.clone()))?;
            receipt
        };
        Ok(Some(receipt))
    }

    async fn forward_user_message(
        &self,
        telegram_chat_id: i64,
        text: &str,
        update_id: i64,
    ) -> Result<()> {
        let Some(receipt) = self
            .deliver_user_message(telegram_chat_id, text, update_id)
            .await?
        else {
            return Ok(());
        };
        let DeliveryReceipt {
            daemon_chat: daemon_chat_id,
            outcome,
            sent_at_ms,
        } = receipt;

        if self.inner.inbox.cancelled(update_id, telegram_chat_id) {
            if let Some(run_id) = outcome.run_id {
                self.inner.api_client.cancel_run(run_id).await?;
            }
            self.inner.inbox.delivered(update_id, None)?;
            return Ok(());
        }

        match outcome.delivery {
            DeliveryKind::Stopped => {
                {
                    let mut rt = self.inner.runtime.lock();
                    if let Some(rid) = outcome
                        .run_id
                        .or_else(|| rt.chat_active_run.remove(&telegram_chat_id))
                    {
                        rt.chat_active_run.remove(&telegram_chat_id);
                        if let Some((_, cancel)) = rt.run_controls.remove(&rid) {
                            cancel.cancel();
                        }
                        rt.active_runs.retain(|r| r.run_id != rid);
                    }
                    rt.queued.remove(&telegram_chat_id);
                }
                self.send_redacted(
                    telegram_chat_id,
                    &Message::RunStopped.render(self.language(telegram_chat_id)),
                    None,
                )
                .await?;
            }
            DeliveryKind::Queued if outcome.run_id.is_none() => {
                // The daemon starts this turn later as a brand-new run nobody subscribed to;
                // remember it so `attach_queued_runs` can find and follow that run.
                {
                    let mut rt = self.inner.runtime.lock();
                    let entry = rt
                        .queued
                        .entry(telegram_chat_id)
                        .or_insert_with(|| QueuedTurn {
                            daemon_chat: daemon_chat_id,
                            queued_at_ms: sent_at_ms,
                            queued_at: Instant::now(),
                            last_check: None,
                            count: 0,
                        });
                    entry.daemon_chat = daemon_chat_id;
                    entry.count += 1;
                }
                self.inner.inbox.delivered(update_id, None)?;
                self.inner.wake.notify_one();
                self.send_redacted(
                    telegram_chat_id,
                    &Message::Queued.render(self.language(telegram_chat_id)),
                    None,
                )
                .await?;
            }
            _ => {
                if let Some(run_id) = outcome.run_id
                    && self
                        .attach_run(telegram_chat_id, run_id, false, None)
                        .await?
                        == AttachOutcome::Full
                {
                    self.send_redacted(
                        telegram_chat_id,
                        &Message::TooManyRuns.render(self.language(telegram_chat_id)),
                        None,
                    )
                    .await?;
                }
            }
        }
        Ok(())
    }

    /// Subscribe to `run_id` and start streaming it into `telegram_chat_id`.
    ///
    /// Does nothing if the run is already followed (a steered message returns the
    /// already-attached run id) or the run table is full; see [`AttachOutcome`].
    async fn attach_run(
        &self,
        telegram_chat_id: i64,
        run_id: RunId,
        is_child: bool,
        parent_cancel: Option<CancellationToken>,
    ) -> Result<AttachOutcome> {
        let cancel =
            parent_cancel.map_or_else(CancellationToken::new, |parent| parent.child_token());
        {
            let mut rt = self.inner.runtime.lock();
            if rt.attached_runs.contains(&run_id) {
                return Ok(AttachOutcome::AlreadyFollowed);
            }
            if rt.run_controls.len() >= MAX_ACTIVE_RUNS {
                return Ok(AttachOutcome::Full);
            }
            if rt.attached_runs.len() >= MAX_ATTACHED_RUNS {
                rt.attached_runs.clear();
            }
            rt.attached_runs.insert(run_id);
            rt.run_controls
                .insert(run_id, (telegram_chat_id, cancel.clone()));
            if !is_child {
                rt.chat_active_run.insert(telegram_chat_id, run_id);
            }
        }
        let subscribed = tokio::select! {
            biased;
            () = self.inner.cancel.cancelled() => None,
            () = cancel.cancelled() => None,
            result = self.inner.api_client.subscribe_run(run_id) => Some(result),
        };
        let stream = match subscribed {
            Some(Ok(stream)) if !cancel.is_cancelled() => stream,
            result => {
                let mut rt = self.inner.runtime.lock();
                rt.attached_runs.remove(&run_id);
                rt.run_controls.remove(&run_id);
                if rt.chat_active_run.get(&telegram_chat_id) == Some(&run_id) {
                    rt.chat_active_run.remove(&telegram_chat_id);
                }
                return match result {
                    Some(Err(error)) => Err(error),
                    _ => Ok(AttachOutcome::AlreadyFollowed),
                };
            }
        };
        {
            let mut rt = self.inner.runtime.lock();
            if cancel.is_cancelled() {
                return Ok(AttachOutcome::AlreadyFollowed);
            }
            rt.active_runs.push(ActiveRun {
                telegram_chat_id,
                run_id,
                stream: stream.fuse().boxed(),
                editor: ThrottledEditor::new(telegram_chat_id, self.inner.config.edit_interval),
                answer_buf: String::new(),
                tool_names: HashMap::new(),
                finished: false,
                is_child,
                cancel,
            });
        }
        self.inner.wake.notify_one();
        Ok(AttachOutcome::Attached)
    }

    /// Follow runs the daemon started for messages that were queued behind another run.
    async fn attach_queued_runs(&self) -> Result<()> {
        let candidates: Vec<(i64, ChatId, i64, Vec<RunId>)> = {
            let mut rt = self.inner.runtime.lock();
            rt.queued.retain(|_, q| q.queued_at.elapsed() < QUEUED_TTL);
            let busy: HashSet<i64> = rt.chat_active_run.keys().copied().collect();
            let exclude: Vec<RunId> = rt.attached_runs.iter().copied().collect();
            let now = Instant::now();
            rt.queued
                .iter_mut()
                .filter(|(chat, q)| {
                    !busy.contains(chat)
                        && q.last_check
                            .is_none_or(|t| now.duration_since(t) >= QUEUED_CHECK_INTERVAL)
                })
                .map(|(chat, q)| {
                    q.last_check = Some(now);
                    (*chat, q.daemon_chat, q.queued_at_ms, exclude.clone())
                })
                .collect()
        };
        let mut first_err: Option<TelegramError> = None;
        for (tg_chat, daemon_chat, since_ms, exclude) in candidates {
            let found = match self
                .inner
                .api_client
                .find_chat_run(daemon_chat, &exclude, since_ms)
                .await
            {
                Ok(f) => f,
                Err(e) => {
                    first_err.get_or_insert(e);
                    continue;
                }
            };
            let Some(run_id) = found else { continue };
            if !self
                .inner
                .runtime
                .lock()
                .queued
                .get(&tg_chat)
                .is_some_and(|q| q.daemon_chat == daemon_chat && q.queued_at_ms == since_ms)
            {
                continue;
            }
            match self.attach_run(tg_chat, run_id, false, None).await {
                // Run table full: keep the entry and retry on the next pass.
                Ok(AttachOutcome::Full) => {}
                Ok(_) => {
                    let mut rt = self.inner.runtime.lock();
                    if let Some(q) = rt.queued.get_mut(&tg_chat) {
                        q.count = q.count.saturating_sub(1);
                        q.queued_at_ms = now_ms();
                        if q.count == 0 {
                            rt.queued.remove(&tg_chat);
                        }
                    }
                }
                Err(e) => {
                    first_err.get_or_insert(e);
                }
            }
        }
        first_err.map_or(Ok(()), Err)
    }

    #[allow(clippy::too_many_lines)] // approval and question buttons share one entry point
    async fn handle_callback(
        &self,
        chat_id: i64,
        query_id: &str,
        data: &str,
        update_id: i64,
    ) -> Result<()> {
        let language = self.language(chat_id);
        if let Some((call_id, decision, scope)) = parse_approval_callback(data) {
            // Only approvals this bridge issued to *this* chat may be decided from it, and
            // only once: the entry is taken here, before anything else runs, so a second
            // press (or a replayed callback) finds nothing. A card also expires.
            let claimed = self.inner.pending_approvals.lock().remove(&call_id);
            let fresh = claimed.is_some_and(|(chat, issued)| {
                chat == chat_id && self.inbox_now_ms().saturating_sub(issued) < APPROVAL_CARD_TTL_MS
            });
            if !fresh {
                // Someone else's chat must not burn the owner's card.
                if let Some(entry) = claimed.filter(|(chat, _)| *chat != chat_id) {
                    self.inner.pending_approvals.lock().insert(call_id, entry);
                } else {
                    self.inner.once_only_approvals.lock().remove(&call_id);
                    self.inner.run_control_approvals.lock().remove(&call_id);
                }
                self.inner
                    .bot_api
                    .answer_callback_query(
                        query_id,
                        Some(&Message::UnknownOrExpiredRequest.render(language)),
                    )
                    .await?;
                return Ok(());
            }
            let entry = claimed.unwrap_or_default();
            // A card with details is approved once, never as a standing grant.
            let once_only = self.inner.once_only_approvals.lock().contains(&call_id);
            let run_control_ok = scope == crate::daemon_client::ApprovalScope::RunControl
                && self.inner.run_control_approvals.lock().contains(&call_id);
            if once_only
                && decision == ApprovalDecision::Approve
                && scope != crate::daemon_client::ApprovalScope::Once
                && !run_control_ok
            {
                self.inner
                    .bot_api
                    .answer_callback_query(query_id, Some(&Message::OnceOnly.render(language)))
                    .await?;
                // A refused press does not use the card up.
                self.inner.pending_approvals.lock().insert(call_id, entry);
                return Ok(());
            }
            if let Err(e) = self
                .inner
                .api_client
                .decide_approval(call_id, decision, scope, None)
                .await
            {
                // Let the user retry the button.
                self.inner.pending_approvals.lock().insert(call_id, entry);
                return Err(e);
            }
            self.inner.inbox.delivered(update_id, None)?;
            self.inner.once_only_approvals.lock().remove(&call_id);
            self.inner.run_control_approvals.lock().remove(&call_id);
            let ack = match decision {
                ApprovalDecision::Approve => Message::Approved,
                ApprovalDecision::Deny => Message::Denied,
            };
            self.inner
                .bot_api
                .answer_callback_query(query_id, Some(&ack.render(language)))
                .await?;
            return Ok(());
        }

        if let Some((call_id, payload)) = parse_question_callback(data) {
            let answer = {
                let rt = self.inner.runtime.lock();
                // Only questions this bridge asked in *this* chat can be answered from it,
                // and only with one of the offered options.
                rt.pending_questions.get(&call_id).and_then(|pq| {
                    (pq.telegram_chat_id == chat_id)
                        .then(|| {
                            payload
                                .parse::<usize>()
                                .ok()
                                .and_then(|i| pq.options.get(i))
                        })
                        .flatten()
                        .cloned()
                })
            };
            let Some(answer) = answer else {
                self.inner
                    .bot_api
                    .answer_callback_query(
                        query_id,
                        Some(&Message::UnknownOrExpiredRequest.render(language)),
                    )
                    .await?;
                return Ok(());
            };
            self.inner
                .api_client
                .answer_question(call_id, &answer)
                .await?;
            self.inner.inbox.delivered(update_id, None)?;
            {
                let mut rt = self.inner.runtime.lock();
                rt.pending_questions.remove(&call_id);
                if rt.chat_pending_question.get(&chat_id) == Some(&call_id) {
                    rt.chat_pending_question.remove(&chat_id);
                }
            }
            self.inner
                .bot_api
                .answer_callback_query(query_id, Some(&Message::Answered.render(language)))
                .await?;
            return Ok(());
        }

        self.inner
            .bot_api
            .answer_callback_query(query_id, None)
            .await?;
        Ok(())
    }

    /// Drain a bounded pass. No runtime lock is held while awaiting a stream,
    /// Telegram HTTP, retries, final-edit throttles, or daemon subscriptions.
    /// Drain run events once more, for tests that wait for a run to finish.
    #[cfg(test)]
    pub(crate) async fn drain_runs_for_test(&self) -> Result<usize> {
        self.drain_active_runs().await
    }

    /// Runs still being followed (finished runs are dropped after a drain pass).
    #[cfg(test)]
    pub(crate) fn active_runs_for_test(&self) -> usize {
        self.inner.runtime.lock().active_runs.len()
    }

    /// The book of notices shown to users (tests plant one for a user nobody pushed it to).
    #[cfg(test)]
    pub(crate) fn inner_notices_for_test(&self) -> &NoticeBook {
        &self.inner.notices
    }

    /// Follow `run_id` in `chat_id` the way a message sent from that chat would.
    #[cfg(test)]
    pub(crate) async fn attach_run_for_test(&self, chat_id: i64, run_id: RunId) {
        self.attach_run(chat_id, run_id, false, None).await.unwrap();
    }

    async fn drain_active_runs(&self) -> Result<usize> {
        let _guard = self.inner.drain_gate.lock().await;
        let runs = std::mem::take(&mut self.inner.runtime.lock().active_runs);
        let mut lease = ActiveRunsLease {
            inner: &self.inner,
            runs,
        };
        let mut first_error = None;
        let mut events = 0;
        let mut spawned = Vec::new();
        let deadline = Instant::now() + self.inner.config.drain_budget;
        let mut visited = 0;
        for run in &mut lease.runs {
            if events >= MAX_DRAIN_EVENTS || Instant::now() >= deadline {
                break;
            }
            visited += 1;
            if run.finished || run.cancel.is_cancelled() {
                continue;
            }
            let cancel = run.cancel.clone();
            let result = tokio::select! {
                biased;
                () = self.inner.cancel.cancelled() => break,
                () = cancel.cancelled() => continue,
                result = self.drain_one_run(run, &mut spawned, &mut events, deadline) => result,
            };
            if let Err(error) = result {
                first_error.get_or_insert(error);
            }
        }
        // Fairness between runs when one pass hits its global event/time budget.
        if !lease.runs.is_empty() {
            let rotation = visited % lease.runs.len();
            lease.runs.rotate_left(rotation);
        }
        for (chat_id, child, parent_cancel) in spawned {
            if !parent_cancel.is_cancelled()
                && let Err(error) = self
                    .attach_run(chat_id, child, true, Some(parent_cancel))
                    .await
            {
                first_error.get_or_insert(error);
            }
        }
        drop(lease);
        if let Err(error) = self.attach_queued_runs().await {
            first_error.get_or_insert(error);
        }
        first_error.map_or(Ok(events), Err)
    }

    async fn drain_one_run(
        &self,
        run: &mut ActiveRun,
        spawned: &mut Vec<(i64, RunId, CancellationToken)>,
        events: &mut usize,
        deadline: Instant,
    ) -> Result<()> {
        let mut per_run = 0;
        while per_run < MAX_EVENTS_PER_RUN
            && *events < MAX_DRAIN_EVENTS
            && Instant::now() < deadline
        {
            let Some(next_env) = run.stream.next().now_or_never() else {
                run.editor.flush_if_due(&self.inner.bot_api).await?;
                return Ok(());
            };
            let Some(env) = next_env else {
                return self.finish_dropped_run(run).await;
            };
            per_run += 1;
            *events += 1;
            self.process_run_event(run, env.event, spawned).await?;
            if run.finished {
                break;
            }
        }
        Ok(())
    }

    /// A run stream that ended without `RunFinished`: mark it finished, flush the full
    /// answer (including the last word held back while streaming) and warn the user.
    async fn finish_dropped_run(&self, run: &mut ActiveRun) -> Result<()> {
        run.finished = true;
        if run.is_child {
            return Ok(());
        }
        let chat_id = run.telegram_chat_id;
        if !run.answer_buf.is_empty() {
            let clean = self.redact(&run.answer_buf);
            run.editor.push(&self.inner.bot_api, &clean).await?;
            run.editor.flush_final(&self.inner.bot_api).await?;
        }
        self.send_redacted(
            chat_id,
            &Message::StreamLost.render(self.language(chat_id)),
            None,
        )
        .await?;
        Ok(())
    }

    /// Deliver the end of a run. The run is marked finished first: the stream has ended, so
    /// even if delivering the final text fails (blocked bot, 429) it must still be cleaned up.
    async fn finish_run(&self, run: &mut ActiveRun, error: Option<String>) -> Result<()> {
        run.finished = true;
        let chat_id = run.telegram_chat_id;
        if run.is_child {
            if let Some(err) = error {
                let text = Message::SubagentFailed { error: &err }.render(self.language(chat_id));
                self.send_redacted(chat_id, &text, None).await?;
            }
            return Ok(());
        }
        let clean = self.redact(&run.answer_buf);
        run.editor.push(&self.inner.bot_api, &clean).await?;
        run.editor.flush_final(&self.inner.bot_api).await?;
        if let Some(err) = error {
            let text = Message::RunFailed { error: &err }.render(self.language(chat_id));
            self.send_redacted(chat_id, &text, None).await?;
        } else if run.editor.message_id().is_none() {
            let text = Message::RunFinished.render(self.language(chat_id));
            self.send_redacted(chat_id, &text, None).await?;
        }
        Ok(())
    }

    async fn process_run_event(
        &self,
        run: &mut ActiveRun,
        event: Event,
        spawned: &mut Vec<(i64, RunId, CancellationToken)>,
    ) -> Result<()> {
        let chat_id = run.telegram_chat_id;
        match event {
            Event::MessageDelta(d) if !run.is_child => {
                run.answer_buf.push_str(&d.text);
                // Only the redaction-safe part is shown while streaming; the complete text is
                // pushed when the run finishes (see `safe_stream_prefix`).
                let clean = self.redact(safe_stream_prefix(&run.answer_buf));
                run.editor.push(&self.inner.bot_api, &clean).await?;
            }
            Event::ToolCallRequested(t) if !run.is_child => {
                run.tool_names.insert(t.call_id, t.tool_name.clone());
                // Redact BEFORE truncating, so a secret cut in half cannot slip through.
                let args = compact_json(&self.redact_value(&t.input), 160);
                let line = if args.is_empty() {
                    format!("🔧 {}", t.tool_name)
                } else {
                    format!("🔧 {} {args}", t.tool_name)
                };
                self.send_redacted(chat_id, &line, None).await?;
            }
            Event::ToolCallCompleted(t) if !run.is_child => {
                let name = run
                    .tool_names
                    .get(&t.call_id)
                    .map_or("tool", String::as_str);
                if let Some(err) = &t.error {
                    let line = format!("❌ {name}: {}", compact_one_line(&self.redact(err), 200));
                    self.send_redacted(chat_id, &line, None).await?;
                } else if let Some(preview) = &t.output_preview {
                    let line = format!(
                        "✅ {name}: {}",
                        compact_one_line(&self.redact(preview), 200)
                    );
                    self.send_redacted(chat_id, &line, None).await?;
                }
            }
            Event::ApprovalNeeded(a) => self.send_approval(chat_id, run.is_child, a).await?,
            Event::QuestionAsked(q) => {
                let rows: Vec<Vec<InlineButton>> = q
                    .options
                    .iter()
                    .enumerate()
                    .map(|(idx, opt)| {
                        vec![InlineButton::new(
                            self.redact(opt),
                            format_question_callback(q.call_id, idx),
                        )]
                    })
                    .collect();
                let markup = InlineKeyboardMarkup::from_rows(rows);
                {
                    let mut rt = self.inner.runtime.lock();
                    if rt.pending_questions.len() >= MAX_PENDING_PROMPTS {
                        rt.pending_questions.clear();
                        rt.chat_pending_question.clear();
                    }
                    rt.chat_pending_question.insert(chat_id, q.call_id);
                    rt.pending_questions.insert(
                        q.call_id,
                        PendingQuestion {
                            telegram_chat_id: chat_id,
                            options: q.options,
                        },
                    );
                }
                let text = format!("❓ {}", q.question);
                self.send_redacted(chat_id, &text, markup.as_ref()).await?;
            }
            Event::Error(e) => {
                let text = Message::RunError {
                    message: &e.message,
                }
                .render(self.language(chat_id));
                self.send_redacted(chat_id, &text, None).await?;
            }
            Event::SubagentStarted(s) => {
                spawned.push((chat_id, s.run_id, run.cancel.clone()));
            }
            Event::RunFinished(f) => self.finish_run(run, f.error).await?,
            _ => {}
        }
        Ok(())
    }
}

impl TelegramChannel {
    /// Poll Telegram updates, retaining them in the durable inbox.
    ///
    /// # Errors
    /// Telegram transport or inbox persistence failed.
    pub async fn receive(&self) -> Result<BoxStream<'static, IncomingMessage>> {
        let offset = {
            let rt = self.inner.runtime.lock();
            rt.next_offset
        };
        let mut updates = self
            .inner
            .bot_api
            .get_updates(offset, self.inner.config.poll_timeout_secs)
            .await?;
        // The raw Channel API has no consumer acknowledgement. Retain these
        // records in the inbox so the bridge can recover them after a restart.
        // The texts are redacted by now: the consumer never sees a pasted secret.
        self.handle_updates(&mut updates)?;
        let items: Vec<_> = updates
            .into_iter()
            .filter_map(Update::into_incoming)
            .collect();
        Ok(Box::pin(stream::iter(items)))
    }

    /// Send using Telegram numeric identifiers.
    ///
    /// # Errors
    /// Telegram transport failed.
    pub async fn send(&self, to: ChatRef, msg: OutgoingMessage) -> Result<i64> {
        let clean = self.redact(&msg.text);
        let markup = InlineKeyboardMarkup::from_rows(msg.buttons);
        if let Some(message_id) = msg.edit_message_id {
            let edited = self
                .inner
                .bot_api
                .edit_message_text(to.0, message_id, &clean, markup.as_ref())
                .await?;
            Ok(edited.message_id)
        } else {
            let sent = self
                .inner
                .bot_api
                .send_message(to.0, &clean, markup.as_ref())
                .await?;
            Ok(sent.message_id)
        }
    }
}

#[async_trait]
impl Channel for TelegramChannel {
    async fn receive(
        &self,
    ) -> channel_api::Result<BoxStream<'static, channel_api::IncomingMessage>> {
        let incoming = TelegramChannel::receive(self)
            .await
            .map_err(channel_api::ChannelError::from)?;
        Ok(Box::pin(incoming.map(channel_api::IncomingMessage::from)))
    }

    async fn send(
        &self,
        to: channel_api::ChatRef,
        msg: channel_api::OutgoingMessage,
    ) -> channel_api::Result<String> {
        let chat = parse_channel_id(&to.0)?;
        let edit_message_id = msg
            .edit_message_id
            .as_deref()
            .map(parse_channel_id)
            .transpose()?;
        TelegramChannel::send(
            self,
            ChatRef(chat),
            OutgoingMessage {
                text: msg.text,
                buttons: msg.buttons,
                edit_message_id,
            },
        )
        .await
        .map(|id| id.to_string())
        .map_err(Into::into)
    }

    async fn answer_callback(&self, query_id: &str, text: Option<&str>) -> channel_api::Result<()> {
        let clean = text.map(|text| self.redact(text));
        self.inner
            .bot_api
            .answer_callback_query(query_id, clean.as_deref())
            .await
            .map(|_| ())
            .map_err(Into::into)
    }

    fn capabilities(&self) -> ChannelCaps {
        ChannelCaps::telegram_v0()
    }
}

fn parse_channel_id(id: &str) -> channel_api::Result<i64> {
    id.parse().map_err(|_| {
        channel_api::ChannelError::InvalidInput("invalid Telegram numeric identifier".into())
    })
}
