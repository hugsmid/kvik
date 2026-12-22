//! Measurement hooks for the tree's memory and pacing work, built only with the `unstable-tree-gauges` feature. Not a
//! setting: `KVIK_GAUGE_TREE_OFF=1` skips the tree job, as a store without a tree; `KVIK_GAUGE=1` prints one line
//! per tree task to stderr (a checkpoint's line carries the dirty pairs it took or left, a start's the pairs its scan
//! found).

use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

fn flag(name: &str) -> bool {
    std::env::var_os(name).is_some_and(|v| v == "1")
}

/// Whether the tree job is skipped at open.
pub(crate) fn tree_off() -> bool {
    static OFF: OnceLock<bool> = OnceLock::new();
    *OFF.get_or_init(|| flag("KVIK_GAUGE_TREE_OFF"))
}

fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| flag("KVIK_GAUGE"))
}

static PAIRS: AtomicUsize = AtomicUsize::new(0);

/// Records the quarter-hours the checkpoint in hand plans from the pairs and days it took.
pub(crate) fn pairs(n: usize) {
    PAIRS.store(n, Ordering::Relaxed);
}

/// One tree task timed from creation to drop.
pub(crate) struct Task {
    what: &'static str,
    t0: Instant,
    stopping: bool,
}

impl Task {
    /// Names the task's line, as a task given up does.
    pub(crate) fn rename(&mut self, what: &'static str) {
        self.what = what;
    }

    pub(crate) fn new(what: &'static str, stopping: bool) -> Self {
        Task {
            what,
            t0: Instant::now(),
            stopping,
        }
    }
}

impl Drop for Task {
    fn drop(&mut self) {
        if on() {
            eprintln!(
                "kvik-gauge {} stopping={} pairs={} ms={:.3} unix_ms={}",
                self.what,
                u8::from(self.stopping),
                if self.what != "maintain" {
                    PAIRS.load(Ordering::Relaxed)
                } else {
                    0
                },
                self.t0.elapsed().as_secs_f64() * 1e3,
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_millis())
            );
        }
    }
}

/// Prints a unit of work that ran past 50 ms, by what it did.
pub(crate) fn unit(what: &str, took: std::time::Duration) {
    if on() && took.as_millis() > 50 {
        eprintln!(
            "kvik-gauge unit {what} ms={:.3} unix_ms={}",
            took.as_secs_f64() * 1e3,
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_millis())
        );
    }
}
