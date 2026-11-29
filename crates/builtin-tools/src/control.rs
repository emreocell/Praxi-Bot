//! The desktop control gate: a hook the desktop and (visible) browser tools
//! call **before every mutating action** (click, type, key, scroll, drag,
//! set value, launch).
//!
//! The tools run inside the daemon process while the on-screen overlay lives
//! in the desktop app, so the daemon implements [`DesktopControlGate`]: it
//! asks the app to highlight the target first and refuses the action while the
//! human has the wheel.  Without a gate (CLI only) nothing changes.

use async_trait::async_trait;
use protocol::event::ControlRect;

/// One upcoming mutating action.
#[derive(Debug, Clone, PartialEq)]
pub struct ControlRequest {
    /// Run the tool call belongs to (as given in the `ToolContext`).
    pub run_id: String,
    /// Target of the action in global physical screen pixels, when known.
    pub rect: Option<ControlRect>,
    /// Short description of the target for the overlay label.
    pub label: String,
    /// `click`, `type`, `key`, `scroll`, `drag`, `set_value`, `launch`, ...
    pub action: String,
}

/// Decides whether a desktop action may go ahead.
#[async_trait]
pub trait DesktopControlGate: Send + Sync {
    /// Same security barrier without a local overlay highlight.
    async fn admit_background_action(&self, req: &ControlRequest) -> Result<ActionPermit, String> {
        self.admit_action(req).await
    }
    fn observation_epoch(&self) -> u64 {
        0
    }
    /// True while a bot run that used the computer is still active; keeps the
    /// managed browser from idle-closing between that run's steps.
    fn computer_in_use(&self) -> bool {
        false
    }
    /// Bot-specific activity, used to avoid pinning every idle profile for another bot's work.
    fn computer_in_use_for_bot(&self, _bot_id: &str) -> bool {
        self.computer_in_use()
    }
    /// Per-run desktop backend resolved for `run_id`, overriding the static
    /// backend passed to `desktop::tools` when present.
    fn desktop_for_run(
        &self,
        _run_id: &str,
    ) -> Option<std::sync::Arc<dyn desktop_api::DesktopBackend>> {
        None
    }
    /// Whether this run is allowed a browser on this daemon. Dynamic routing
    /// gates override this and reject unknown runs as well.
    fn browser_available_for_run(&self, _run_id: &str) -> bool {
        true
    }
    /// The browser of a paired server that is this run's computer
    /// (`[runtime].computer = "server:<key>"`). With `Some`, every browser tool
    /// of the run drives THAT browser and never this daemon's own; a run whose
    /// computer is a server never falls back to the local browser.
    fn remote_browser_for_run(
        &self,
        _run_id: &str,
    ) -> Option<std::sync::Arc<dyn crate::BrowserDriver>> {
        None
    }

    /// Per-run browser headless override (`Some(false)` for headed on Xvfb,
    /// `Some(true)` for headless). `None` keeps `BrowserSettings::headless`.
    fn browser_headless_for_run(&self, _run_id: &str) -> Option<bool> {
        None
    }
    /// While the human drives, observation tools (snapshots, screenshots, OCR,
    /// tab and window listings) are refused too: the model must not read what
    /// the user types. `Some(message)` is returned to the model.
    fn observation_refused(&self) -> Option<String> {
        None
    }
    /// While a pause, a human takeover or a local override is in force:
    /// `Some(message)`. A permit cached by a running script is re-checked
    /// against this on every use; it never outlives the latch.
    fn latch_refusal(&self) -> Option<String> {
        None
    }
    /// Lifetime admission: held through action, settling and observation, including failures.
    async fn admit_action(&self, req: &ControlRequest) -> Result<ActionPermit, String> {
        self.before_action(req).await?;
        Ok(ActionPermit::default())
    }

    /// Called before the action runs; may wait (the overlay highlight).
    ///
    /// # Errors
    /// A message for the model explaining why the action was refused.
    async fn before_action(&self, req: &ControlRequest) -> Result<(), String>;
}

/// Completion is reference counted so dispatched OS/CDP work retains admission
/// even if its awaiting tool future is canceled.
#[derive(Clone, Default)]
pub struct ActionPermit {
    inner: std::sync::Arc<PermitInner>,
    /// Shared by every clone of this permit (a script's later calls inherit
    /// it): cleared when a fresh observation was really made.
    reobserve: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// The observation epoch this admission (or its last re-validation) saw.
    epoch: std::sync::Arc<std::sync::atomic::AtomicU64>,
    /// Asked at the moment of dispatch (`protect`) with the epoch this permit
    /// was last validated against: `Some(message)` when a pause, a takeover or
    /// a local override began since, or the control state changed.
    validator: Option<PermitValidator>,
}

/// See [`ActionPermit::with_validator`].
pub type PermitValidator = std::sync::Arc<dyn Fn(u64) -> Option<String> + Send + Sync>;

/// What a tool that acted (or re-observed instead of acting) returns when
/// control changed while it ran: its screen content is withheld.
pub const OBSERVATION_WITHHELD: &str = "Control changed while this call ran (the user took control or the control state changed), so what it saw is withheld; the action may or may not have been performed. Do not retry it; wait until the user gives control back, then observe again.";

/// Returned to the model when an observation straddled a change of control.
pub const OBSERVATION_DISCARDED: &str = "This observation was discarded: the user took control (or the control state changed) while it was being taken, so you must not see it. Do not retry it; wait until they give control back.";
#[derive(Default)]
struct PermitInner {
    completion: std::sync::Mutex<Option<Box<dyn FnOnce() + Send + Sync>>>,
}
impl ActionPermit {
    #[must_use]
    pub fn new(reobserve: bool, completion: impl FnOnce() + Send + Sync + 'static) -> Self {
        Self {
            validator: None,
            epoch: std::sync::Arc::default(),
            reobserve: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(reobserve)),
            inner: std::sync::Arc::new(PermitInner {
                completion: std::sync::Mutex::new(Some(Box::new(completion))),
            }),
        }
    }
    #[must_use]
    pub fn needs_observation(&self) -> bool {
        self.reobserve.load(std::sync::atomic::Ordering::SeqCst)
    }
    /// A fresh observation was made for this admission: later actions under
    /// the same permit (the rest of a script) are ordinary again.
    pub fn observed(&self) {
        self.reobserve
            .store(false, std::sync::atomic::Ordering::SeqCst);
    }
    /// Attach the check `protect` runs right before it dispatches.
    #[must_use]
    pub fn with_validator(mut self, validator: Option<PermitValidator>) -> Self {
        self.validator = validator;
        self
    }
    /// The dispatch-time check, for wrappers that re-create the permit.
    #[must_use]
    pub fn validator(&self) -> Option<PermitValidator> {
        self.validator.clone()
    }
    /// The observation epoch this permit was last validated against.
    #[must_use]
    pub fn epoch(&self) -> u64 {
        self.epoch.load(std::sync::atomic::Ordering::SeqCst)
    }
    /// Record the epoch this permit was validated against.
    pub fn set_epoch(&self, epoch: u64) {
        self.epoch.store(epoch, std::sync::atomic::Ordering::SeqCst);
    }
    /// The world changed since this permit was admitted: the next action must
    /// start from a fresh observation.
    pub fn require_observation(&self) {
        self.reobserve
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }
    /// Once dispatched, actual backend completion owns a clone of this permit.
    /// # Errors
    /// Returns a fixed error if the backend task panics or the runtime shuts down.
    pub async fn protect<F>(&self, future: F) -> Result<F::Output, String>
    where
        F: std::future::Future + Send + 'static,
        F::Output: Send + 'static,
    {
        // The last look before anything reaches the backend: a pause, a human
        // takeover or a local override that began after admission refuses the
        // dispatch (nothing is half-applied: this runs before the work starts).
        if let Some(validator) = &self.validator
            && let Some(message) = validator(self.epoch())
        {
            return Err(message);
        }
        let hold = std::sync::Arc::clone(&self.inner);
        // The hand-over passes of the calling tool go with the work: a call cancelled while
        // the backend still acts must not let a hold for the owner start meanwhile.
        let passes = held_passes();
        tokio::spawn(async move {
            let _passes = passes;
            let _hold = hold;
            future.await
        })
        .await
        .map_err(|_| "computer action worker failed".into())
    }
}
impl Drop for PermitInner {
    fn drop(&mut self) {
        if let Some(f) = self.completion.get_mut().expect("permit poisoned").take() {
            f();
        }
    }
}

// The hand-over passes ([`crate::handover::GatePass`]) of the tool call running on this task.
// [`ActionPermit::protect`] moves a clone of them into the backend work it spawns, so that work
// keeps the browser (screen) from being held for the owner until it ends, even when the call
// that dispatched it is cancelled.
tokio::task_local! { static ACTION_PASSES: Vec<crate::handover::GatePass>; }

/// Run `call` with `pass` (when there is one) added to the passes every backend work it
/// dispatches through [`ActionPermit::protect`] takes along.
pub(crate) async fn with_pass<F: std::future::Future>(
    pass: Option<crate::handover::GatePass>,
    call: F,
) -> F::Output {
    let mut passes = held_passes();
    passes.extend(pass);
    ACTION_PASSES.scope(passes, call).await
}

fn held_passes() -> Vec<crate::handover::GatePass> {
    ACTION_PASSES.try_with(Clone::clone).unwrap_or_default()
}

/// The admission of one script run, taken lazily by its first computer call.
pub(crate) type ScriptAction = std::sync::Arc<tokio::sync::OnceCell<ActionPermit>>;

// A script that uses the computer is one admitted action: the first computer
// tool call admits, later ones inherit the permit, so takeover drains the
// running script rather than deadlocking its next call. A script that never
// touches the computer is never admitted (and takes no computer slot).
tokio::task_local! { static SCRIPT_ACTION: ScriptAction; }

/// Admit with `admit`, or inherit the enclosing script's admission (taking it
/// with `admit` the first time).
///
/// A cached permit is never trusted blindly: on every reuse it is re-validated
/// against the gate, an O(1) read of the hub's shared state. While a pause, a
/// human takeover or a local override is in force the reuse fails closed with
/// the gate's message (it must not wait: the held permit would block the
/// takeover's drain); if the observation epoch moved since the permit was last
/// validated, the next action is made to start from a fresh observation.
pub(crate) async fn admit_or_inherit<F, Fut>(
    gate: &dyn DesktopControlGate,
    admit: F,
) -> Result<ActionPermit, String>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<ActionPermit, String>>,
{
    let Ok(cell) = SCRIPT_ACTION.try_with(Clone::clone) else {
        return admit().await;
    };
    if let Some(permit) = cell.get() {
        if let Some(message) = gate.latch_refusal() {
            return Err(message);
        }
        let now = gate.observation_epoch();
        if permit.epoch() != now {
            permit.require_observation();
            permit.set_epoch(now);
        }
        return Ok(permit.clone());
    }
    // Read before admitting: an epoch change during the admission only makes
    // the permit re-observe once more (the safe direction).
    let epoch = gate.observation_epoch();
    cell.get_or_try_init(|| async {
        let permit = admit().await?;
        permit.set_epoch(epoch);
        Ok(permit)
    })
    .await
    .cloned()
}
pub(crate) async fn scope_action<F: std::future::Future>(
    action: ScriptAction,
    future: F,
) -> F::Output {
    SCRIPT_ACTION.scope(action, future).await
}
