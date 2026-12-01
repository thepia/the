//! Stall watchdog — per-actor handler-duration instrumentation.
//!
//! Tokio is cooperative: a synchronous / CPU-bound actor `handle()` that never `.await`s blocks its
//! worker and can starve other actors, and (per the 2026-11-25 stress research) this case is
//! **invisible to tokio-console and the coop budget** — it only shows as worker busy-time skew. The
//! [`StallMonitor`] closes that gap by timing each handler and flagging any that exceed a threshold,
//! so a blocking handler is **detected and attributable to an actor** rather than silently starving
//! the runtime.
//!
//! **Wiring.** The daemon is a process singleton, so the monitor is a **process-global** instrument the
//! daemon `main` installs once via [`install`]; a live actor times each `handle()` by dropping a
//! [`Timer`] scope ([`time`]) at the top of the handler, which records the handler's duration on drop.
//! Off the daemon (tests, perf, conformance that spawn actors without installing a monitor) [`time`]
//! returns `None` and the actors run unmeasured. The `stalls` control-socket edge is the
//! metrics/supervisor surface: it reads [`StallMonitor::stalls`] / [`StallMonitor::max_micros`] /
//! [`StallMonitor::threshold_micros`] off the global.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

/// Records handler execution times and counts those over the stall threshold.
pub struct StallMonitor {
    threshold_micros: u64,
    max_micros: AtomicU64,
    stalls: AtomicU64,
}

impl StallMonitor {
    /// A monitor that flags any handler taking at least `threshold`.
    pub fn new(threshold: Duration) -> Self {
        Self {
            threshold_micros: threshold.as_micros() as u64,
            max_micros: AtomicU64::new(0),
            stalls: AtomicU64::new(0),
        }
    }

    /// Record one handler's elapsed time; returns `true` if it was a stall (>= threshold).
    pub fn record(&self, elapsed: Duration) -> bool {
        let us = elapsed.as_micros() as u64;
        self.max_micros.fetch_max(us, Ordering::Relaxed);
        if us >= self.threshold_micros {
            self.stalls.fetch_add(1, Ordering::Relaxed);
            true
        } else {
            false
        }
    }

    /// How many handlers have stalled (>= threshold).
    pub fn stalls(&self) -> u64 {
        self.stalls.load(Ordering::Relaxed)
    }

    /// The longest handler observed, in microseconds.
    pub fn max_micros(&self) -> u64 {
        self.max_micros.load(Ordering::Relaxed)
    }

    /// The stall threshold, in microseconds (a handler at or above this is counted a stall).
    pub fn threshold_micros(&self) -> u64 {
        self.threshold_micros
    }
}

/// The daemon-wide monitor, installed once by the daemon `main`. A process singleton, matching the
/// daemon's own singleton nature; off the daemon it is never installed and [`global`] / [`time`] no-op.
static GLOBAL: OnceLock<Arc<StallMonitor>> = OnceLock::new();

/// Install the process-global monitor with `threshold` (idempotent: a second call keeps the first).
/// Returns the installed monitor so the caller may also read it directly.
pub fn install(threshold: Duration) -> Arc<StallMonitor> {
    GLOBAL
        .get_or_init(|| Arc::new(StallMonitor::new(threshold)))
        .clone()
}

/// The process-global monitor, if the daemon installed one.
pub fn global() -> Option<Arc<StallMonitor>> {
    GLOBAL.get().cloned()
}

/// A handler-timing scope: records its lifetime on the global monitor when dropped. Obtain one at the
/// top of an actor `handle()` with [`time`]; the measurement spans the whole handler (including any
/// awaits), so a handler that blocks or runs long is flagged and attributed. `None` off the daemon.
pub struct Timer {
    start: Instant,
    mon: Arc<StallMonitor>,
}

impl Drop for Timer {
    fn drop(&mut self) {
        self.mon.record(self.start.elapsed());
    }
}

/// Start timing the current handler against the process-global monitor. Returns `None` (a no-op) when
/// no monitor is installed, so actors carry one unconditional line regardless of host.
pub fn time() -> Option<Timer> {
    global().map(|mon| Timer {
        start: Instant::now(),
        mon,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fast_handler_is_not_a_stall_but_a_slow_one_is() {
        let mon = StallMonitor::new(Duration::from_millis(100));
        assert!(!mon.record(Duration::from_millis(1)));
        assert_eq!(mon.stalls(), 0);
        assert!(mon.record(Duration::from_millis(200)));
        assert_eq!(mon.stalls(), 1);
        assert!(mon.max_micros() >= 200_000);
    }

    #[test]
    fn global_install_enables_timing_and_records_a_slow_scope() {
        // Installing the process-global monitor is what `run_daemon` does; a `time()` scope then
        // records against it (actors carry an unconditional `let _t = watchdog::time();`).
        let mon = install(Duration::from_millis(5));
        assert!(global().is_some(), "the global monitor is installed");
        let before = mon.stalls();
        {
            let _t = time().expect("a monitor is installed");
            std::thread::sleep(Duration::from_micros(mon.threshold_micros() + 20_000));
        }
        assert!(
            mon.stalls() > before,
            "a handler scope over the threshold is counted a stall"
        );
    }
}
