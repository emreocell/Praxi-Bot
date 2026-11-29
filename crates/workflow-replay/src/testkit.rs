//! Fake backends, tools and gates for the unit tests.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use builtin_tools::{BrowserDriver, GateRequest, ToolGate, Wait};
use desktop_api::snapshot::{
    AppSpec, Image, Pid, Quality, Rect, Region, TreeQuality, UiNode, WindowInfo,
};
use desktop_api::{
    Action, ActionResult, Capabilities, DesktopBackend, DesktopError, Snapshot, Target,
};
use parking_lot::Mutex;
use serde_json::{Value, json};
use tool_registry::{
    Effect, PermissionCategory, Platform, Tool, ToolContext, ToolError, ToolOutput, ToolSpec,
};

pub fn window(id: u64, title: &str) -> WindowInfo {
    WindowInfo {
        id,
        title: title.into(),
        pid: 100 + u32::try_from(id).unwrap(),
        bounds: Rect {
            x: 0.0,
            y: 0.0,
            width: 800.0,
            height: 600.0,
        },
        focused: true,
    }
}

pub fn node(index: u32, role: &str, name: &str, x: f64, y: f64) -> UiNode {
    UiNode::new(
        index,
        role,
        name,
        None,
        Some(Rect {
            x: x - 10.0,
            y: y - 10.0,
            width: 20.0,
            height: 20.0,
        }),
        vec![],
    )
}

/// A scripted desktop: fixed windows and one window's tree.
pub struct FakeDesktop {
    pub windows: Mutex<Vec<WindowInfo>>,
    pub nodes: Mutex<Vec<UiNode>>,
    pub actions: Mutex<Vec<Action>>,
    pub launched: Mutex<Vec<String>>,
    /// Window that appears when something is launched.
    pub on_launch: Mutex<Option<WindowInfo>>,
    /// The program input would reach now; `None` = cannot be named.
    pub input: Mutex<Option<desktop_api::InputTarget>>,
    /// Actions that passed `act_guarded` and ran.
    pub guarded: Mutex<Vec<Action>>,
    /// A launch waits for this after it is recorded (a test holds it to keep one in flight).
    pub stall: tokio::sync::Mutex<()>,
    generation: Mutex<u64>,
}

impl FakeDesktop {
    pub fn new(windows: Vec<WindowInfo>, nodes: Vec<UiNode>) -> Arc<Self> {
        Arc::new(Self {
            windows: Mutex::new(windows),
            nodes: Mutex::new(nodes),
            actions: Mutex::new(Vec::new()),
            launched: Mutex::new(Vec::new()),
            on_launch: Mutex::new(None),
            input: Mutex::new(None),
            guarded: Mutex::new(Vec::new()),
            stall: tokio::sync::Mutex::new(()),
            generation: Mutex::new(0),
        })
    }

    /// A program with a complete identity, for the run-control tests.
    pub fn notepad_target() -> desktop_api::InputTarget {
        desktop_api::InputTarget {
            window_id: 1,
            title: "A - App".into(),
            class: "Notepad".into(),
            identity: desktop_api::ProcessIdentity {
                image_path: "C:\\Windows\\notepad.exe".into(),
                pid: 101,
                start_time: 77,
            },
            elevated: Some(false),
            password_focus: false,
            owned: false,
        }
    }
}

#[async_trait]
impl DesktopBackend for FakeDesktop {
    async fn input_target(&self) -> Result<Option<desktop_api::InputTarget>, DesktopError> {
        Ok(self.input.lock().clone())
    }

    async fn act_guarded(
        &self,
        action: Action,
        guard: desktop_api::ActGuard,
    ) -> Result<ActionResult, DesktopError> {
        let now = self.input.lock().clone().ok_or_else(|| {
            DesktopError::GuardRefused(format!(
                "not sent: {}",
                desktop_api::Refusal::NoIdentity.code()
            ))
        })?;
        desktop_api::guard::check_guard(&guard, &now)
            .map_err(|r| DesktopError::GuardRefused(format!("not sent: {}", r.code())))?;
        self.guarded.lock().push(action.clone());
        self.act(action).await
    }

    fn key_chord_refusal(&self, keys: &[String]) -> Option<desktop_api::Refusal> {
        (!desktop_api::guarded::chord_allowed(keys)).then_some(desktop_api::Refusal::Chord)
    }

    async fn snapshot(&self, scope: Option<u64>) -> Result<Snapshot, DesktopError> {
        let mut g = self.generation.lock();
        *g += 1;
        let wins = self.windows.lock();
        let win = scope
            .and_then(|id| wins.iter().find(|w| w.id == id))
            .or_else(|| wins.first())
            .cloned()
            .ok_or_else(|| DesktopError::Accessibility("no window".into()))?;
        Ok(Snapshot {
            window: win,
            nodes: self.nodes.lock().clone(),
            generation: *g,
            quality: TreeQuality::Good,
        })
    }

    async fn act(&self, action: Action) -> Result<ActionResult, DesktopError> {
        let gen_now = *self.generation.lock();
        let check = |t: &Target| match t {
            Target::ByIndex { index, generation } if *generation != gen_now => {
                Err(DesktopError::ElementNotFound {
                    index: *index,
                    generation: *generation,
                })
            }
            _ => Ok(()),
        };
        match &action {
            Action::Click { target, .. }
            | Action::SetValue { target, .. }
            | Action::Scroll { target, .. } => check(target)?,
            _ => {}
        }
        self.actions.lock().push(action);
        Ok(ActionResult {
            dispatched: true,
            verified: None,
            new_snapshot: None,
        })
    }

    async fn screenshot(&self, _r: Region, _q: Quality) -> Result<Image, DesktopError> {
        Err(DesktopError::Unsupported("fake".into()))
    }

    async fn windows(&self) -> Result<Vec<WindowInfo>, DesktopError> {
        Ok(self.windows.lock().clone())
    }

    async fn launch(&self, app: AppSpec) -> Result<Pid, DesktopError> {
        self.launched.lock().push(app.executable);
        drop(self.stall.lock().await);
        if let Some(w) = self.on_launch.lock().take() {
            self.windows.lock().push(w);
        }
        Ok(4242)
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            platform: "fake".into(),
            accessibility_tree: true,
            screenshot: false,
            app_launch: true,
            has_display: true,
        }
    }
}

/// A scripted browser: one page text; calls are logged.
pub struct FakeBrowser {
    pub page: Mutex<String>,
    pub calls: Mutex<Vec<String>>,
    pub eval_result: Mutex<Value>,
    /// Where each ref lives (frame / top origin) for `field_target`.
    pub targets: Mutex<std::collections::HashMap<String, builtin_tools::browser::FieldTarget>>,
    /// What reached the page through `fill_secret`.
    pub typed_secrets: Mutex<Vec<String>>,
    /// The browser is a window on this computer's screen.
    pub on_screen: std::sync::atomic::AtomicBool,
    /// An `open` waits for this after it is recorded (a test holds it to keep one in flight).
    pub stall: tokio::sync::Mutex<()>,
}

impl FakeBrowser {
    pub fn new(page: &str) -> Arc<Self> {
        Arc::new(Self {
            page: Mutex::new(page.to_owned()),
            calls: Mutex::new(Vec::new()),
            eval_result: Mutex::new(json!(1)),
            targets: Mutex::new(std::collections::HashMap::new()),
            typed_secrets: Mutex::new(Vec::new()),
            on_screen: std::sync::atomic::AtomicBool::new(false),
            stall: tokio::sync::Mutex::new(()),
        })
    }

    fn rec(&self, s: String) -> Result<String, String> {
        self.calls.lock().push(s);
        Ok("ok".into())
    }
}

#[async_trait]
impl BrowserDriver for FakeBrowser {
    async fn has_payment_form(&self) -> bool {
        false // This fake has no payment controls.
    }
    fn on_desktop(&self) -> bool {
        self.on_screen.load(std::sync::atomic::Ordering::SeqCst)
    }
    fn live_handover(&self) -> bool {
        true
    }
    async fn show_to_owner(&self) -> Result<(), String> {
        Ok(())
    }
    async fn open(&self, url: &str, _profile: Option<&str>) -> Result<String, String> {
        self.rec(format!("open:{url}"))?;
        drop(self.stall.lock().await);
        Ok(self.page.lock().clone())
    }
    async fn snapshot(&self, _i: bool) -> Result<String, String> {
        Ok(self.page.lock().clone())
    }
    async fn click(&self, r: &str) -> Result<String, String> {
        self.rec(format!("click:{r}"))
    }
    async fn fill(&self, r: &str, t: &str) -> Result<String, String> {
        self.rec(format!("fill:{r}:{t}"))
    }
    async fn field_target(&self, r: &str) -> Result<builtin_tools::browser::FieldTarget, String> {
        self.targets
            .lock()
            .get(r)
            .cloned()
            .ok_or_else(|| format!("unknown ref {r}"))
    }
    async fn fill_secret(
        &self,
        r: &str,
        text: &str,
        accept: &(dyn Fn(Option<String>) -> bool + Send + Sync),
    ) -> Result<String, String> {
        let live = self
            .targets
            .lock()
            .get(r)
            .and_then(|t| t.frame_origin.clone());
        if !accept(live) {
            return Err("refused: nothing was typed".into());
        }
        self.calls.lock().push(format!("fill_secret:{r}"));
        self.typed_secrets.lock().push(text.to_owned());
        Ok(format!("filled {r}; shows {text}"))
    }
    async fn select(&self, r: &str, v: &str) -> Result<String, String> {
        self.rec(format!("select:{r}:{v}"))
    }
    async fn press(&self, k: &str) -> Result<String, String> {
        self.rec(format!("press:{k}"))
    }
    async fn scroll(&self, _r: Option<&str>, _dx: f64, _dy: f64) -> Result<String, String> {
        self.rec("scroll".into())
    }
    async fn wait(&self, c: Wait, _t: Option<Duration>) -> Result<String, String> {
        self.rec(format!("wait:{c:?}"))
    }
    async fn back(&self) -> Result<String, String> {
        self.rec("back".into())
    }
    async fn tabs(&self, _s: Option<usize>) -> Result<String, String> {
        self.rec("tabs".into())
    }
    async fn screenshot(
        &self,
        _full: bool,
        _e: Option<&str>,
    ) -> Result<(Vec<u8>, &'static str), String> {
        Err("fake".into())
    }
    async fn eval(&self, js: &str) -> Result<Value, String> {
        self.calls.lock().push(format!("eval:{js}"));
        Ok(self.eval_result.lock().clone())
    }
}

/// Allows everything and remembers the requests.
#[derive(Default)]
pub struct RecordingGate {
    pub requests: Mutex<Vec<GateRequest>>,
    pub deny: Mutex<Option<String>>,
}

impl RecordingGate {
    pub fn denying(tool: &str) -> Arc<Self> {
        let g = Self::default();
        *g.deny.lock() = Some(tool.to_owned());
        Arc::new(g)
    }

    pub fn tools(&self) -> Vec<String> {
        self.requests
            .lock()
            .iter()
            .map(|r| r.tool.clone())
            .collect()
    }
}

#[async_trait]
impl ToolGate for RecordingGate {
    async fn authorize(&self, req: &GateRequest) -> Result<(), String> {
        self.requests.lock().push(req.clone());
        if self.deny.lock().as_deref() == Some(req.tool.as_str()) {
            return Err(format!("permission denied: {} was refused", req.tool));
        }
        Ok(())
    }
}

/// A gate that behaves as if a run-scoped control grant covered every eligible
/// target it is shown, and records what it was shown.
#[derive(Default)]
pub struct CoveringGate {
    pub requests: Mutex<Vec<GateRequest>>,
}

#[async_trait]
impl ToolGate for CoveringGate {
    async fn authorize(&self, req: &GateRequest) -> Result<(), String> {
        self.requests.lock().push(req.clone());
        Ok(())
    }

    async fn authorize_control(
        &self,
        req: &GateRequest,
    ) -> Result<Option<tool_registry::ControlIdentity>, String> {
        self.authorize(req).await?;
        Ok(req
            .control
            .as_ref()
            .filter(|t| t.eligible())
            .map(|t| t.identity.clone()))
    }
}

/// A tool that stores the inputs it was called with.
pub struct CaptureTool {
    spec: ToolSpec,
    pub inputs: Mutex<Vec<Value>>,
}

impl CaptureTool {
    pub fn new(name: &str) -> Arc<Self> {
        Arc::new(Self {
            spec: ToolSpec {
                name: name.into(),
                description: "capture".into(),
                input_schema: json!({"type": "object"}),
                effect: Effect::Write,
                category: PermissionCategory::Fs,
                platforms: vec![Platform::All],

                content: tool_registry::ContentClass::none(),
            },
            inputs: Mutex::new(Vec::new()),
        })
    }
}

#[async_trait]
impl Tool for CaptureTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }
    async fn call(&self, _ctx: &ToolContext, input: Value) -> Result<ToolOutput, ToolError> {
        self.inputs.lock().push(input);
        Ok(ToolOutput::text("captured"))
    }
}
