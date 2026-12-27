//! The job that judges a start with no lock held, and the caller that runs it.

use std::sync::atomic::Ordering;
use std::sync::{Arc, Condvar, Mutex, PoisonError};

use kvik_log::reader::LogReader;
use kvik_log::writer::Position as LogPos;
use kvik_model::gate::Transition as MTransition;

use super::{Attach, AttachJudged, Claim, Row};
use crate::durable::deliver::gate_history::{Known, LogHistory, Owned, Reads};
use crate::durable::deliver::{Deliverer, Hub};
#[cfg(test)]
use crate::durable::pause::Point;
use crate::gates::{Core, CoreError, History};

pub(super) enum Work {
    /// Items over a copy of the run's core: a watch and the facts after it, or facts alone.
    Items(Box<Core>, Arc<Vec<Row>>),
    Attach(Arc<Attach>),
}

pub(super) enum Judged {
    Items(Box<Core>, Vec<MTransition>),
    Attach(Box<AttachJudged>),
}

/// A job's result: none when any read or call failed.
#[derive(Default)]
pub(super) struct Done {
    pub judged: Option<Judged>,
    pub reads: Reads,
}

pub(crate) struct Job {
    pub(super) epoch: u64,
    pub(super) work: Work,
    pub(super) known: Known,
    pub(super) past: Option<(u32, u64)>,
    /// The position whose gate call the tests make fail.
    #[cfg(test)]
    pub(super) fail: Option<LogPos>,
}

impl Work {
    fn judge(self, history: &dyn History) -> Result<Judged, CoreError> {
        match self {
            Work::Attach(a) => a.judge(history).map(|j| Judged::Attach(Box::new(j))),
            Work::Items(mut core, rows) => {
                let mut out = Vec::new();
                for (_, commit, item) in rows.iter() {
                    out.extend(core.apply_batch(*commit, std::slice::from_ref(item), history)?);
                }
                Ok(Judged::Items(core, out))
            }
        }
    }
}

impl Job {
    /// Judges the start on `reader`, which is opened when there is none.
    fn run(self, hub: &Hub, reader: &mut Option<LogReader>) -> Done {
        #[cfg(test)]
        if let Work::Items(_, rows) = &self.work
            && rows.iter().any(|r| Some(r.0) == self.fail)
        {
            return Done::default();
        }
        if reader.is_none() {
            *reader = hub.gate_reader(self.past);
        }
        let Some(reader) = reader else {
            return Done::default();
        };
        let owned = Owned::new(reader, &self.known);
        let judged = self.work.judge(&LogHistory::new(&owned)).ok();
        Done {
            judged,
            reads: owned.reads(),
        }
    }
}

/// Counts the starts put in place or given up, for the callers that wait on another's.
#[derive(Debug, Default)]
pub(crate) struct Starts {
    ended: Mutex<u64>,
    changed: Condvar,
}

impl Starts {
    fn seen(&self) -> u64 {
        *self.ended.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn end(&self) {
        *self.ended.lock().unwrap_or_else(PoisonError::into_inner) += 1;
        self.changed.notify_all();
    }

    fn wait(&self, seen: u64) {
        let ended = self.ended.lock().unwrap_or_else(PoisonError::into_inner);
        drop(
            self.changed
                .wait_while(ended, |n| *n == seen)
                .unwrap_or_else(PoisonError::into_inner),
        );
    }
}

/// A call that starts gates of a consumer and judges them itself: while there is one, a start is left to it; once
/// dropped, the next call that takes batches judges what is left under the lock.
pub(crate) struct Starter<'a> {
    hub: &'a Hub,
    name: &'a str,
    claimed: Option<u64>,
}

impl Hub {
    /// Before the call's entry is committed or its take made, with the deliverer not held.
    pub(crate) fn starter<'a>(&'a self, name: &'a str) -> Starter<'a> {
        self.run_quiet(|d, _| d.starter(name));
        Starter {
            hub: self,
            name,
            claimed: None,
        }
    }
}

impl Starter<'_> {
    /// Judges the starts of the consumer, with no lock held by the caller: its take's, and its watches' at or below
    /// `upto`, or all of them. Returns once they are judged, by this call or another.
    pub(crate) fn judge(&mut self, upto: Option<LogPos>) {
        let mut reader = None;
        loop {
            let seen = self.hub.starts.seen();
            // A run that ended judges nothing more: the next replays the watch.
            let claim = |d: &mut Deliverer| match self.hub.closed.load(Ordering::SeqCst) {
                true => Claim::None,
                false => d.gate_claim(self.name, upto),
            };
            let job = match self.hub.run_quiet(|d, _| claim(d)) {
                Claim::None => return,
                Claim::Busy => {
                    self.hub.starts.wait(seen);
                    continue;
                }
                Claim::Job(job) => job,
            };
            let epoch = job.epoch;
            self.claimed = Some(epoch);
            #[cfg(test)]
            self.hub.pause(Point::GateJudge);
            let done = job.run(self.hub, &mut reader);
            #[cfg(test)]
            self.hub.pause(Point::GateInstall);
            self.hub
                .run(|d, c| d.gate_install(self.name, epoch, done, c));
            self.claimed = None;
            self.hub.starts.end();
        }
    }
}

impl Drop for Starter<'_> {
    fn drop(&mut self) {
        self.hub
            .run_quiet(|d, _| d.starter_gone(self.name, self.claimed));
        self.hub.starts.end();
    }
}
