//! The systemd notify protocol (`sd_notify`) and a watchdog heartbeat.
//!
//! With `WatchdogSec=` in the unit, systemd kills and restarts a service that stops sending
//! `WATCHDOG=1`. Outside systemd (no `NOTIFY_SOCKET`, no `WATCHDOG_USEC`) every call here does
//! nothing, so the daemon runs the same way on Windows, macOS and a plain terminal.

use std::future::Future;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use tokio_util::sync::CancellationToken;

/// Send `state` (`READY=1`, `WATCHDOG=1`, `STOPPING=1`, `STATUS=...`) to systemd, if it listens.
///
/// # Errors
/// The socket named by `NOTIFY_SOCKET` could not be written.
pub fn send(state: &str) -> io::Result<()> {
    match std::env::var("NOTIFY_SOCKET") {
        Ok(socket) if !socket.is_empty() => {
            #[cfg(unix)]
            {
                send_to(&socket, state)
            }
            #[cfg(not(unix))]
            {
                send_to(&socket, state);
                Ok(())
            }
        }
        _ => Ok(()),
    }
}

/// Send `state` to the datagram socket `socket` (a path, or `@name` for an abstract socket).
#[cfg(unix)]
fn send_to(socket: &str, state: &str) -> io::Result<()> {
    use std::os::unix::net::UnixDatagram;
    let sock = UnixDatagram::unbound()?;
    if let Some(name) = socket.strip_prefix('@') {
        #[cfg(target_os = "linux")]
        {
            use std::os::linux::net::SocketAddrExt as _;
            let addr = std::os::unix::net::SocketAddr::from_abstract_name(name.as_bytes())?;
            sock.send_to_addr(state.as_bytes(), &addr)?;
            return Ok(());
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = name;
            return Ok(());
        }
    }
    sock.send_to(state.as_bytes(), socket)?;
    Ok(())
}

#[cfg(not(unix))]
fn send_to(_socket: &str, _state: &str) {}

/// Whether systemd listens for notifications (`NOTIFY_SOCKET` is set). Outside systemd it is not,
/// and everything in this module does nothing.
#[must_use]
pub fn is_enabled() -> bool {
    std::env::var("NOTIFY_SOCKET").is_ok_and(|s| !s.is_empty())
}

/// How often to send `WATCHDOG=1`: a quarter of the time systemd allows (`WATCHDOG_USEC`), so
/// three beats can be missed. `None` when no watchdog is set or it is meant for another process.
#[must_use]
pub fn watchdog_interval() -> Option<Duration> {
    interval_from(
        std::env::var("WATCHDOG_USEC").ok().as_deref(),
        std::env::var("WATCHDOG_PID").ok().as_deref(),
        std::process::id(),
    )
}

fn interval_from(usec: Option<&str>, pid: Option<&str>, own_pid: u32) -> Option<Duration> {
    let usec: u64 = usec?.trim().parse().ok().filter(|u| *u > 0)?;
    if let Some(pid) = pid
        && pid.trim().parse::<u32>().ok() != Some(own_pid)
    {
        return None;
    }
    Some(Duration::from_micros(usec / 4).max(Duration::from_millis(100)))
}

/// How long to wait before the next probe while the daemon is not answering: the next beat must
/// not wait a whole interval after a probe failed, or a few failures in a row eat the watchdog's
/// whole budget.
const RETRY_AFTER_FAILURE: Duration = Duration::from_secs(5);
/// How often the first probe is repeated while the daemon is still starting.
const STARTUP_POLL: Duration = Duration::from_millis(500);

/// Tell systemd the daemon is serving, then keep it from restarting the daemon while it is well.
///
/// * `READY=1` goes out only after `probe` succeeded once, so `Type=notify` (and whatever is
///   ordered after the unit) waits until the daemon answers, not until it is merely running.
///   While it does not, the probe is repeated; systemd's `TimeoutStartSec=` ends a start that
///   never gets there.
/// * With `watchdog` set (the beat interval, see [`watchdog_interval`]) `WATCHDOG=1` follows after
///   every successful probe. A failed probe is retried after a few seconds instead of a whole
///   interval, so a transient failure costs one beat at most and a daemon that stays stuck is
///   still killed by `WatchdogSec=`.
///
/// Does nothing at all, not even the probe, without a `NOTIFY_SOCKET` (outside systemd). Returns
/// when `cancel` fires.
pub async fn supervise_service<F, Fut>(
    watchdog: Option<Duration>,
    cancel: CancellationToken,
    probe: F,
) where
    F: Fn() -> Fut,
    Fut: Future<Output = bool>,
{
    if !is_enabled() {
        return;
    }
    run_service(watchdog, cancel, probe, send).await;
}

async fn run_service<F, Fut, S>(
    watchdog: Option<Duration>,
    cancel: CancellationToken,
    probe: F,
    send: S,
) where
    F: Fn() -> Fut,
    Fut: Future<Output = bool>,
    S: Fn(&str) -> io::Result<()>,
{
    // Nothing is written to the support log from here but fixed phases: an `io::Error` can carry
    // the path of the socket.
    let say = |state: &str| {
        let delivered = send(state).is_ok();
        if !delivered {
            support_logs::tracing::warn!(target: "praxi_support", reason = "component_warning", "systemd notify failed");
        }
        delivered
    };
    let mut wait = Duration::ZERO;
    // Until the daemon answers once there is nothing to report.
    loop {
        if sleep_or_cancelled(&cancel, wait).await {
            return;
        }
        // A READY=1 that was not delivered is tried again: systemd would otherwise time the
        // start out.
        if probe().await && say("READY=1\nSTATUS=serving") {
            READY_SENT.store(true, Ordering::Release);
            support_logs::tracing::info!(target: "praxi_support", phase = "notify_ready");
            break;
        }
        wait = STARTUP_POLL;
    }
    let Some(interval) = watchdog else {
        return;
    };
    support_logs::tracing::info!(
        target: "praxi_support",
        phase = "watchdog_started",
        interval_ms = u64::try_from(interval.as_millis()).unwrap_or(u64::MAX)
    );
    let mut failures = 0u64;
    wait = Duration::ZERO;
    loop {
        if sleep_or_cancelled(&cancel, wait).await {
            return;
        }
        if probe().await {
            if failures > 0 {
                support_logs::tracing::info!(target: "praxi_support", phase = "watchdog_probe_recovered", failures);
                failures = 0;
            }
            let _ = say("WATCHDOG=1");
            wait = interval;
        } else {
            // Log the first failure of a streak only: a hung daemon fails for minutes.
            if failures == 0 {
                support_logs::tracing::warn!(target: "praxi_support", phase = "watchdog_probe_failed", failures = 1u64);
            }
            failures = failures.saturating_add(1);
            wait = RETRY_AFTER_FAILURE.min(interval);
        }
    }
}

/// Set once `READY=1` has been delivered: the start is over, so [`extend_startup`] stops.
static READY_SENT: AtomicBool = AtomicBool::new(false);
/// Work the startup has done so far (see [`note_progress`]).
static PROGRESS: AtomicU64 = AtomicU64::new(0);

/// Say that the startup advanced (a step finished, a migration made progress). While the counter
/// moves, [`extend_startup`] keeps asking systemd for more time; when it stops, the start is
/// left to fail.
pub fn note_progress() {
    PROGRESS.fetch_add(1, Ordering::Relaxed);
}

/// How [`extend_startup`] asks systemd for time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StartupExtension {
    /// How often progress is checked and, if there was some, more time requested.
    pub every: Duration,
    /// The time requested each round (`EXTEND_TIMEOUT_USEC=`), counted from the request. Must be
    /// longer than `every`, or the deadline would pass between two requests.
    pub extend_for: Duration,
    /// No progress for this long: stop asking, so systemd's timeout ends the start. It is the
    /// longest a single step may go without [`note_progress`] or a tick of the caller's counter.
    pub stall_limit: Duration,
    /// The longest a start may be extended in total, progress or not.
    pub hard_cap: Duration,
}

impl Default for StartupExtension {
    fn default() -> Self {
        Self {
            every: Duration::from_secs(15),
            extend_for: Duration::from_secs(90),
            stall_limit: Duration::from_secs(180),
            hard_cap: Duration::from_secs(60 * 60),
        }
    }
}

/// Why [`run_extension`] stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Outcome {
    /// The daemon said it is ready (or the process is stopping).
    Done,
    /// Nothing advanced for [`StartupExtension::stall_limit`].
    Stalled,
    /// [`StartupExtension::hard_cap`] was reached.
    CapReached,
}

/// Keep systemd from timing the start out while the startup really advances.
///
/// `Type=notify` gives a start `TimeoutStartSec=` to send `READY=1`. A database migration of a
/// big install can take longer, and a fixed timeout big enough for it would also leave a start
/// that hangs for just as long. So this runs on a thread of its own from the first moment of
/// `serve` (before migrations: a blocked main thread cannot extend anything) and sends
/// `EXTEND_TIMEOUT_USEC=` every [`StartupExtension::every`] for as long as progress is made:
/// `progress` is a counter the caller advances (it is added to [`note_progress`]'s). It stops at
/// `READY=1`, and also, on purpose, when
///
/// * nothing advanced for [`StartupExtension::stall_limit`]: it writes a support-log warning and
///   `STATUS=`, stops asking, and systemd kills the start when the last extension runs out;
/// * [`StartupExtension::hard_cap`] is reached: same.
///
/// Does nothing without a `NOTIFY_SOCKET` (outside systemd).
pub fn extend_startup<P>(config: StartupExtension, progress: P)
where
    P: Fn() -> u64 + Send + 'static,
{
    if !is_enabled() {
        return;
    }
    let spawned = std::thread::Builder::new()
        .name("startup-extend".into())
        .spawn(move || {
            let outcome = run_extension(
                config,
                || progress().wrapping_add(PROGRESS.load(Ordering::Relaxed)),
                send,
                &READY_SENT,
            );
            log_outcome(outcome);
        });
    if spawned.is_err() {
        support_logs::tracing::warn!(target: "praxi_support", reason = "component_warning", "could not start the startup timeout extension");
    }
}

fn log_outcome(outcome: Outcome) {
    match outcome {
        Outcome::Done => {}
        Outcome::Stalled => {
            support_logs::tracing::warn!(target: "praxi_support", reason = "component_warning", phase = "startup_stalled", "startup made no progress: the start is no longer extended and systemd will time it out");
        }
        Outcome::CapReached => {
            support_logs::tracing::warn!(target: "praxi_support", reason = "component_warning", phase = "startup_too_long", "startup is taking too long: the start is no longer extended and systemd will time it out");
        }
    }
}

/// The loop of [`extend_startup`], on the calling thread, with the clock-independent parts
/// injected. Returns when `stop` is set or the start is no longer extended.
fn run_extension(
    config: StartupExtension,
    progress: impl Fn() -> u64,
    send: impl Fn(&str) -> io::Result<()>,
    stop: &AtomicBool,
) -> Outcome {
    let began = Instant::now();
    let mut last = progress();
    let mut last_change = Instant::now();
    let usec = u64::try_from(config.extend_for.as_micros()).unwrap_or(u64::MAX);
    let tick = config.every.min(Duration::from_millis(250));
    let mut next = Instant::now();
    loop {
        if stop.load(Ordering::Acquire) {
            return Outcome::Done;
        }
        let now = Instant::now();
        if now >= next {
            let seen = progress();
            if seen != last {
                last = seen;
                last_change = now;
            }
            if now.duration_since(began) >= config.hard_cap {
                let _ = send("STATUS=starting: taking too long, giving up");
                return Outcome::CapReached;
            }
            if now.duration_since(last_change) >= config.stall_limit {
                let _ = send("STATUS=starting: no progress, giving up");
                return Outcome::Stalled;
            }
            // A failed send is tried again next round: it costs nothing to ask twice.
            let _ = send(&format!(
                "EXTEND_TIMEOUT_USEC={usec}\nSTATUS=starting: preparing the database and components"
            ));
            next = now + config.every;
        }
        std::thread::sleep(tick.min(next.saturating_duration_since(Instant::now())));
    }
}

/// Wait `wait`; `true` when `cancel` fired first.
async fn sleep_or_cancelled(cancel: &CancellationToken, wait: Duration) -> bool {
    tokio::select! {
        () = cancel.cancelled() => true,
        () = tokio::time::sleep(wait) => cancel.is_cancelled(),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::net::UnixDatagram;

    use super::*;

    #[test]
    fn the_interval_is_a_quarter_of_the_watchdog_time() {
        assert_eq!(
            interval_from(Some("180000000"), None, 7),
            Some(Duration::from_secs(45))
        );
        assert_eq!(interval_from(None, None, 7), None);
        assert_eq!(interval_from(Some("0"), None, 7), None);
        assert_eq!(interval_from(Some("soon"), None, 7), None);
    }

    #[test]
    fn a_watchdog_meant_for_another_process_is_ignored() {
        assert!(interval_from(Some("3000000"), Some("7"), 7).is_some());
        assert_eq!(interval_from(Some("3000000"), Some("8"), 7), None);
    }

    #[test]
    fn a_message_reaches_the_notify_socket() {
        let dir = std::env::temp_dir().join(format!("liveness-notify-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("notify.sock");
        let server = UnixDatagram::bind(&path).unwrap();
        send_to(path.to_str().unwrap(), "READY=1").unwrap();
        let mut buf = [0u8; 64];
        let n = server.recv(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"READY=1");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_abstract_socket_name_is_understood() {
        use std::os::linux::net::SocketAddrExt as _;
        let name = format!("liveness-test-{}", std::process::id());
        let addr = std::os::unix::net::SocketAddr::from_abstract_name(name.as_bytes()).unwrap();
        let server = UnixDatagram::bind_addr(&addr).unwrap();
        send_to(&format!("@{name}"), "WATCHDOG=1").unwrap();
        let mut buf = [0u8; 64];
        let n = server.recv(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"WATCHDOG=1");
    }

    type Sent = std::sync::Arc<parking_lot::Mutex<Vec<(Duration, String)>>>;

    /// Run the supervision on a paused clock against a scripted probe (`true` = answers), for
    /// `for_how_long`, and say what was sent when.
    async fn run_scripted(
        watchdog: Option<Duration>,
        answers: impl Fn(Duration) -> bool + Send + 'static,
        for_how_long: Duration,
    ) -> Vec<(Duration, String)> {
        let started = tokio::time::Instant::now();
        let sent: Sent = Sent::default();
        let log = std::sync::Arc::clone(&sent);
        let cancel = CancellationToken::new();
        let task = tokio::spawn({
            let cancel = cancel.clone();
            async move {
                run_service(
                    watchdog,
                    cancel,
                    move || {
                        let up = answers(started.elapsed());
                        async move { up }
                    },
                    move |state: &str| {
                        log.lock().push((started.elapsed(), state.to_owned()));
                        Ok(())
                    },
                )
                .await;
            }
        });
        tokio::time::sleep(for_how_long).await;
        cancel.cancel();
        task.await.unwrap();
        // (a statement of its own: the guard would otherwise live to the end of the block)
        #[allow(clippy::let_and_return)]
        let all = sent.lock().clone();
        all
    }

    fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    #[tokio::test(start_paused = true)]
    async fn ready_is_sent_only_once_the_daemon_answers() {
        // The daemon starts answering after 40 s (a slow migration, say).
        let sent = run_scripted(None, |t| t >= secs(40), secs(60)).await;
        assert_eq!(sent.len(), 1, "{sent:?}");
        assert_eq!(sent[0].1, "READY=1\nSTATUS=serving");
        assert!(sent[0].0 >= secs(40) && sent[0].0 < secs(41), "{sent:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn nothing_is_sent_while_the_daemon_never_answers() {
        let sent = run_scripted(Some(secs(45)), |_| false, secs(600)).await;
        assert!(sent.is_empty(), "no READY=1, no WATCHDOG=1: {sent:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn the_watchdog_beats_after_ready_and_each_beat_is_a_successful_probe() {
        let sent = run_scripted(Some(secs(45)), |_| true, secs(100)).await;
        let states: Vec<&str> = sent.iter().map(|(_, s)| s.as_str()).collect();
        assert_eq!(
            states,
            vec![
                "READY=1\nSTATUS=serving",
                "WATCHDOG=1",
                "WATCHDOG=1",
                "WATCHDOG=1"
            ]
        );
        // One beat right after ready, then every interval.
        let spacing = sent[2].0.saturating_sub(sent[1].0);
        assert!(spacing >= secs(45) && spacing < secs(46), "{sent:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_few_failed_probes_do_not_starve_the_watchdog() {
        // WatchdogSec=180 (interval 45 s). The daemon answers, then does not for a minute (40 s to
        // 100 s): the probes at 45 s and every retry after it fail.
        let sent = run_scripted(
            Some(secs(45)),
            |t| !(secs(40)..secs(100)).contains(&t),
            secs(200),
        )
        .await;
        let beats: Vec<Duration> = sent
            .iter()
            .filter(|(_, s)| s == "WATCHDOG=1")
            .map(|(t, _)| *t)
            .collect();
        // The silence stays far inside the 180 s systemd allows, however many probes failed in it
        // (with a whole interval between probes, two failures alone would have used 135 s).
        let gaps: Vec<Duration> = beats
            .windows(2)
            .map(|w| w[1].saturating_sub(w[0]))
            .collect();
        assert!(gaps.iter().all(|g| *g < secs(120)), "{beats:?} {gaps:?}");
        // And it recovered: a beat follows the hiccup within the retry delay.
        assert!(
            beats.iter().any(|t| *t >= secs(100) && *t < secs(106)),
            "{beats:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_stuck_daemon_stops_the_beats() {
        let sent = run_scripted(Some(secs(45)), |t| t < secs(10), secs(500)).await;
        let last_beat = sent.iter().map(|(t, _)| *t).max().unwrap();
        assert!(last_beat < secs(10), "{sent:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn without_a_watchdog_only_ready_is_sent() {
        let sent = run_scripted(None, |_| true, secs(500)).await;
        assert_eq!(sent.len(), 1, "{sent:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_failing_socket_is_retried_until_ready_gets_through() {
        let attempts = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
        let counted = std::sync::Arc::clone(&attempts);
        let cancel = CancellationToken::new();
        let task = tokio::spawn({
            let cancel = cancel.clone();
            async move {
                run_service(
                    None,
                    cancel,
                    || async { true },
                    move |_: &str| {
                        if counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst) < 2 {
                            Err(io::Error::other("no socket"))
                        } else {
                            Ok(())
                        }
                    },
                )
                .await;
            }
        });
        tokio::time::timeout(secs(30), task).await.unwrap().unwrap();
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn without_a_notify_socket_nothing_runs_not_even_the_probe() {
        // The test binary is not started by systemd.
        assert!(!is_enabled(), "NOTIFY_SOCKET must not be set for the tests");
        let probes = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
        let counted = std::sync::Arc::clone(&probes);
        supervise_service(Some(secs(1)), CancellationToken::new(), move || {
            counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            async { true }
        })
        .await;
        assert_eq!(probes.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    type Messages = std::sync::Arc<parking_lot::Mutex<Vec<String>>>;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    fn quick(stall_ms: u64, cap_ms: u64) -> StartupExtension {
        StartupExtension {
            every: ms(20),
            extend_for: ms(200),
            stall_limit: ms(stall_ms),
            hard_cap: ms(cap_ms),
        }
    }

    /// Run the extension on this thread; `advance` is called every 10 ms with the time since the
    /// start and says whether the work moved. `stop_after` (if any) sets the stop flag.
    fn extend(
        config: StartupExtension,
        advance: impl Fn(Duration) -> bool + Send + Sync + 'static,
        stop_after: Option<Duration>,
    ) -> (Outcome, Vec<String>) {
        let messages: Messages = Messages::default();
        let log = std::sync::Arc::clone(&messages);
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let counter = std::sync::Arc::new(AtomicU64::new(0));
        let started = Instant::now();
        // The "work": a thread that advances the counter while `advance` says so.
        let worker = std::thread::spawn({
            let (stop, counter) = (
                std::sync::Arc::clone(&stop),
                std::sync::Arc::clone(&counter),
            );
            move || {
                while !stop.load(Ordering::Acquire) {
                    let t = started.elapsed();
                    if stop_after.is_some_and(|after| t >= after) {
                        stop.store(true, Ordering::Release);
                    }
                    if advance(t) {
                        counter.fetch_add(1, Ordering::Relaxed);
                    }
                    std::thread::sleep(ms(10));
                }
            }
        });
        let outcome = run_extension(
            config,
            || counter.load(Ordering::Relaxed),
            move |m: &str| {
                log.lock().push(m.to_owned());
                Ok(())
            },
            &stop,
        );
        stop.store(true, Ordering::Release);
        worker.join().unwrap();
        let sent = messages.lock().clone();
        (outcome, sent)
    }

    fn extends(sent: &[String]) -> usize {
        sent.iter()
            .filter(|m| m.starts_with("EXTEND_TIMEOUT_USEC=200000\n"))
            .count()
    }

    #[test]
    fn a_start_that_keeps_advancing_is_extended_until_ready() {
        // Progress all along (a long migration), ready after 400 ms: many extensions, then done.
        let (outcome, sent) = extend(quick(150, 60_000), |_| true, Some(ms(400)));
        assert_eq!(outcome, Outcome::Done);
        assert!(extends(&sent) >= 10, "{sent:?}");
        // The first request goes out at once, not after an interval: a blocked main thread would
        // otherwise run out of its first timeout unannounced.
        assert!(sent[0].starts_with("EXTEND_TIMEOUT_USEC="), "{sent:?}");
    }

    #[test]
    fn a_start_that_stops_advancing_is_no_longer_extended() {
        // Progress for 200 ms, then nothing, ready never: the extension stops on its own.
        let began = Instant::now();
        let (outcome, sent) = extend(quick(300, 60_000), |t| t < ms(200), None);
        assert_eq!(outcome, Outcome::Stalled);
        assert!(began.elapsed() < ms(2000), "{:?}", began.elapsed());
        let last = sent.last().unwrap();
        assert!(
            last.starts_with("STATUS=") && last.contains("no progress"),
            "{sent:?}"
        );
        // Nothing was requested after the stall was seen: the last extension simply runs out.
        assert!(extends(&sent) >= 5, "{sent:?}");
        assert_eq!(extends(&sent), sent.len() - 1, "{sent:?}");
    }

    #[test]
    fn the_hard_cap_ends_the_extension_even_with_progress() {
        let (outcome, sent) = extend(quick(10_000, 300), |_| true, None);
        assert_eq!(outcome, Outcome::CapReached);
        assert!(sent.last().unwrap().contains("taking too long"), "{sent:?}");
    }

    #[test]
    fn a_stuck_start_gets_no_extension_after_the_stall_limit() {
        // No progress at all: it is still extended for the stall limit (a step that is slow to
        // report), never beyond.
        let (outcome, sent) = extend(quick(100, 60_000), |_| false, None);
        assert_eq!(outcome, Outcome::Stalled);
        assert!(extends(&sent) <= 8, "{sent:?}");
    }

    #[test]
    fn the_request_outlasts_the_interval() {
        let config = StartupExtension::default();
        assert!(config.extend_for > config.every * 3);
        assert!(config.stall_limit >= config.extend_for);
        assert!(config.hard_cap > config.stall_limit);
    }

    #[tokio::test(start_paused = true)]
    async fn ready_stops_the_extension_for_the_real_flag() {
        // `READY=1` being delivered is what sets the flag the production thread watches.
        READY_SENT.store(false, Ordering::Release);
        let sent = run_scripted(None, |_| true, secs(5)).await;
        assert!(sent[0].1.starts_with("READY=1"));
        assert!(READY_SENT.load(Ordering::Acquire));
        READY_SENT.store(false, Ordering::Release);
    }
}
