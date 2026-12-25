//! The calls that wait before they are queued, for the statistics and health (`docs/spec.md` §3 Back-pressure: the
//! wait is measured).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use super::lock;
use crate::error::Wait;

#[derive(Debug, Default)]
struct State {
    next: u64,
    running: BTreeMap<u64, (Wait, Instant)>,
    finished: Duration,
    waits: BTreeMap<Wait, u64>,
}

/// The waits of a store's calls. A leaf lock: nothing else is taken under it.
#[derive(Debug, Default)]
pub(crate) struct Waiting(Mutex<State>);

/// [`Waiting::now`].
#[derive(Debug)]
pub(crate) struct Now {
    /// Calls waiting now.
    pub(crate) calls: usize,
    /// What they wait for.
    pub(crate) reasons: BTreeSet<Wait>,
    /// The waits ended and those running, together.
    pub(crate) waited: Duration,
    /// Waits by reason, one a call.
    pub(crate) waits: BTreeMap<Wait, u64>,
}

impl Waiting {
    /// The waits of one call, of which at most one runs at a time.
    pub(crate) fn call(&self) -> Call<'_> {
        Call {
            of: self,
            met: Vec::new(),
            running: None,
        }
    }

    /// Counts a call refused because it would wait.
    pub(crate) fn count(&self, w: Wait) {
        *lock(&self.0).waits.entry(w).or_insert(0) += 1;
    }

    pub(crate) fn now(&self) -> Now {
        let s = lock(&self.0);
        let running = s.running.values();
        Now {
            calls: s.running.len(),
            reasons: running.clone().map(|(w, _)| *w).collect(),
            waited: s.finished + running.map(|(_, t)| t.elapsed()).sum::<Duration>(),
            waits: s.waits.clone(),
        }
    }
}

/// See [`Waiting::call`]. Costs nothing until the call waits; dropping it ends its wait.
#[derive(Debug)]
pub(crate) struct Call<'a> {
    of: &'a Waiting,
    met: Vec<Wait>,
    running: Option<(u64, Wait)>,
}

impl Call<'_> {
    /// The call waits for `w` from now on, or still does.
    pub(crate) fn begin(&mut self, w: Wait) {
        if self.running.is_some_and(|(_, r)| r == w) {
            return;
        }
        self.end();
        let mut s = lock(&self.of.0);
        if !self.met.contains(&w) {
            self.met.push(w);
            *s.waits.entry(w).or_insert(0) += 1;
        }
        s.next += 1;
        let token = s.next;
        s.running.insert(token, (w, Instant::now()));
        self.running = Some((token, w));
    }

    /// The call no longer waits.
    pub(crate) fn end(&mut self) {
        if let Some((token, _)) = self.running.take() {
            let mut s = lock(&self.of.0);
            if let Some((_, t)) = s.running.remove(&token) {
                s.finished += t.elapsed();
            }
        }
    }
}

impl Drop for Call<'_> {
    fn drop(&mut self) {
        self.end();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_call_that_meets_a_reason_again_is_counted_once_for_it() {
        let waiting = Waiting::default();
        let mut call = waiting.call();
        for w in [Wait::QueueFull, Wait::EntryInProgress, Wait::QueueFull] {
            call.begin(w);
            let now = waiting.now();
            assert_eq!((now.calls, now.reasons), (1, BTreeSet::from([w])));
        }
        let once = BTreeMap::from([(Wait::QueueFull, 1), (Wait::EntryInProgress, 1)]);
        assert_eq!(waiting.now().waits, once);
        waiting.call().begin(Wait::QueueFull);
        assert_eq!(waiting.now().waits[&Wait::QueueFull], 2);
    }
}
