//! The reads of the log a catch-up needs (`spec.md` §4 Overflow; Q-13316), in three parts as the cursor writes are:
//! what to read is taken under the deliverer's lock, the log is read with no lock held but that of the one read at a
//! time, and the poll that asked goes on with what was read under the deliverer's lock again.

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use kvik_log::writer::Position as LogPos;

use super::hub::{Hub, lock};
use super::recent::{ReadFact, Span, Unread, read_facts};
use super::{Ctx, Deliverer};
use crate::durable::history::Key;
use crate::durable::keys::chunks::{ChunkFacts, layered_at, merge};
use crate::durable::keys::{Found, OnLog};
use crate::durable::loss::{Latch as LossLatch, Regions};
use crate::env::Env;

/// How long after a failed read a waiting consumer reads again (Q-13323).
const RETRY: Duration = Duration::from_secs(1);

/// A read to make: the facts from `at` up to `end` (not included).
#[derive(Debug)]
pub(crate) struct Job {
    pub(super) at: LogPos,
    pub(super) end: LogPos,
    /// The records go back into the kept ones, which start at `end`; otherwise they are held beside them.
    pub(super) restore: bool,
    /// The last position taken when it was asked for: nothing above it is in force in what is read.
    pub(super) head: LogPos,
    /// [`Deliverer::void`] calls until then.
    pub(super) voids: u64,
    /// [`Deliverer::ranges_seen`] then.
    pub(super) seen: usize,
    store_id: [u8; 16],
    past: Option<(u32, u64)>,
    damaged: Regions,
    latch: Arc<LossLatch>,
}

/// What a [`Job`] read.
#[derive(Debug)]
pub(crate) struct ReadBack {
    pub(super) job: Job,
    pub(super) got: Result<Span<ReadFact>, Unread>,
    /// Invalid regions met that the open did not pass over.
    met: Vec<(u64, u64, u64)>,
    /// Reads made, as `slow_path` counts them.
    reads: u64,
}

impl Job {
    fn run(self, dir: &Path, env: &Env) -> ReadBack {
        #[cfg(test)]
        crate::durable::pause::at(dir, crate::durable::pause::Point::CatchUpRead);
        let mut met = Vec::new();
        let mut reads = 1;
        let got = read_facts(
            (dir, env, &self.store_id),
            (self.at, self.end),
            (&self.latch, self.seen),
            &mut |file_id, start, end| {
                if !self.damaged.covers(file_id, start, end) {
                    met.push((file_id, start, end));
                }
            },
            &mut |keys| {
                reads += 1;
                self.keys(keys, dir, env)
            },
        );
        ReadBack {
            job: self,
            got,
            met,
            reads,
        }
    }

    /// [`Deliverer::read_keys`] with a reader of its own, started past what the deliverer's was (Q-11700).
    fn keys(&self, keys: &[Key], dir: &Path, env: &Env) -> Found {
        let latch = self.latch.clone();
        let chunks = ChunkFacts::new(env.fs.clone(), dir.to_path_buf(), self.store_id, latch);
        let Ok(mut reader) = crate::durable::start::log_reader(dir, env) else {
            let unread = Found {
                unreadable: keys.iter().copied().collect(),
                ..Found::default()
            };
            return merge(unread, chunks.found(keys));
        };
        if let Some((generation, file_id)) = self.past {
            // Changes nothing when it fails: a segment not passed over reads as damage, never as absence.
            let _ = reader.start_past(generation, file_id);
        }
        let mut log = OnLog {
            reader: &mut reader,
            lost: &self.damaged,
            latch: &self.latch,
        };
        let found = layered_at(&mut log, &chunks, keys);
        let _ = reader.close();
        found
    }
}

impl Deliverer {
    pub(super) fn read_job(&self, at: LogPos, end: LogPos, restore: bool) -> Job {
        Job {
            at,
            end,
            restore,
            head: self.head,
            voids: self.voids,
            seen: self.ranges_seen(),
            store_id: self.store_id,
            past: self.past,
            damaged: self.damaged.clone(),
            latch: self.latch.clone(),
        }
    }

    /// Counts a read made, whether or not its records are then used.
    fn count_read(&mut self, read: &ReadBack, ctx: &Ctx<'_>) {
        self.slow.set(self.slow.get() + read.reads);
        self.note_catch_up(read.got.as_ref().err(), ctx);
        for &(file_id, start, end) in &read.met {
            self.note_unread(file_id, start, end);
        }
    }

    /// Lets the consumers whose last read failed at least [`RETRY`] ago read again: one waiting is woken and does.
    pub(super) fn retry_reads(&mut self) {
        let mut due = Vec::new();
        for (name, rt) in &mut self.consumers {
            if rt.read_failed.take_if(|t| t.elapsed() >= RETRY).is_some() {
                due.push(name.clone());
            }
        }
        for name in due {
            self.changed(&name);
        }
    }
}

/// Whether a read that failed at `at` is too recent for a waiting consumer to read again.
pub(super) fn just_failed(at: Option<Instant>) -> bool {
    at.is_some_and(|t| t.elapsed() < RETRY)
}

impl Hub {
    /// Makes a read with the deliverer free, then runs `f` on the deliverer with it, and wakes who that concerns. One
    /// read is made and held at a time, so the consumers behind together stay within `limits.delivery_memory`
    /// (Q-12516).
    pub(crate) fn read_back<R>(
        &self,
        job: Job,
        f: impl FnOnce(&mut Deliverer, ReadBack, &Ctx<'_>) -> R,
    ) -> R {
        let one = lock(&self.reading);
        let read = job.run(self.dir(), self.env());
        let r = self.run_quiet(|d, c| {
            d.count_read(&read, c);
            f(d, read, c)
        });
        // No waker runs under it.
        drop(one);
        self.wake();
        r
    }
}

#[cfg(test)]
mod tests;
