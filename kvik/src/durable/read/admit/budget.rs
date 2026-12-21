//! Per-slot budgets on bytes read and rows decoded, the light-unit bucket and the read of the writer's pressure flag
//! (the query design's §3.4 Budgets and Back-off under pressure, QE-3b). Nothing here runs unless a rate is configured.

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use kvik_log::directory::status::StatusFile;
use kvik_log::directory::{Family, read_latest};
use kvik_log::fs::Fs;

use crate::env::Clock;

/// The bytes of a query that no budget charges (§3.4).
pub(crate) const FREE_BYTES: u64 = 16 << 20;
/// How often a running query looks at the pressure flag again (§3.4).
pub(crate) const PRESSURE_POLL: Duration = Duration::from_secs(1);

const NS: i128 = 1_000_000_000;

thread_local! {
    /// This thread's calls into budget code; none while no rate is configured (the query design's QE-3b tests).
    pub(crate) static CHARGES: Cell<u64> = const { Cell::new(0) };
}

fn counted() {
    CHARGES.with(|c| c.set(c.get() + 1));
}

/// Waits a throttled query out; tests replace it to drive an injected clock.
#[derive(Clone)]
pub(crate) struct Pause(pub(crate) Arc<dyn Fn(Duration) + Send + Sync>);

impl Default for Pause {
    fn default() -> Self {
        Pause(Arc::new(std::thread::sleep))
    }
}

impl std::fmt::Debug for Pause {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Pause")
    }
}

/// The configured rates a second; `None` leaves that budget off.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Rates {
    pub(crate) bytes: Option<u64>,
    pub(crate) rows: Option<u64>,
    pub(crate) light: Option<u64>,
}

impl Rates {
    fn slotted(&self) -> bool {
        self.bytes.is_some() || self.rows.is_some()
    }
}

/// A token bucket of `rate` a second with at most one second's worth banked; at half rate while halved.
#[derive(Debug)]
struct Bucket {
    rate: u64,
    /// Tokens times `NS`; below zero is debt the caller waits off.
    level: i128,
    at: u64,
}

impl Bucket {
    fn new(rate: u64, now: u64) -> Self {
        let rate = rate.max(1);
        Bucket {
            rate,
            level: i128::from(rate) * NS,
            at: now,
        }
    }

    fn charge(&mut self, n: u64, now: u64, halved: bool) -> Duration {
        let rate = i128::from(if halved {
            (self.rate / 2).max(1)
        } else {
            self.rate
        });
        let elapsed = i128::from(now.saturating_sub(self.at));
        self.at = self.at.max(now);
        self.level = (self.level + elapsed * rate).min(rate * NS);
        self.level -= i128::from(n) * NS;
        if self.level >= 0 {
            return Duration::ZERO;
        }
        let ns = (-self.level + rate - 1) / rate;
        Duration::from_nanos(u64::try_from(ns).unwrap_or(u64::MAX))
    }
}

/// Where the pressure flag is read from, and the clocks.
#[derive(Clone, Debug)]
pub(crate) struct Env {
    pub(crate) fs: Arc<dyn Fs>,
    pub(crate) store: PathBuf,
    pub(crate) store_id: [u8; 16],
    pub(crate) clock: Arc<dyn Clock>,
    pub(crate) pause: Pause,
}

impl Env {
    fn now(&self) -> u64 {
        self.clock.monotonic().0
    }

    /// Whether the status file's pressure flag is in force: set and no older than twice its interval (§3.4).
    fn pressure(&self) -> bool {
        let wall = self.clock.wall().0;
        read_latest(&*self.fs, &self.store, Family::Status, |b| {
            StatusFile::decode(b, &self.store_id)
        })
        .ok()
        .flatten()
        .is_some_and(|(frame, s)| s.pressure_in_force(frame.written_at, wall))
    }

    fn pause(&self, d: Duration) {
        if !d.is_zero() {
            (self.pause.0)(d);
        }
    }
}

#[derive(Debug)]
struct State {
    bytes: Option<Bucket>,
    rows: Option<Bucket>,
    free: u64,
    pressure: bool,
    checked: u64,
    waited: Duration,
}

/// One slot's budgets; the pressure flag is read when the slot is taken and at most once a [`PRESSURE_POLL`] after.
#[derive(Debug)]
pub(crate) struct Budget {
    env: Env,
    state: Mutex<State>,
}

impl Budget {
    /// `None` when neither slotted rate is configured, so no budget code runs.
    pub(crate) fn new(env: &Env, rates: Rates) -> Option<Arc<Self>> {
        if !rates.slotted() {
            return None;
        }
        counted();
        let now = env.now();
        Some(Arc::new(Budget {
            state: Mutex::new(State {
                bytes: rates.bytes.map(|r| Bucket::new(r, now)),
                rows: rates.rows.map(|r| Bucket::new(r, now)),
                free: FREE_BYTES,
                pressure: env.pressure(),
                checked: now,
                waited: Duration::ZERO,
            }),
            env: env.clone(),
        }))
    }

    /// Charges `bytes` read and `rows` decoded, waiting while a bucket is in debt; only the query's thread waits.
    pub(crate) fn charge(&self, bytes: u64, rows: u64) {
        counted();
        let now = self.env.now();
        let wait = {
            let mut s = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if now >= s.checked.saturating_add(PRESSURE_POLL.as_nanos() as u64) {
                s.pressure = self.env.pressure();
                s.checked = now;
            }
            let free = s.free.min(bytes);
            s.free -= free;
            let halved = s.pressure;
            let b = s
                .bytes
                .as_mut()
                .map_or(Duration::ZERO, |b| b.charge(bytes - free, now, halved));
            let r = s
                .rows
                .as_mut()
                .map_or(Duration::ZERO, |b| b.charge(rows, now, halved));
            let w = b.max(r);
            s.waited += w;
            w
        };
        self.env.pause(wait);
    }

    /// How long the query has waited on its budgets.
    pub(crate) fn waited(&self) -> Duration {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .waited
    }
}

/// A reader's light-unit bucket: each light call takes one unit, waiting while none is left (§3.4).
#[derive(Debug)]
pub(crate) struct Light {
    env: Env,
    bucket: Mutex<Bucket>,
}

impl Light {
    /// `None` when no light rate is configured.
    pub(crate) fn new(env: &Env, rates: Rates) -> Option<Self> {
        rates.light.map(|r| Light {
            bucket: Mutex::new(Bucket::new(r, env.now())),
            env: env.clone(),
        })
    }

    /// Takes one unit, waiting for it; leaves it and answers the wait when that would pass `limit` (Q-12130).
    pub(crate) fn take(&self, limit: Duration) -> Result<(), Duration> {
        counted();
        let now = self.env.now();
        let w = {
            let mut b = self
                .bucket
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let (level, at) = (b.level, b.at);
            let w = b.charge(1, now, false);
            if w > limit {
                (b.level, b.at) = (level, at);
                return Err(w);
            }
            w
        };
        self.env.pause(w);
        Ok(())
    }
}

thread_local! {
    static CURRENT: RefCell<Option<Arc<Budget>>> = const { RefCell::new(None) };
}

/// Makes `budget` the one this thread's reads charge until the guard drops.
pub(crate) fn scope(budget: Option<Arc<Budget>>) -> Scope {
    Scope(CURRENT.with(|c| c.replace(budget)))
}

/// Restores the budget a [`scope`] replaced.
pub(crate) struct Scope(Option<Arc<Budget>>);

impl Drop for Scope {
    fn drop(&mut self) {
        let prev = self.0.take();
        CURRENT.with(|c| *c.borrow_mut() = prev);
    }
}

/// Charges the running query's budget, if it has one.
pub(crate) fn charge(bytes: u64, rows: u64) {
    let b = CURRENT.with(|c| c.borrow().clone());
    if let Some(b) = b {
        b.charge(bytes, rows);
    }
}

#[cfg(test)]
mod tests;
