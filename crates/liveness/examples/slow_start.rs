//! A stand-in for a daemon with a slow start, for `scripts/linux/tests/test-systemd-startup.sh`
//! (real systemd, `Type=notify`): it does what `bot serve` does around a long database migration
//! and nothing else.
//!
//! `slow_start <work-secs> <progress-secs> [extend|no-extend]`
//!
//! * "works" for `work-secs` before it can answer, advancing a progress counter for the first
//!   `progress-secs` of it (a migration that is stuck after that, if `progress-secs` is shorter);
//! * `extend` (default) runs the same startup extension as the daemon (from the first moment,
//!   before the work), with intervals scaled down so the test takes seconds;
//! * then sends `READY=1` the way the daemon's supervision does, stays up for a second, exits 0.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use liveness::notify::{StartupExtension, extend_startup, supervise_service};
use tokio_util::sync::CancellationToken;

fn main() {
    let mut args = std::env::args().skip(1);
    let secs =
        |arg: Option<String>| Duration::from_secs(arg.and_then(|a| a.parse().ok()).unwrap_or(0));
    let work = secs(args.next());
    let progress_for = secs(args.next());
    let extend = args.next().is_none_or(|a| a != "no-extend");

    let counter = Arc::new(AtomicU64::new(0));
    if extend {
        let seen = Arc::clone(&counter);
        extend_startup(
            StartupExtension {
                every: Duration::from_millis(500),
                extend_for: Duration::from_secs(3),
                stall_limit: Duration::from_secs(4),
                hard_cap: Duration::from_secs(120),
            },
            move || seen.load(Ordering::Relaxed),
        );
    }

    // The "migration": blocks the main thread, like `Storage::open` does.
    let began = Instant::now();
    while began.elapsed() < work {
        if began.elapsed() < progress_for {
            counter.fetch_add(1, Ordering::Relaxed);
        }
        std::thread::sleep(Duration::from_millis(100));
    }

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .expect("runtime");
    runtime.block_on(async {
        let cancel = CancellationToken::new();
        let stop = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(1)).await;
            stop.cancel();
        });
        supervise_service(None, cancel, || async { true }).await;
    });
    // READY=1 went out at once; the process is main PID and exits cleanly.
    println!("slow_start: ready after {:?}", began.elapsed());
}
