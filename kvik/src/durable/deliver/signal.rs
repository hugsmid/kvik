//! The `kvik-deliver` thread's own condition while no consumer is known (Q-3270): raised by a consumer being taken,
//! a seal, a fault, the writer's stop or shutdown, never by a commit; notified only while the thread waits on it.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::task::Wake;
use std::time::Duration;

#[derive(Debug, Default)]
struct State {
    raised: u64,
    waiting: bool,
}

/// A raise counter the `kvik-deliver` thread waits on, and a waker that raises it.
#[derive(Debug, Default)]
pub(crate) struct Signal {
    state: Mutex<State>,
    cv: Condvar,
    notified: AtomicU64,
}

impl Signal {
    /// Raises the counter, and notifies the thread if it waits.
    pub(crate) fn raise(&self) {
        let waiting = {
            let mut s = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            s.raised += 1;
            s.waiting
        };
        if waiting {
            self.notified.fetch_add(1, Ordering::Relaxed);
            self.cv.notify_all();
        }
    }

    /// Waits until the counter is past `seen` (a value this returned before; 0 at first), at most `timeout`, and
    /// returns it: a raise between two waits is seen by the second at once.
    pub(crate) fn wait(&self, seen: u64, timeout: Duration) -> u64 {
        let mut s = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if s.raised != seen {
            return s.raised;
        }
        s.waiting = true;
        let (mut s, _) = self
            .cv
            .wait_timeout_while(s, timeout, |s| s.raised == seen)
            .unwrap_or_else(PoisonError::into_inner);
        s.waiting = false;
        s.raised
    }

    /// Notifications issued while the thread waited.
    #[cfg(test)]
    pub(crate) fn notified(&self) -> u64 {
        self.notified.load(Ordering::Relaxed)
    }
}

impl Wake for Signal {
    fn wake(self: Arc<Self>) {
        self.raise();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.raise();
    }
}
