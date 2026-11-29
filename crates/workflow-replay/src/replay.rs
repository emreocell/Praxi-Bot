//! Deterministic replay: no model, every step permission-gated, locator and
//! fingerprint verified before each action, hand over to the agent on any
//! deviation.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use builtin_tools::{
    ActionPermit, BrowserDriver, ControlRequest, DesktopControlGate, GatePass, GateRequest,
    ToolGate, Wait, raw_command_for,
};
use desktop_api::snapshot::AppSpec;
use desktop_api::{Action, ClickMethod, DesktopBackend, Snapshot, Target};
use protocol::event::{WorkflowDrift, WorkflowStepCompleted, WorkflowStepStarted};
use protocol::{Event, RunId};
use serde::Serialize;
use serde_json::{Value, json};
use tool_registry::{
    ContentClass, ContentPart, Effect, PaymentApproval, PermissionCategory, ToolContext, ToolError,
    ToolRegistry,
};

use crate::error::{ReplayError, WorkflowError};
use crate::format::{
    BrowserAction, BrowserActionKind, DesktopAction, DesktopActionKind, Step, SuccessCheck,
    WaitFor, Workflow,
};
use crate::locator::{
    Drift, Found, Strategy, glob_match, parse_browser_snapshot, resolve_browser, resolve_desktop,
};
use crate::template::{self, Vars};

/// Maximum nesting of workflows started from other workflows.
pub const MAX_WORKFLOW_DEPTH: usize = 4;

/// What a step the replayer sends itself (not through a registered tool, which takes its own
/// pass) reads or drives.
#[derive(Debug, Clone, Copy)]
enum Access {
    /// The bot's browser.
    Browser,
    /// This computer's screen.
    Desktop,
}

/// A hand-over pass held for one direct access ([`Replayer::enter`]); shared with the backend
/// work [`ActionPermit::protect`] spawns, so it lives as long as that work does.
type Pass = Option<Arc<GatePass>>;

tokio::task_local! {
    /// Names of the workflows currently being replayed on this task chain.
    static WORKFLOW_STACK: Vec<String>;
    static SOURCE_TAINTED: bool;
}

/// Classification for a workflow step that is not a registered tool (native
/// browser and desktop actions). The same table as [`builtin_tools::classify`],
/// so a desktop launch is egress here too. Unknown names stay undeclared,
/// which the loop treats as private and untrusted.
fn content_for_unnamed(name: &str) -> ContentClass {
    builtin_tools::classify(name).unwrap_or_else(ContentClass::unspecified)
}

/// Workflows currently being replayed (outermost first) on this task.
pub(crate) fn active_workflows() -> Vec<String> {
    WORKFLOW_STACK.try_with(Clone::clone).unwrap_or_default()
}

/// Whether the active replay inherited untrusted/private source content.
/// Agent permission gates must inherit this into their own run taint state.
#[must_use]
pub fn source_tainted() -> bool {
    SOURCE_TAINTED.try_with(|v| *v).unwrap_or(false)
}

/// Receives replay events.
pub type EventSink = Arc<dyn Fn(Event) + Send + Sync>;

/// The things a replay acts on.
#[derive(Clone)]
pub struct Handles {
    /// Desktop backend (needed by desktop steps).
    pub desktop: Option<Arc<dyn DesktopBackend>>,
    /// Browser driver (needed by browser steps).
    pub browser: Option<Arc<dyn BrowserDriver>>,
    /// Registry for `tool` and `shell` steps.
    pub tools: ToolRegistry,
}

/// A control gate that allows everything (tests, headless runs with no human
/// at the wheel). Must be chosen explicitly: a missing gate refuses.
pub struct AllowAllControl;

#[async_trait::async_trait]
impl DesktopControlGate for AllowAllControl {
    async fn before_action(&self, _req: &ControlRequest) -> Result<(), String> {
        Ok(())
    }
}

/// Replay settings.
#[derive(Clone)]
pub struct ReplayOptions {
    /// Run the replay belongs to (given to the gate; events carry it when it parses).
    pub run_id: String,
    /// Event receiver.
    pub events: Option<EventSink>,
    /// Treat a changed fingerprint on any strategy as drift.
    pub strict_fingerprint: bool,
    /// How long an element may take to appear before it counts as drift.
    pub resolve_timeout: Duration,
    /// Poll interval while waiting.
    pub poll_interval: Duration,
    /// Upper bound for one step.
    pub step_timeout: Duration,
    /// Pause after launching an application.
    pub launch_settle: Duration,
    /// Pause after a desktop / browser action.
    pub action_settle: Duration,
    /// Bot that started the replay, forwarded to tool steps.
    pub bot_id: Option<String>,
    /// Desktop control gate, asked before every native / browser mutation
    /// (the user may have taken the wheel). `None` fails closed: acting steps
    /// are refused. Use [`AllowAllControl`] only where no human is at the wheel.
    pub control: Option<Arc<dyn DesktopControlGate>>,
    /// Owner-stored fill secrets a recorded secret step may type. `None`
    /// refuses such a step with a clear error.
    pub fill_secrets: Option<Arc<secret_store::FillSecrets>>,
}

impl Default for ReplayOptions {
    fn default() -> Self {
        Self {
            run_id: String::new(),
            events: None,
            strict_fingerprint: false,
            resolve_timeout: Duration::from_secs(3),
            poll_interval: Duration::from_millis(250),
            step_timeout: Duration::from_secs(60),
            launch_settle: Duration::from_millis(1500),
            action_settle: Duration::from_millis(300),
            bot_id: None,
            control: None,
            fill_secrets: None,
        }
    }
}

impl ReplayOptions {
    /// No pauses or retries (tests with fake backends).
    #[must_use]
    pub fn instant() -> Self {
        Self {
            resolve_timeout: Duration::ZERO,
            poll_interval: Duration::from_millis(1),
            launch_settle: Duration::ZERO,
            action_settle: Duration::ZERO,
            control: Some(Arc::new(AllowAllControl)),
            ..Self::default()
        }
    }
}

/// Why control goes back to the agent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum HandoverReason {
    /// The screen no longer matches the recording.
    Drift {
        /// What differed.
        detail: String,
    },
    /// More than one element matched.
    Ambiguous {
        /// What matched.
        detail: String,
    },
    /// The action itself failed.
    StepFailed {
        /// Error text.
        detail: String,
    },
    /// The permission gate refused the step (the user said no, or policy did).
    /// Do not retry it without asking.
    PermissionDenied {
        /// Denial text.
        detail: String,
    },
    /// An explicit `agent` step: the sub-task is for the model.
    AgentStep {
        /// Rendered instruction.
        instruction: String,
    },
    /// All steps ran but the success check failed.
    SuccessCheckFailed {
        /// What was expected.
        detail: String,
    },
    /// The step needs a backend that was not provided.
    MissingBackend {
        /// Which one.
        detail: String,
    },
}

impl HandoverReason {
    /// Short stable name.
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Drift { .. } => "drift",
            Self::Ambiguous { .. } => "ambiguous",
            Self::StepFailed { .. } => "step_failed",
            Self::PermissionDenied { .. } => "permission_denied",
            Self::AgentStep { .. } => "agent_step",
            Self::SuccessCheckFailed { .. } => "success_check_failed",
            Self::MissingBackend { .. } => "missing_backend",
        }
    }

    /// Human text.
    #[must_use]
    pub fn detail(&self) -> &str {
        match self {
            Self::Drift { detail }
            | Self::Ambiguous { detail }
            | Self::StepFailed { detail }
            | Self::PermissionDenied { detail }
            | Self::SuccessCheckFailed { detail }
            | Self::MissingBackend { detail } => detail,
            Self::AgentStep { instruction } => instruction,
        }
    }
}

/// What the replay had done when it stopped.
#[derive(Debug, Clone, Serialize)]
pub struct PartialState {
    /// Steps fully executed.
    pub completed: usize,
    /// Parameter values in effect.
    pub params: BTreeMap<String, String>,
    /// Output text of the last executed step, truncated.
    pub last_output: Option<String>,
    /// Descriptions of the steps that did not run (the stopped one first).
    pub remaining: Vec<String>,
}

/// The replay stopped before the end.
#[derive(Debug, Clone, Serialize)]
pub struct Handover {
    /// Index of the step that did not run (`steps.len()` for a failed success check).
    pub step_index: usize,
    /// Why.
    pub reason: HandoverReason,
    /// State to continue from.
    pub partial_state: PartialState,
}

/// Result of one executed step.
#[derive(Debug, Clone, Serialize)]
pub struct StepReport {
    /// Step index.
    pub index: usize,
    /// Step kind.
    pub kind: String,
    /// Locator strategy that found the target.
    pub resolved_via: Option<String>,
    /// The element's fingerprint differed from the recording.
    pub fingerprint_changed: bool,
    /// Milliseconds the step took.
    pub duration_ms: u64,
}

/// How the replay ended.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ReplayOutcome {
    /// Every step ran and the success check (if any) passed.
    Completed,
    /// Stopped; continue with the agent.
    Handover(Handover),
}

/// Metrics and result of a replay.
#[derive(Debug, Clone, Serialize)]
pub struct ReplayReport {
    /// Workflow name.
    pub workflow: String,
    /// Outcome.
    pub outcome: ReplayOutcome,
    /// Steps executed.
    pub steps_replayed: usize,
    /// Steps in the workflow.
    pub steps_total: usize,
    /// Model calls made by the replayer. Always 0: the replayer cannot call a model.
    pub llm_calls: u32,
    /// Wall time in milliseconds.
    pub wall_time_ms: u64,
    /// Per-step details.
    pub steps: Vec<StepReport>,
}

impl ReplayReport {
    /// Whether the replay ran to the end successfully.
    #[must_use]
    pub fn is_completed(&self) -> bool {
        matches!(self.outcome, ReplayOutcome::Completed)
    }

    /// The handover, if the replay stopped.
    #[must_use]
    pub fn handover(&self) -> Option<&Handover> {
        match &self.outcome {
            ReplayOutcome::Handover(h) => Some(h),
            ReplayOutcome::Completed => None,
        }
    }
}

enum Stop {
    Drift(String),
    Ambiguous(String),
    Failed(String),
    Denied(String),
    Agent(String),
    Missing(String),
}

impl From<Stop> for HandoverReason {
    fn from(s: Stop) -> Self {
        match s {
            Stop::Drift(detail) => Self::Drift { detail },
            Stop::Ambiguous(detail) => Self::Ambiguous { detail },
            Stop::Failed(detail) => Self::StepFailed { detail },
            Stop::Denied(detail) => Self::PermissionDenied { detail },
            Stop::Agent(instruction) => Self::AgentStep { instruction },
            Stop::Missing(detail) => Self::MissingBackend { detail },
        }
    }
}

fn drift_stop(d: &Drift) -> Stop {
    match d {
        Drift::Ambiguous { .. } => Stop::Ambiguous(d.to_string()),
        _ => Stop::Drift(d.to_string()),
    }
}

#[derive(Default)]
struct Done {
    resolved_via: Option<Strategy>,
    fingerprint_changed: bool,
    output: Option<String>,
}

fn tpl(e: &crate::error::WorkflowError) -> Stop {
    Stop::Failed(e.to_string())
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_owned()
    } else {
        let cut: String = s.chars().take(max).collect();
        format!("{cut}…")
    }
}

/// Runs workflows.
pub struct Replayer {
    handles: Handles,
    opts: ReplayOptions,
}

impl Replayer {
    /// A replayer over `handles`.
    #[must_use]
    pub fn new(handles: Handles, opts: ReplayOptions) -> Self {
        Self { handles, opts }
    }

    fn emit(&self, e: Event) {
        if let Some(sink) = &self.opts.events {
            sink(e);
        }
    }

    fn run_uuid(&self) -> Option<RunId> {
        self.opts.run_id.parse::<uuid::Uuid>().ok().map(RunId)
    }

    /// Replay `wf` with `params` (merged over defaults). Every step goes
    /// through `gate` first.
    ///
    /// # Errors
    /// The workflow is invalid or the parameters do not fit; nothing ran.
    pub async fn replay(
        &self,
        wf: &Workflow,
        params: &serde_json::Map<String, Value>,
        gate: &dyn ToolGate,
    ) -> Result<ReplayReport, ReplayError> {
        let mut stack = active_workflows();
        if stack.iter().any(|n| n == &wf.name) {
            return Err(WorkflowError::Invalid(format!(
                "workflow `{}` would call itself (active: {})",
                wf.name,
                stack.join(" -> ")
            ))
            .into());
        }
        if stack.len() >= MAX_WORKFLOW_DEPTH {
            return Err(WorkflowError::Invalid(format!(
                "workflows nested deeper than {MAX_WORKFLOW_DEPTH} levels"
            ))
            .into());
        }
        stack.push(wf.name.clone());
        let tainted = source_tainted() || wf.source.as_ref().is_some_and(|s| s.untrusted_content);
        SOURCE_TAINTED
            .scope(
                tainted,
                WORKFLOW_STACK.scope(stack, self.replay_inner(wf, params, gate)),
            )
            .await
    }

    async fn replay_inner(
        &self,
        wf: &Workflow,
        params: &serde_json::Map<String, Value>,
        gate: &dyn ToolGate,
    ) -> Result<ReplayReport, ReplayError> {
        wf.validate()?;
        let vars = wf.bind_params(params)?;
        let types = wf.param_types();
        let start = Instant::now();
        let mut reports: Vec<StepReport> = Vec::new();
        let mut last_output: Option<String> = None;

        for (i, step) in wf.steps.iter().enumerate() {
            let step_start = Instant::now();
            self.emit(Event::WorkflowStepStarted(WorkflowStepStarted {
                run_id: self.run_uuid(),
                workflow: wf.name.clone(),
                step_index: u32::try_from(i).unwrap_or(u32::MAX),
                kind: step.kind_name().to_owned(),
            }));
            let permit = match step {
                Step::DesktopAction(_)
                | Step::BrowserAction(_)
                | Step::Navigate(_)
                | Step::Launch(_) => self
                    .control_gate(
                        match step {
                            Step::Navigate(_) => "browser_open",
                            Step::Launch(_) => "launch",
                            _ => step.kind_name(),
                        },
                        "workflow action".into(),
                        !matches!(step, Step::BrowserAction(_) | Step::Navigate(_))
                            || self
                                .handles
                                .browser
                                .as_ref()
                                .is_some_and(|driver| driver.on_desktop()),
                    )
                    .await
                    .map(Some),
                _ => Ok(None),
            };
            let permit = match permit {
                Ok(p) => p,
                Err(stop) => {
                    return Ok(self.stopped(
                        wf,
                        &vars,
                        reports,
                        last_output,
                        i,
                        stop.into(),
                        start,
                    ));
                }
            };
            let result = match tokio::time::timeout(
                self.opts.step_timeout,
                self.run_step(step, &vars, &types, gate, permit.as_ref()),
            )
            .await
            {
                Ok(r) => r,
                Err(_) => Err(Stop::Failed(format!(
                    "step timed out after {:?}",
                    self.opts.step_timeout
                ))),
            };
            match result {
                Ok(done) => {
                    self.emit(Event::WorkflowStepCompleted(WorkflowStepCompleted {
                        run_id: self.run_uuid(),
                        workflow: wf.name.clone(),
                        step_index: u32::try_from(i).unwrap_or(u32::MAX),
                        resolved_via: done.resolved_via.map(|s| s.as_str().to_owned()),
                    }));
                    if done.output.is_some() {
                        last_output = done.output;
                    }
                    reports.push(StepReport {
                        index: i,
                        kind: step.kind_name().to_owned(),
                        resolved_via: done.resolved_via.map(|s| s.as_str().to_owned()),
                        fingerprint_changed: done.fingerprint_changed,
                        duration_ms: millis(step_start.elapsed()),
                    });
                }
                Err(stop) => {
                    let reason = HandoverReason::from(stop);
                    return Ok(self.stopped(wf, &vars, reports, last_output, i, reason, start));
                }
            }
        }

        if let Some(check) = &wf.success_check
            && let Err(detail) = self.check(check, &vars, gate).await
        {
            let reason = HandoverReason::SuccessCheckFailed { detail };
            return Ok(self.stopped(
                wf,
                &vars,
                reports,
                last_output,
                wf.steps.len(),
                reason,
                start,
            ));
        }
        Ok(ReplayReport {
            workflow: wf.name.clone(),
            outcome: ReplayOutcome::Completed,
            steps_replayed: reports.len(),
            steps_total: wf.steps.len(),
            llm_calls: 0,
            wall_time_ms: millis(start.elapsed()),
            steps: reports,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn stopped(
        &self,
        wf: &Workflow,
        vars: &Vars,
        reports: Vec<StepReport>,
        last_output: Option<String>,
        step_index: usize,
        reason: HandoverReason,
        start: Instant,
    ) -> ReplayReport {
        self.emit(Event::WorkflowDrift(WorkflowDrift {
            run_id: self.run_uuid(),
            workflow: wf.name.clone(),
            step_index: u32::try_from(step_index).unwrap_or(u32::MAX),
            reason: format!("{}: {}", reason.as_str(), truncate(reason.detail(), 300)),
        }));
        let mut safe_params = vars.clone();
        for p in &wf.params {
            if p.is_secret()
                && let Some(val) = safe_params.get_mut(&p.name)
            {
                secret_store::REDACTED.clone_into(val);
            }
        }
        ReplayReport {
            workflow: wf.name.clone(),
            steps_replayed: reports.len(),
            steps_total: wf.steps.len(),
            llm_calls: 0,
            wall_time_ms: millis(start.elapsed()),
            outcome: ReplayOutcome::Handover(Handover {
                step_index,
                reason,
                partial_state: PartialState {
                    completed: reports.len(),
                    params: safe_params,
                    last_output,
                    remaining: wf.steps[step_index.min(wf.steps.len())..]
                        .iter()
                        .map(Step::describe)
                        .collect(),
                },
            }),
            steps: reports,
        }
    }

    async fn authorize(
        &self,
        gate: &dyn ToolGate,
        tool: &str,
        category: PermissionCategory,
        effect: Effect,
        input: Value,
    ) -> Result<(), Stop> {
        let content = self
            .handles
            .tools
            .get(tool)
            .map_or_else(|| content_for_unnamed(tool), |t| t.spec().content);
        let req = GateRequest {
            run_id: self.opts.run_id.clone(),
            tool: tool.to_owned(),
            category,
            effect,
            raw_command: raw_command_for(tool, &input),
            input,
            content,
            control: None,
            report: false,
        };
        gate.authorize(&req).await.map_err(Stop::Denied)
    }

    /// [`Self::authorize`] for a browser step the replayer sends itself. It goes through the
    /// same gate as a model's browser call ([`ToolGate::authorize_tool`]), so a page that shows
    /// checkout is judged as money and asks once, bound to that page. The replayer then sends
    /// through its own driver, so the page is looked at again right before the send: if it
    /// moved on to a checkout (or to another document than the one approved), nothing is sent.
    async fn authorize_browser(
        &self,
        gate: &dyn ToolGate,
        tool: &str,
        category: PermissionCategory,
        effect: Effect,
        input: Value,
    ) -> Result<(), Stop> {
        let content = self
            .handles
            .tools
            .get(tool)
            .map_or_else(|| content_for_unnamed(tool), |t| t.spec().content);
        let req = GateRequest {
            run_id: self.opts.run_id.clone(),
            tool: tool.to_owned(),
            category,
            effect,
            raw_command: raw_command_for(tool, &input),
            input,
            content,
            control: None,
            report: false,
        };
        let authorization = gate.authorize_tool(&req).await.map_err(Stop::Denied)?;
        if matches!(authorization.payment, PaymentApproval::Unchecked) {
            return Ok(());
        }
        let page = match self.handles.tools.get(tool) {
            Some(registered) => {
                let ctx = ToolContext {
                    run_id: self.opts.run_id.clone(),
                    bot_id: self.opts.bot_id.clone(),
                    ..ToolContext::default()
                };
                registered.payment_page(&ctx, &req.input).await
            }
            None => None,
        };
        let unchanged = match authorization.payment {
            PaymentApproval::Unchecked => true,
            // A phone approval is for one live click, never a replayed step on a checkout.
            PaymentApproval::Check | PaymentApproval::Remote(_) => page.is_none(),
            PaymentApproval::Approved(approved) => page == Some(approved),
        };
        if unchanged {
            Ok(())
        } else {
            Err(Stop::Denied(
                "Payment input withheld. The page changed to a checkout after the step was approved."
                    .into(),
            ))
        }
    }

    /// [`Self::authorize`] for a desktop input step the replayer sends itself.
    /// `control` is the program the step would reach. When a run-scoped control
    /// grant covers the step the returned guard must go with every dispatch of
    /// it, so the backend checks the window right before it sends.
    async fn authorize_input(
        &self,
        gate: &dyn ToolGate,
        tool: &str,
        input: Value,
        control: Option<tool_registry::ControlTarget>,
    ) -> Result<Option<desktop_api::ActGuard>, Stop> {
        let content = self
            .handles
            .tools
            .get(tool)
            .map_or_else(|| content_for_unnamed(tool), |t| t.spec().content);
        let req = GateRequest {
            run_id: self.opts.run_id.clone(),
            tool: tool.to_owned(),
            category: PermissionCategory::Desktop,
            effect: Effect::Write,
            raw_command: raw_command_for(tool, &input),
            input,
            content,
            control,
            report: false,
        };
        let identity = gate.authorize_control(&req).await.map_err(Stop::Denied)?;
        Ok(identity.map(|id| desktop_api::ActGuard {
            expect: desktop_api::ProcessIdentity {
                image_path: id.image_path,
                pid: id.pid,
                start_time: id.start_time,
            },
        }))
    }

    /// Ask the desktop control gate (if any) before a mutating action.
    async fn control_gate(
        &self,
        action: &str,
        label: String,
        highlight: bool,
    ) -> Result<ActionPermit, Stop> {
        let Some(gate) = &self.opts.control else {
            return Err(Stop::Denied(format!(
                "no desktop control gate configured: refusing {action}"
            )));
        };
        let request = ControlRequest {
            run_id: self.opts.run_id.clone(),
            rect: None,
            label,
            action: action.to_owned(),
        };
        let permit = if highlight {
            gate.admit_action(&request).await
        } else {
            gate.admit_background_action(&request).await
        }
        .map_err(Stop::Denied)?;
        // A pause, takeover or local override that began during admission must
        // stop the step before it reads or acts on the screen.
        if let Some(message) = gate.latch_refusal().or_else(|| gate.observation_refused()) {
            return Err(Stop::Denied(message));
        }
        Ok(permit)
    }

    /// The pass for one direct access to the bot's browser or this computer's screen, taken as
    /// the browser and desktop tools take theirs ([`builtin_tools::HandoverHub::enter_browser`],
    /// [`builtin_tools::HandoverHub::enter_desktop`]): refused while a page is held for the
    /// owner there, and a hold waits for it. Keep it for the whole read or send (move it into
    /// the protected work), never across an approval: a hold would wait for the owner's answer.
    /// Like the browser tool, a replay without a bot has no browser that can be held.
    async fn enter(&self, access: Access) -> Result<Pass, Stop> {
        let hub = builtin_tools::handover_hub();
        let pass =
            match access {
                Access::Browser => match self.opts.bot_id.as_deref() {
                    Some(bot) => Some(hub.enter_browser(bot).await.ok_or_else(|| {
                        Stop::Denied(builtin_tools::browser::BROWSER_HELD.to_owned())
                    })?),
                    None => None,
                },
                Access::Desktop => Some(hub.enter_desktop().await.ok_or_else(|| {
                    Stop::Denied(builtin_tools::desktop::DESKTOP_HELD.to_owned())
                })?),
            };
        Ok(pass.map(Arc::new))
    }

    async fn run_step(
        &self,
        step: &Step,
        vars: &Vars,
        types: &BTreeMap<String, crate::format::ParamType>,
        gate: &dyn ToolGate,
        permit: Option<&ActionPermit>,
    ) -> Result<Done, Stop> {
        match step {
            Step::DesktopAction(d) => {
                self.desktop_action(d, vars, gate, permit.expect("native step admitted"))
                    .await
            }
            Step::BrowserAction(b) => {
                self.browser_action(b, vars, gate, permit.expect("native step admitted"))
                    .await
            }
            Step::Navigate(n) => {
                let driver = self.browser()?;
                let url = template::render_url(&n.url, vars).map_err(|e| tpl(&e))?;
                self.authorize(
                    gate,
                    "browser_open",
                    PermissionCategory::Browser,
                    Effect::Write,
                    json!({"url": url, "profile": n.profile}),
                )
                .await?;
                let profile = n.profile.clone();
                let pass = self.enter(Access::Browser).await?;
                let out = permit
                    .expect("native step admitted")
                    .protect(async move {
                        let _pass = pass;
                        driver.open(&url, profile.as_deref()).await
                    })
                    .await
                    .map_err(Stop::Failed)?
                    .map_err(Stop::Failed)?;
                Ok(Done {
                    output: Some(truncate(&out, 2000)),
                    ..Done::default()
                })
            }
            Step::Launch(l) => {
                let backend = self.desktop()?;
                let executable = template::render(&l.executable, vars).map_err(|e| tpl(&e))?;
                let args = l
                    .args
                    .iter()
                    .map(|a| template::render(a, vars))
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|e| tpl(&e))?;
                self.authorize(
                    gate,
                    "desktop_launch",
                    PermissionCategory::Desktop,
                    Effect::Write,
                    json!({"executable": executable, "args": args}),
                )
                .await?;
                let pass = self.enter(Access::Desktop).await?;
                let pid = permit
                    .expect("native step admitted")
                    .protect(async move {
                        let _pass = pass;
                        backend.launch(AppSpec { executable, args }).await
                    })
                    .await
                    .map_err(Stop::Failed)?
                    .map_err(|e| Stop::Failed(e.to_string()))?;
                sleep(self.opts.launch_settle).await;
                Ok(Done {
                    output: Some(format!("launched pid={pid}")),
                    ..Done::default()
                })
            }
            Step::WaitFor(w) => self.wait_for(w, gate).await,
            Step::Shell(s) => {
                let dialect = template::ShellDialect::from_name(s.shell.as_deref());
                let mut input = serde_json::Map::new();
                input.insert(
                    "command".into(),
                    Value::String(
                        template::render_shell(&s.command, vars, dialect).map_err(|e| tpl(&e))?,
                    ),
                );
                if let Some(sh) = &s.shell {
                    input.insert("shell".into(), Value::String(sh.clone()));
                }
                // `cwd` is a path handed to the OS, never parsed by a shell.
                if let Some(c) = &s.cwd {
                    input.insert(
                        "cwd".into(),
                        Value::String(template::render(c, vars).map_err(|e| tpl(&e))?),
                    );
                }
                self.call_tool("shell_run", Value::Object(input), gate)
                    .await
            }
            Step::Tool(t) => {
                let input = if t.tool == "shell_run"
                    && let Value::Object(obj) = &t.input
                    && let Some(Value::String(cmd)) = obj.get("command")
                {
                    // A command line: quote substituted values for the target shell.
                    let dialect =
                        template::ShellDialect::from_name(obj.get("shell").and_then(Value::as_str));
                    let mut rest = obj.clone();
                    rest.remove("command");
                    let Value::Object(mut rendered) =
                        template::render_value(&Value::Object(rest), vars, types)
                            .map_err(|e| tpl(&e))?
                    else {
                        unreachable!("object renders to object")
                    };
                    rendered.insert(
                        "command".into(),
                        Value::String(
                            template::render_shell(cmd, vars, dialect).map_err(|e| tpl(&e))?,
                        ),
                    );
                    Value::Object(rendered)
                } else {
                    template::render_value(&t.input, vars, types).map_err(|e| tpl(&e))?
                };
                self.call_tool(&t.tool, input, gate).await
            }
            Step::Agent(a) => Err(Stop::Agent(
                template::render(&a.instruction, vars).map_err(|e| tpl(&e))?,
            )),
        }
    }

    fn desktop(&self) -> Result<Arc<dyn DesktopBackend>, Stop> {
        match &self.opts.control {
            Some(c) => c.desktop_for_run(&self.opts.run_id),
            None => self.handles.desktop.clone(),
        }
        .ok_or_else(|| Stop::Missing("no desktop backend for this run".into()))
    }

    fn browser(&self) -> Result<Arc<dyn BrowserDriver>, Stop> {
        if self
            .opts
            .control
            .as_ref()
            .is_some_and(|g| !g.browser_available_for_run(&self.opts.run_id))
        {
            return Err(Stop::Missing(
                "browser is unavailable for this run's computer target".into(),
            ));
        }
        let driver = self
            .handles
            .browser
            .as_ref()
            .ok_or_else(|| Stop::Missing("no browser driver".into()))?;
        if let Some(headless) = self
            .opts
            .control
            .as_ref()
            .and_then(|c| c.browser_headless_for_run(&self.opts.run_id))
        {
            return Ok(driver
                .for_headless(headless)
                .unwrap_or_else(|| driver.clone()));
        }
        Ok(driver.clone())
    }

    async fn call_tool(&self, name: &str, input: Value, gate: &dyn ToolGate) -> Result<Done, Stop> {
        let tool = self
            .handles
            .tools
            .get(name)
            .or_else(|| self.handles.tools.get(&name.replace("__", ".")))
            .ok_or_else(|| Stop::Missing(format!("tool `{name}` is not registered")))?;
        let spec = tool.spec();
        // Gate on the resolved tool's real name (`mcp_srv__x` may alias
        // `mcp_srv.x`), so profile globs and "always" grants match.
        let authorization = gate
            .authorize_tool(&GateRequest {
                run_id: self.opts.run_id.clone(),
                tool: spec.name.clone(),
                category: spec.category,
                effect: spec.effect,
                raw_command: raw_command_for(&spec.name, &input),
                input: input.clone(),
                content: spec.content,
                control: None,
                report: false,
            })
            .await
            .map_err(Stop::Denied)?;
        let ctx = ToolContext {
            run_id: self.opts.run_id.clone(),
            bot_id: self.opts.bot_id.clone(),
            content_tainted: gate.content_tainted(&self.opts.run_id),
            exposure_untrusted: gate.content_untrusted(&self.opts.run_id),
            expected_origin: authorization.expected_origin,
            unattended_mail: authorization.unattended_mail,
            payment: authorization.payment,
            // The gate does not say which kind it was: any taint counts as private here.
            exposure_private: gate.content_tainted(&self.opts.run_id),
            ..ToolContext::default()
        };
        match tool.call(&ctx, input).await {
            Ok(out) => {
                if let Some(exposure) = &out.exposure {
                    gate.note_output_exposure(&self.opts.run_id, exposure);
                }
                let text: String = out
                    .content
                    .iter()
                    .map(|p| match p {
                        ContentPart::Text { text } => text.clone(),
                        ContentPart::Json { data } => data.to_string(),
                        ContentPart::Binary { mime_type, .. } => format!("[{mime_type}]"),
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                Ok(Done {
                    output: Some(truncate(&text, 2000)),
                    ..Done::default()
                })
            }
            Err(ToolError::PermissionDenied(m)) => Err(Stop::Denied(m)),
            Err(e) => Err(Stop::Failed(e.to_string())),
        }
    }

    // ── desktop ─────────────────────────────────────────────────────────────

    /// The window the pattern selects: `Ok(None)` without a pattern (focused
    /// window), an error for zero or several matches.
    async fn find_window(
        &self,
        backend: &Arc<dyn DesktopBackend>,
        pattern: Option<&str>,
    ) -> Result<Option<u64>, Drift> {
        let Some(p) = pattern else { return Ok(None) };
        let wins = backend.windows().await.map_err(|_| Drift::NotFound {
            tried: vec!["window list"],
        })?;
        let hits: Vec<u64> = wins
            .iter()
            .filter(|w| glob_match(p, &w.title))
            .map(|w| w.id)
            .collect();
        match hits.as_slice() {
            [] => Err(Drift::NotFound {
                tried: vec!["window title pattern"],
            }),
            [one] => Ok(Some(*one)),
            many => Err(Drift::Ambiguous {
                strategy: Strategy::RoleNameExact,
                count: many.len(),
            }),
        }
    }

    async fn desktop_action(
        &self,
        d: &DesktopAction,
        vars: &Vars,
        gate: &dyn ToolGate,
        permit: &ActionPermit,
    ) -> Result<Done, Stop> {
        let backend = &self.desktop()?;
        if let Some(name) = &d.secret {
            // The reference is kept in the recording, but a desktop secret is
            // typed only live, where the program that owns the field is
            // verified against the owner's allow-list and the approval card
            // names the field. Replay has no such observation, so it refuses.
            return Err(Stop::Failed(format!(
                "this step types the secret `{name}` into a desktop program; desktop secret steps are not replayed yet. Do this step live"
            )));
        }
        let value = d
            .value
            .as_ref()
            .map(|v| template::render(v, vars))
            .transpose()
            .map_err(|e| tpl(&e))?;
        let deadline = Instant::now() + self.opts.resolve_timeout;
        let pattern = d.window_title_pattern.as_deref();

        // Resolve (with a short wait for the screen to catch up). Each look at the screen holds
        // a pass; the wait between looks does not.
        let (snap, found): (Option<Snapshot>, Option<Found>) = loop {
            let look = self.enter(Access::Desktop).await?;
            let attempt: Result<(Option<Snapshot>, Option<Found>), Drift> = async {
                let window = self.find_window(backend, pattern).await?;
                let Some(loc) = &d.target else {
                    return Ok((None, None));
                };
                let snap = backend
                    .snapshot(window)
                    .await
                    .map_err(|_| Drift::NotFound {
                        tried: vec!["snapshot"],
                    })?;
                let found = resolve_desktop(loc, &snap, self.opts.strict_fingerprint)?;
                Ok((Some(snap), Some(found)))
            }
            .await;
            drop(look);
            match attempt {
                Ok(v) => break v,
                Err(Drift::NotFound { .. }) if Instant::now() < deadline => {
                    sleep(self.opts.poll_interval).await;
                }
                Err(drift) => return Err(drift_stop(&drift)),
            }
        };

        let target = match (&snap, &found) {
            (Some(s), Some(f)) => Some(Target::ByIndex {
                index: s.nodes[f.node].index,
                generation: s.generation,
            }),
            _ => None,
        };
        let index_json = match &target {
            Some(Target::ByIndex { index, .. }) => json!(index),
            _ => Value::Null,
        };
        let method = match d.method.as_deref() {
            None | Some("accessibility") => ClickMethod::Accessibility,
            Some("app_post") => ClickMethod::AppPost,
            Some("global") => ClickMethod::Global,
            Some(other) => return Err(Stop::Failed(format!("unknown click method `{other}`"))),
        };
        let (tool, input) = match d.action {
            DesktopActionKind::Click => ("desktop_click", json!({"index": index_json})),
            DesktopActionKind::Type => {
                ("desktop_type", json!({"index": index_json, "text": value}))
            }
            DesktopActionKind::SetValue => (
                "desktop_set_value",
                json!({"index": index_json, "value": value}),
            ),
            DesktopActionKind::Key => ("desktop_key", json!({"keys": value, "index": index_json})),
        };
        // Typing, keys and value setting are the calls a run-scoped control
        // grant can cover. A click is not input in that sense and never has a
        // target, so it takes the plain path.
        let kind = match d.action {
            DesktopActionKind::Click => None,
            DesktopActionKind::Type => Some(tool_registry::ControlKind::Type),
            DesktopActionKind::SetValue => Some(tool_registry::ControlKind::SetValue),
            // A key step that first clicks an element is a click: it asks.
            DesktopActionKind::Key if target.is_some() => None,
            DesktopActionKind::Key => Some(tool_registry::ControlKind::Key),
        };
        let secure_element = match (&snap, &found) {
            (Some(s), Some(f)) => s.nodes[f.node].states.iter().any(|st| st == "secure"),
            _ => false,
        };
        let chord: Option<Vec<String>> = (d.action == DesktopActionKind::Key).then(|| {
            value
                .clone()
                .unwrap_or_default()
                .split('+')
                .map(|k| k.trim().to_owned())
                .filter(|k| !k.is_empty())
                .collect()
        });
        let control = match kind {
            Some(kind) => {
                // It reads which program has the input focus: a look at the screen too.
                let _look = self.enter(Access::Desktop).await?;
                builtin_tools::resolve_input_target(
                    backend.as_ref(),
                    kind,
                    chord.as_deref(),
                    secure_element,
                    d.action == DesktopActionKind::Key && target.is_none(),
                )
                .await
            }
            None => None,
        };
        let guard = self.authorize_input(gate, tool, input, control).await?;
        let guard = guard.as_ref();

        // Approved: the send holds a pass of its own, so a page held for the owner while the
        // approval waited is never driven.
        let sent: Result<(), Stop> = async {
            let pass = self.enter(Access::Desktop).await?;
            match d.action {
                DesktopActionKind::Click => {
                    let t = target.ok_or_else(|| Stop::Failed("click without target".into()))?;
                    dispatch(
                        backend,
                        Action::Click { target: t, method },
                        permit,
                        None,
                        &pass,
                    )
                    .await?;
                }
                DesktopActionKind::Type => {
                    let t = target.ok_or_else(|| Stop::Failed("type without target".into()))?;
                    // Same as `desktop_type`: a real click focuses, then keys go to the focus.
                    dispatch(
                        backend,
                        Action::Click {
                            target: t,
                            method: ClickMethod::Global,
                        },
                        permit,
                        guard,
                        &pass,
                    )
                    .await?;
                    dispatch(
                        backend,
                        Action::TypeText {
                            text: value.unwrap_or_default(),
                        },
                        permit,
                        guard,
                        &pass,
                    )
                    .await?;
                }
                DesktopActionKind::SetValue => {
                    let t =
                        target.ok_or_else(|| Stop::Failed("set_value without target".into()))?;
                    dispatch(
                        backend,
                        Action::SetValue {
                            target: t,
                            value: value.unwrap_or_default(),
                        },
                        permit,
                        guard,
                        &pass,
                    )
                    .await?;
                }
                DesktopActionKind::Key => {
                    if let Some(t) = target {
                        dispatch(
                            backend,
                            Action::Click {
                                target: t,
                                method: ClickMethod::Global,
                            },
                            permit,
                            guard,
                            &pass,
                        )
                        .await?;
                    }
                    let keys: Vec<String> = value
                        .unwrap_or_default()
                        .split('+')
                        .map(|k| k.trim().to_owned())
                        .filter(|k| !k.is_empty())
                        .collect();
                    if keys.is_empty() {
                        return Err(Stop::Failed("empty key chord".into()));
                    }
                    dispatch(backend, Action::KeyPress { keys }, permit, guard, &pass).await?;
                }
            }
            Ok(())
        }
        .await;
        // A guarded send that stopped or failed withdraws the run's task-wide
        // permissions, exactly as it does on the direct tool path.
        if sent.is_err() && guard.is_some() {
            gate.revoke_control(&self.opts.run_id);
        }
        sent?;
        sleep(self.opts.action_settle).await;
        Ok(Done {
            resolved_via: found.as_ref().map(|f| f.strategy),
            fingerprint_changed: found.as_ref().is_some_and(|f| f.fingerprint_changed),
            output: None,
        })
    }

    // ── browser ─────────────────────────────────────────────────────────────

    async fn browser_action(
        &self,
        b: &BrowserAction,
        vars: &Vars,
        gate: &dyn ToolGate,
        permit: &ActionPermit,
    ) -> Result<Done, Stop> {
        let driver = self.browser()?;
        // A secret step: the name must exist before anything else happens, so a
        // missing secret is a clear error and never a card for a doomed call.
        let secrets = match &b.secret {
            Some(name) => {
                let s = self.opts.fill_secrets.clone().ok_or_else(|| {
                    Stop::Failed(format!(
                        "this step types the secret `{name}` but no secrets are configured"
                    ))
                })?;
                if !s.exists(name) {
                    return Err(Stop::Failed(format!(
                        "this step types the secret `{name}` but the owner has no secret with that name (it may have been deleted); add it again or edit the workflow"
                    )));
                }
                // Refuse another bot's account before any card is offered.
                s.check_bot(name, self.opts.bot_id.as_deref())
                    .map_err(|e| Stop::Failed(e.to_string()))?;
                Some(s)
            }
            None => None,
        };
        let value = b
            .value
            .as_ref()
            .map(|v| template::render(v, vars))
            .transpose()
            .map_err(|e| tpl(&e))?;
        let deadline = Instant::now() + self.opts.resolve_timeout;

        let hit = loop {
            let look = self.enter(Access::Browser).await?;
            let attempt: Result<Hit, Drift> = async {
                if b.target.is_none() && b.url_pattern.is_none() {
                    return Ok(Hit::None);
                }
                let text = driver.snapshot(false).await.map_err(|_| Drift::NotFound {
                    tried: vec!["snapshot"],
                })?;
                let page = parse_browser_snapshot(&text);
                if let (Some(p), Some(url)) = (&b.url_pattern, &page.url)
                    && !glob_match(p, url)
                {
                    return Err(Drift::NotFound {
                        tried: vec!["page url does not match the recorded pattern"],
                    });
                }
                let Some(loc) = &b.target else {
                    return Ok(Hit::None);
                };
                match resolve_browser(loc, &page.nodes, self.opts.strict_fingerprint) {
                    Ok(f) => Ok(Hit::Ref(page.nodes[f.node].ref_id.clone(), f)),
                    Err(Drift::NotFound { tried }) => match &loc.css {
                        Some(css) => self
                            .css_unique(&driver, css)
                            .await
                            .map(|()| Hit::Css(css.clone())),
                        None => Err(Drift::NotFound { tried }),
                    },
                    Err(e) => Err(e),
                }
            }
            .await;
            drop(look);
            match attempt {
                Ok(h) => break h,
                Err(Drift::NotFound { .. }) if Instant::now() < deadline => {
                    sleep(self.opts.poll_interval).await;
                }
                Err(drift) => return Err(drift_stop(&drift)),
            }
        };

        let (via, changed) = match &hit {
            Hit::Ref(_, f) => (Some(f.strategy), f.fingerprint_changed),
            Hit::Css(_) => (Some(Strategy::Css), false),
            Hit::None => (None, false),
        };
        let r = match &hit {
            Hit::Ref(r, _) => Some(r.clone()),
            _ => None,
        };

        let out = if let (Some(secrets), Some(name)) = (&secrets, &b.secret) {
            // Never through `browser_eval` / a CSS script: a secret goes only
            // through the fill tool's own checks (live frame origin against the
            // owner's allow-list, an approval card, then the typed value).
            let Some(r) = r else {
                return Err(Stop::Failed(
                    "a secret step needs a field the page still shows by its recorded role and name".into(),
                ));
            };
            self.authorize_browser(
                gate,
                "browser_fill",
                PermissionCategory::Browser,
                Effect::Write,
                json!({"ref": r, "secret": name}),
            )
            .await?;
            let driver = Arc::clone(&driver);
            let secrets = Arc::clone(secrets);
            let name = name.clone();
            let bot = self.opts.bot_id.clone();
            let pass = self.enter(Access::Browser).await?;
            permit
                .protect(async move {
                    let _pass = pass;
                    builtin_tools::browser::fill_with_secret(
                        driver.as_ref(),
                        &secrets,
                        &r,
                        &name,
                        bot.as_deref(),
                    )
                    .await
                })
                .await
                .map_err(Stop::Failed)?
                .map_err(Stop::Failed)?
        } else if let Hit::Css(css) = &hit {
            let js = css_action_js(css, b.action, value.as_deref());
            self.authorize_browser(
                gate,
                "browser_eval",
                PermissionCategory::Script,
                Effect::Write,
                json!({"js": js}),
            )
            .await?;
            let driver = Arc::clone(&driver);
            let pass = self.enter(Access::Browser).await?;
            permit
                .protect(async move {
                    let _pass = pass;
                    driver.eval(&js).await
                })
                .await
                .map_err(Stop::Failed)?
                .map(|v| v.to_string())
                .map_err(Stop::Failed)?
        } else {
            let (tool, input) = match b.action {
                BrowserActionKind::Click => ("browser_click", json!({"ref": r})),
                BrowserActionKind::Fill => ("browser_fill", json!({"ref": r, "text": value})),
                BrowserActionKind::Select => ("browser_select", json!({"ref": r, "value": value})),
                BrowserActionKind::Press => ("browser_press", json!({"key": value})),
                BrowserActionKind::Back => ("browser_back", json!({})),
            };
            self.authorize_browser(
                gate,
                tool,
                PermissionCategory::Browser,
                Effect::Write,
                input,
            )
            .await?;
            let need = || "browser step has no target".to_owned();
            let driver = Arc::clone(&driver);
            let action = b.action;
            let pass = self.enter(Access::Browser).await?;
            permit
                .protect(async move {
                    let _pass = pass;
                    match action {
                        BrowserActionKind::Click => driver.click(&r.ok_or_else(need)?).await,
                        BrowserActionKind::Fill => {
                            driver
                                .fill(&r.ok_or_else(need)?, value.as_deref().unwrap_or_default())
                                .await
                        }
                        BrowserActionKind::Select => {
                            driver
                                .select(&r.ok_or_else(need)?, value.as_deref().unwrap_or_default())
                                .await
                        }
                        BrowserActionKind::Press => {
                            driver.press(value.as_deref().unwrap_or_default()).await
                        }
                        BrowserActionKind::Back => driver.back().await,
                    }
                })
                .await
                .map_err(Stop::Failed)?
                .map_err(Stop::Failed)?
        };
        sleep(self.opts.action_settle).await;
        Ok(Done {
            resolved_via: via,
            fingerprint_changed: changed,
            output: Some(truncate(&out, 2000)),
        })
    }

    /// The css selector must match exactly one element.
    async fn css_unique(&self, driver: &Arc<dyn BrowserDriver>, css: &str) -> Result<(), Drift> {
        let js = format!(
            "document.querySelectorAll({}).length",
            serde_json::to_string(css).unwrap_or_default()
        );
        let n = driver
            .eval(&js)
            .await
            .ok()
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        match n {
            0 => Err(Drift::NotFound { tried: vec!["css"] }),
            1 => Ok(()),
            count => Err(Drift::Ambiguous {
                strategy: Strategy::Css,
                count: usize::try_from(count).unwrap_or(usize::MAX),
            }),
        }
    }

    // ── wait / success check ────────────────────────────────────────────────

    async fn wait_for(&self, w: &WaitFor, gate: &dyn ToolGate) -> Result<Done, Stop> {
        let timeout = Duration::from_secs(w.timeout_secs.unwrap_or(15));
        if let Some(p) = &w.window_title_pattern {
            let backend = self.desktop()?;
            self.authorize(
                gate,
                "desktop_list_apps",
                PermissionCategory::Desktop,
                Effect::Read,
                json!({}),
            )
            .await?;
            let deadline = Instant::now() + timeout;
            loop {
                let look = self.enter(Access::Desktop).await?;
                let wins = backend
                    .windows()
                    .await
                    .map_err(|e| Stop::Failed(e.to_string()))?;
                drop(look);
                if wins.iter().any(|x| glob_match(p, &x.title)) {
                    return Ok(Done::default());
                }
                if Instant::now() >= deadline {
                    return Err(Stop::Drift(format!("window {p:?} did not appear")));
                }
                sleep(self.opts.poll_interval).await;
            }
        }
        let driver = self.browser()?;
        let cond = if let Some(t) = &w.text {
            Wait::Text(t.clone())
        } else if let Some(s) = &w.selector {
            Wait::Selector(s.clone())
        } else {
            Wait::Idle
        };
        self.authorize(
            gate,
            "browser_wait",
            PermissionCategory::Browser,
            Effect::Read,
            json!({}),
        )
        .await?;
        let _pass = self.enter(Access::Browser).await?;
        driver
            .wait(cond, Some(timeout))
            .await
            .map(|_| Done::default())
            .map_err(|e| Stop::Drift(format!("wait condition not met: {e}")))
    }

    async fn check(
        &self,
        check: &SuccessCheck,
        vars: &Vars,
        gate: &dyn ToolGate,
    ) -> Result<(), String> {
        let (tool, category) = match check {
            SuccessCheck::WindowTitle { .. } => ("desktop_list_apps", PermissionCategory::Desktop),
            SuccessCheck::DesktopText { .. } => ("desktop_get_state", PermissionCategory::Desktop),
            SuccessCheck::BrowserText { .. } => ("browser_snapshot", PermissionCategory::Browser),
        };
        self.authorize(gate, tool, category, Effect::Read, json!({}))
            .await
            .map_err(|e| HandoverReason::from(e).detail().to_owned())?;
        let access = match check {
            SuccessCheck::BrowserText { .. } => Access::Browser,
            SuccessCheck::WindowTitle { .. } | SuccessCheck::DesktopText { .. } => Access::Desktop,
        };
        let _pass = self
            .enter(access)
            .await
            .map_err(|e| HandoverReason::from(e).detail().to_owned())?;
        match check {
            SuccessCheck::WindowTitle { pattern } => {
                let backend = self
                    .desktop()
                    .map_err(|_| "no desktop backend".to_owned())?;
                let wins = backend.windows().await.map_err(|e| e.to_string())?;
                if wins.iter().any(|w| glob_match(pattern, &w.title)) {
                    Ok(())
                } else {
                    Err(format!("no window matches {pattern:?}"))
                }
            }
            SuccessCheck::DesktopText {
                window_title_pattern,
                contains,
            } => {
                let backend = &self
                    .desktop()
                    .map_err(|_| "no desktop backend".to_owned())?;
                let needle = template::render(contains, vars).map_err(|e| e.to_string())?;
                let window = self
                    .find_window(backend, window_title_pattern.as_deref())
                    .await
                    .map_err(|d| d.to_string())?;
                let snap = backend.snapshot(window).await.map_err(|e| e.to_string())?;
                let hit = snap.nodes.iter().any(|n| {
                    n.name.contains(&needle)
                        || n.value.as_deref().is_some_and(|v| v.contains(&needle))
                });
                if hit {
                    Ok(())
                } else {
                    Err(format!("window does not show {needle:?}"))
                }
            }
            SuccessCheck::BrowserText { contains } => {
                let driver = self.browser().map_err(|_| "no browser driver".to_owned())?;
                let needle = template::render(contains, vars).map_err(|e| e.to_string())?;
                let text = driver.snapshot(false).await?;
                if text.contains(&needle) {
                    Ok(())
                } else {
                    Err(format!("page does not show {needle:?}"))
                }
            }
        }
    }
}

async fn dispatch(
    backend: &Arc<dyn DesktopBackend>,
    action: Action,
    permit: &ActionPermit,
    guard: Option<&desktop_api::ActGuard>,
    pass: &Pass,
) -> Result<(), Stop> {
    let backend = Arc::clone(backend);
    let guard = guard.cloned();
    let pass = pass.clone();
    let r = permit
        .protect(async move {
            let _pass = pass;
            match guard {
                // Covered by a run-scoped control grant: the backend checks the
                // window right before it sends, replay included.
                Some(g) => backend.act_guarded(action, g).await,
                None => backend.act(action).await,
            }
        })
        .await
        .map_err(Stop::Failed)?
        .map_err(|e| Stop::Failed(e.to_string()))?;
    if r.dispatched {
        Ok(())
    } else {
        Err(Stop::Failed("the action was not dispatched".into()))
    }
}

fn css_action_js(css: &str, action: BrowserActionKind, value: Option<&str>) -> String {
    let sel = serde_json::to_string(css).unwrap_or_default();
    let val = serde_json::to_string(value.unwrap_or_default()).unwrap_or_default();
    let body = match action {
        BrowserActionKind::Click => "e.click(); return 'clicked';".to_owned(),
        BrowserActionKind::Fill | BrowserActionKind::Select => format!(
            "e.value = {val}; e.dispatchEvent(new Event('input', {{bubbles:true}})); e.dispatchEvent(new Event('change', {{bubbles:true}})); return 'set';"
        ),
        BrowserActionKind::Press | BrowserActionKind::Back => "return 'unsupported';".to_owned(),
    };
    format!(
        "(() => {{ const e = document.querySelector({sel}); if (!e) return 'missing'; {body} }})()"
    )
}

async fn sleep(d: Duration) {
    if !d.is_zero() {
        tokio::time::sleep(d).await;
    }
}

fn millis(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

enum Hit {
    None,
    Ref(String, Found),
    Css(String),
}

#[cfg(test)]
mod class_tests {
    use super::*;

    #[test]
    fn unnamed_steps_use_the_builtin_classification() {
        for name in [
            "desktop_launch",
            "desktop_type",
            "desktop_key",
            "browser_scroll",
            "browser_tabs",
            "fs_read",
            "desktop_list_apps",
        ] {
            assert_eq!(
                content_for_unnamed(name),
                builtin_tools::classify(name).unwrap(),
                "{name}"
            );
        }
        assert!(content_for_unnamed("desktop_launch").egress);
        assert!(!content_for_unnamed("browser_scroll").egress);
        assert!(content_for_unnamed("browser_tabs").egress);
        assert!(!content_for_unnamed("browser_snapshot").egress);
    }
}
