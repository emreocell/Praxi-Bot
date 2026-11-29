//! The replayer's own browser and desktop steps against a page held for the owner (a mission's
//! CAPTCHA, `HandoverHub::park`). They take the same passes as the browser and desktop tools,
//! on the process-wide hub the daemon uses: a step of a held bot (or, for a page on the screen,
//! any desktop step) is refused before it reaches the page, and a hold waits for a step already
//! in flight. A binary of its own, because a page held on the screen locks the desktop for the
//! whole process.

#[allow(dead_code, clippy::unnecessary_wraps)]
#[path = "../src/testkit.rs"]
mod testkit;

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use builtin_tools::{ControlRequest, DesktopControlGate, HandoverKind, handover_hub};
use desktop_api::DesktopBackend;
use testkit::{FakeBrowser, FakeDesktop, RecordingGate, window};
use tool_registry::ToolRegistry;
use workflow_replay::{
    BrowserAction, BrowserActionKind, DesktopAction, DesktopActionKind, Handles, Launch, Navigate,
    ReplayOptions, ReplayReport, Replayer, Step, SuccessCheck, WaitFor, Workflow,
};

const PAGE: &str = "# page https://shop.example/\n[e1] button \"Buy\"\n";

/// The tests share the process-wide hub and its one screen: one at a time.
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Admits every action and hands the replayer its desktop.
struct Screen(Arc<FakeDesktop>);

#[async_trait::async_trait]
impl DesktopControlGate for Screen {
    fn desktop_for_run(&self, _: &str) -> Option<Arc<dyn DesktopBackend>> {
        Some(self.0.clone())
    }
    async fn before_action(&self, _: &ControlRequest) -> Result<(), String> {
        Ok(())
    }
}

fn replayer(
    bot: &str,
    browser: Option<&Arc<FakeBrowser>>,
    desktop: Option<&Arc<FakeDesktop>>,
) -> Replayer {
    let mut opts = ReplayOptions::instant();
    opts.run_id = format!("run-replay-{bot}");
    opts.bot_id = Some(bot.to_owned());
    if let Some(d) = desktop {
        opts.control = Some(Arc::new(Screen(Arc::clone(d))));
    }
    Replayer::new(
        Handles {
            desktop: desktop.map(|d| Arc::clone(d) as Arc<dyn DesktopBackend>),
            browser: browser.map(|b| Arc::clone(b) as Arc<dyn builtin_tools::BrowserDriver>),
            tools: ToolRegistry::new(),
        },
        opts,
    )
}

fn flow(steps: Vec<Step>, check: Option<SuccessCheck>) -> Workflow {
    let mut w = Workflow::new("flow");
    w.steps = steps;
    w.success_check = check;
    w
}

async fn replay(rp: &Replayer, wf: &Workflow) -> ReplayReport {
    rp.replay(wf, &serde_json::Map::new(), &RecordingGate::default())
        .await
        .unwrap()
}

/// Why the replay stopped (empty when it completed).
fn stopped_because(report: &ReplayReport) -> String {
    report
        .handover()
        .map(|h| h.reason.detail().to_owned())
        .unwrap_or_default()
}

fn navigate() -> Step {
    Step::Navigate(Navigate {
        url: "https://shop.example/".into(),
        profile: None,
    })
}

fn launch() -> Step {
    Step::Launch(Launch {
        executable: "notepad.exe".into(),
        args: Vec::new(),
    })
}

fn wait_for(window: Option<&str>, text: Option<&str>) -> Step {
    Step::WaitFor(WaitFor {
        window_title_pattern: window.map(str::to_owned),
        text: text.map(str::to_owned),
        selector: None,
        idle: false,
        timeout_secs: Some(1),
    })
}

/// Hold a page of `bot` for the owner, as a mission session does; `on_screen`: its browser is a
/// window on this computer's screen. Returns the call id to release.
async fn hold(bot: &str, on_screen: bool) -> String {
    let page = FakeBrowser::new("checkbox \"I'm not a robot\"");
    page.on_screen.store(on_screen, Ordering::SeqCst);
    let (run, call) = (format!("run-hold-{bot}"), format!("call-hold-{bot}"));
    handover_hub().arm(
        &run,
        page,
        HandoverKind::Captcha,
        "https://shop.example:443",
        "checkbox \"I'm not a robot\"",
    );
    assert!(
        handover_hub()
            .park(&run, &call, bot)
            .await
            .unwrap()
            .commit()
    );
    call
}

/// Wait until `seen` holds (the replay reached its backend).
async fn until(seen: impl Fn() -> bool) {
    for _ in 0..500 {
        if seen() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the replay never reached its backend");
}

#[tokio::test]
async fn a_held_bot_browser_refuses_every_replayed_browser_step_before_it_reaches_the_page() {
    let _one = SERIAL.lock().await;
    let call = hold("bot-b1", false).await;
    let browser = FakeBrowser::new(PAGE);
    let back = Step::BrowserAction(BrowserAction {
        url_pattern: None,
        target: None,
        action: BrowserActionKind::Back,
        value: None,
        secret: None,
    });
    let check = SuccessCheck::BrowserText {
        contains: "Buy".into(),
    };
    for wf in [
        flow(vec![navigate()], None),
        flow(vec![back], None),
        flow(vec![wait_for(None, Some("Buy"))], None),
        flow(Vec::new(), Some(check)),
    ] {
        let report = replay(&replayer("bot-b1", Some(&browser), None), &wf).await;
        assert!(!report.is_completed(), "{:?}", wf.steps);
        let why = stopped_because(&report);
        assert!(why.contains("held for the owner"), "{why}");
    }
    assert!(
        browser.calls.lock().is_empty(),
        "{:?}",
        browser.calls.lock()
    );
    // Another bot's browser is not affected.
    let other = FakeBrowser::new(PAGE);
    let wf = flow(vec![navigate()], None);
    assert!(
        replay(&replayer("bot-b2", Some(&other), None), &wf)
            .await
            .is_completed()
    );
    // Let go of: the bot replays again.
    assert!(handover_hub().release_parked(&call));
    assert!(
        replay(&replayer("bot-b1", Some(&browser), None), &wf)
            .await
            .is_completed()
    );
}

#[tokio::test]
async fn a_hold_waits_for_a_replayed_browser_step_in_flight_and_the_next_one_is_refused() {
    let _one = SERIAL.lock().await;
    let browser = FakeBrowser::new(PAGE);
    let stall = browser.stall.lock().await;
    let rp = replayer("bot-b3", Some(&browser), None);
    let wf = flow(vec![navigate(), navigate()], None);
    let running = tokio::spawn(async move { replay(&rp, &wf).await });
    until(|| browser.calls.lock().len() == 1).await;
    handover_hub().arm(
        "run-hold-bot-b3",
        FakeBrowser::new(PAGE),
        HandoverKind::Captcha,
        "https://shop.example:443",
        "x",
    );
    let mut parking =
        Box::pin(handover_hub().park("run-hold-bot-b3", "call-hold-bot-b3", "bot-b3"));
    assert!(
        tokio::time::timeout(Duration::from_millis(100), &mut parking)
            .await
            .is_err(),
        "the hold waits for the page load in flight"
    );
    assert!(!handover_hub().browser_locked("bot-b3"));
    drop(stall);
    assert!(parking.await.unwrap().commit());
    // The first step ended before the hold; the second finds the browser held.
    let report = running.await.unwrap();
    assert_eq!(report.steps_replayed, 1);
    assert!(stopped_because(&report).contains("held for the owner"));
    assert_eq!(browser.calls.lock().len(), 1);
    assert!(handover_hub().release_parked("call-hold-bot-b3"));
}

#[tokio::test]
async fn a_page_held_on_the_screen_refuses_every_replayed_desktop_step_of_any_bot() {
    let _one = SERIAL.lock().await;
    let call = hold("bot-d1", true).await;
    let desktop = FakeDesktop::new(vec![window(1, "Untitled - Notepad")], Vec::new());
    let key = Step::DesktopAction(DesktopAction {
        app: None,
        window_title_pattern: None,
        target: None,
        action: DesktopActionKind::Key,
        value: Some("ctrl+s".into()),
        method: None,
        secret: None,
    });
    let check = SuccessCheck::WindowTitle {
        pattern: "*Notepad*".into(),
    };
    for wf in [
        flow(vec![launch()], None),
        flow(vec![key], None),
        flow(vec![wait_for(Some("*Notepad*"), None)], None),
        flow(Vec::new(), Some(check)),
    ] {
        // Another bot's replay: the screen is held for every bot.
        let report = replay(&replayer("bot-d2", None, Some(&desktop)), &wf).await;
        assert!(!report.is_completed(), "{:?}", wf.steps);
        let why = stopped_because(&report);
        assert!(why.contains("screen is held for the owner"), "{why}");
    }
    assert!(desktop.launched.lock().is_empty());
    assert!(desktop.actions.lock().is_empty());
    assert!(handover_hub().release_parked(&call));
    let wf = flow(vec![launch()], None);
    assert!(
        replay(&replayer("bot-d2", None, Some(&desktop)), &wf)
            .await
            .is_completed()
    );
}

#[tokio::test]
async fn a_hold_on_the_screen_waits_for_a_replayed_desktop_step_in_flight() {
    let _one = SERIAL.lock().await;
    let desktop = FakeDesktop::new(Vec::new(), Vec::new());
    let stall = desktop.stall.lock().await;
    let rp = replayer("bot-d3", None, Some(&desktop));
    let wf = flow(vec![launch(), launch()], None);
    let running = tokio::spawn(async move { replay(&rp, &wf).await });
    until(|| desktop.launched.lock().len() == 1).await;
    let page = FakeBrowser::new(PAGE);
    page.on_screen.store(true, Ordering::SeqCst);
    handover_hub().arm(
        "run-hold-bot-d4",
        page,
        HandoverKind::Captcha,
        "https://shop.example:443",
        "x",
    );
    // A page of ANOTHER bot, on this screen.
    let mut parking =
        Box::pin(handover_hub().park("run-hold-bot-d4", "call-hold-bot-d4", "bot-d4"));
    assert!(
        tokio::time::timeout(Duration::from_millis(100), &mut parking)
            .await
            .is_err(),
        "the hold waits for the launch in flight"
    );
    assert!(!handover_hub().page_held_on_desktop());
    drop(stall);
    assert!(parking.await.unwrap().commit());
    let report = running.await.unwrap();
    assert_eq!(report.steps_replayed, 1);
    assert!(stopped_because(&report).contains("screen is held for the owner"));
    assert_eq!(desktop.launched.lock().len(), 1);
    assert!(handover_hub().release_parked("call-hold-bot-d4"));
}
