//! The daemon's side of a `Type=notify` systemd unit: readiness and a watchdog heartbeat that only
//! go out while the daemon is really up.
//!
//! Neither is "the process runs" or "the runtime still ticks": both read the daemon's own
//! `GET /v1/health` over the loopback and look into the answer.
//!
//! * `READY=1` waits until the answer says startup is over (`startup` is not `starting`, so the
//!   migrations and the components behind the HTTP server are done), however long that took.
//!   `degraded` counts as over: the daemon serves, and restarting it would not help.
//! * `WATCHDOG=1` goes on while the answer is a 200 and `background.status` is not `degraded`.
//!   A daemon whose HTTP stack, runtime or state lock gets stuck stops beating, and so does one
//!   whose supervised loops (scheduler, missions) were given up on after crashing too often and
//!   stay down until a restart: systemd (`WatchdogSec=`) restarts either.
//!
//! Outside systemd it does nothing.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_util::sync::CancellationToken;

/// How long one probe may take before it counts as failed.
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// The health answer is a small JSON object; anything larger is not ours.
const MAX_ANSWER: u64 = 64 * 1024;

/// `GET /v1/health` on `addr`: the parsed body of a 200 answer within `limit`, else `None`
/// (nobody listening, no answer, an error status or a body that is not JSON).
async fn fetch_health(addr: SocketAddr, limit: Duration) -> Option<Value> {
    let probe = async {
        let mut stream = TcpStream::connect(addr).await.ok()?;
        let request = format!(
            "GET /v1/health HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\n\r\n",
            addr.port()
        );
        stream.write_all(request.as_bytes()).await.ok()?;
        // `Connection: close`: the answer ends when the daemon closes the connection.
        let mut answer = Vec::new();
        stream
            .take(MAX_ANSWER)
            .read_to_end(&mut answer)
            .await
            .ok()?;
        if !answer.starts_with(b"HTTP/1.1 200") {
            return None;
        }
        let body = answer.windows(4).position(|w| w == b"\r\n\r\n")? + 4;
        serde_json::from_slice(&answer[body..]).ok()
    };
    tokio::time::timeout(limit, probe).await.ok().flatten()
}

/// The daemon is up: no supervised loop was given up on.
fn is_alive(health: &Value) -> bool {
    // An answer without `background` (not this daemon's shape) is not a reason to kill it.
    health["background"]["status"]
        .as_str()
        .is_none_or(|status| status != "degraded")
}

/// Startup is over, so the unit can be called active. Without a `startup` field the answer is
/// not this daemon's shape, and not ready.
fn is_started(health: &Value) -> bool {
    health["startup"]
        .as_str()
        .is_some_and(|startup| startup != "starting")
}

/// One probe for the whole life of the unit: it asks for "started and alive" until that holds
/// once (`READY=1` follows), and for "alive" after.
pub(crate) async fn probe(addr: SocketAddr, limit: Duration, started: &AtomicBool) -> bool {
    let Some(health) = fetch_health(addr, limit).await else {
        return false;
    };
    if !started.load(Ordering::Acquire) {
        if !is_started(&health) {
            // The daemon answers and bounds this phase itself (`STARTUP_TIMEOUT`, then it is
            // `degraded`, which counts as started), so the start is advancing: keep systemd from
            // timing it out while components start, which is quiet for the startup extension.
            liveness::notify::note_progress();
            return false;
        }
        started.store(true, Ordering::Release);
    }
    is_alive(&health)
}

/// Start the systemd side of the daemon: `READY=1` once its own `GET /v1/health` says startup is
/// over and, when the unit has `WatchdogSec=`, a heartbeat that goes on only while it keeps
/// answering with its loops alive. Returns at once; the task ends with `cancel`. Without a
/// `NOTIFY_SOCKET` (not started by systemd) nothing is spawned.
pub(crate) fn start(addr: SocketAddr, cancel: CancellationToken) {
    if !liveness::notify::is_enabled() {
        return;
    }
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        return;
    };
    let started = std::sync::Arc::new(AtomicBool::new(false));
    runtime.spawn(liveness::notify::supervise_service(
        liveness::notify::watchdog_interval(),
        cancel,
        move || {
            let started = std::sync::Arc::clone(&started);
            async move { probe(addr, PROBE_TIMEOUT, &started).await }
        },
    ));
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn canned(reply: &'static [u8], answer: bool) -> SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut s, _)) = listener.accept().await else {
                    return;
                };
                tokio::spawn(async move {
                    let mut buf = [0u8; 256];
                    let _ = s.read(&mut buf).await;
                    if answer {
                        let _ = s.write_all(reply).await;
                        let _ = s.shutdown().await;
                    } else {
                        // A hung daemon: the connection is open and nothing comes back.
                        tokio::time::sleep(Duration::from_secs(30)).await;
                    }
                });
            }
        });
        addr
    }

    /// A 200 answer with `body` as JSON.
    async fn health(body: &str) -> SocketAddr {
        let reply = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
            body.len()
        );
        canned(Box::leak(reply.into_boxed_str()).as_bytes(), true).await
    }

    const UP: &str =
        r#"{"status":"ok","startup":"ready","components_ready":true,"background":{"status":"ok"}}"#;
    const LIMIT: Duration = Duration::from_secs(2);

    /// What the unit sees as a watchdog beat, once started.
    async fn beat(addr: SocketAddr, limit: Duration) -> bool {
        probe(addr, limit, &AtomicBool::new(true)).await
    }

    /// What the unit sees before `READY=1`.
    async fn ready(addr: SocketAddr, limit: Duration) -> bool {
        probe(addr, limit, &AtomicBool::new(false)).await
    }

    #[tokio::test]
    async fn a_daemon_that_is_up_is_alive_and_ready() {
        let addr = health(UP).await;
        assert!(beat(addr, LIMIT).await);
        assert!(ready(addr, LIMIT).await);
    }

    #[tokio::test]
    async fn a_daemon_whose_loops_were_given_up_on_stops_beating() {
        let addr = health(
            r#"{"status":"ok","startup":"ready","components_ready":true,"background":{"status":"degraded"}}"#,
        )
        .await;
        assert!(!beat(addr, LIMIT).await);
        assert!(!ready(addr, LIMIT).await);
    }

    #[tokio::test]
    async fn readiness_waits_for_startup_to_finish() {
        let starting = health(
            r#"{"status":"ok","startup":"starting","components_ready":false,"background":{"status":"ok"}}"#,
        )
        .await;
        assert!(!ready(starting, LIMIT).await);
        // Once started, the same answer is not a reason to stop beating (startup never goes back,
        // but the probe must not depend on it).
        assert!(beat(starting, LIMIT).await);
        // A startup that finished with a failed component is over too: it serves.
        let degraded = health(
            r#"{"status":"ok","startup":"degraded","components_ready":false,"background":{"status":"ok"}}"#,
        )
        .await;
        assert!(ready(degraded, LIMIT).await);
    }

    #[tokio::test]
    async fn the_probe_remembers_that_startup_was_over() {
        let started = AtomicBool::new(false);
        let up = health(UP).await;
        assert!(probe(up, LIMIT, &started).await);
        assert!(started.load(Ordering::Acquire));
        // Later answers only have to be alive.
        let starting = health(r#"{"startup":"starting","background":{"status":"ok"}}"#).await;
        assert!(probe(starting, LIMIT, &started).await);
    }

    #[tokio::test]
    async fn an_answer_that_is_not_json_is_not_alive() {
        let addr = canned(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok", true).await;
        assert!(!beat(addr, LIMIT).await);
        assert!(!ready(addr, LIMIT).await);
    }

    #[tokio::test]
    async fn an_error_reply_is_not_alive() {
        let addr = canned(
            b"HTTP/1.1 500 Internal Server Error\r\n\r\n{\"startup\":\"ready\"}",
            true,
        )
        .await;
        assert!(!beat(addr, LIMIT).await);
        assert!(!ready(addr, LIMIT).await);
    }

    #[tokio::test]
    async fn a_daemon_that_never_answers_is_not_alive() {
        let addr = canned(b"", false).await;
        assert!(!beat(addr, Duration::from_millis(200)).await);
    }

    #[tokio::test]
    async fn a_port_that_is_bound_but_not_served_yet_is_not_ready() {
        // The daemon binds the port first and starts serving later: the kernel completes the
        // connection, and the request sits unanswered. READY=1 must wait for the answer.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        assert!(!ready(addr, Duration::from_millis(200)).await);
        tokio::spawn(async move {
            loop {
                let Ok((mut s, _)) = listener.accept().await else {
                    return;
                };
                tokio::spawn(async move {
                    let mut buf = [0u8; 256];
                    let _ = s.read(&mut buf).await;
                    let body = UP;
                    let reply = format!(
                        "HTTP/1.1 200 OK\r\ncontent-length: {}\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = s.write_all(reply.as_bytes()).await;
                    let _ = s.shutdown().await;
                });
            }
        });
        assert!(ready(addr, LIMIT).await);
    }

    #[tokio::test]
    async fn nobody_listening_is_not_alive() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        assert!(!beat(addr, LIMIT).await);
    }
}
