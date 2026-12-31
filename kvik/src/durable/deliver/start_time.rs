//! The position before a start at a time (`spec.md` §4 New consumer) that the index holds no commit time for: what to
//! read is taken under the deliverer's lock, and read with no lock held (Q-13913).

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use kvik_log::reader::ReadEvent;
use kvik_log::writer::Position as LogPos;

use super::Deliverer;
use super::hub::Hub;
use super::seeded::{BACK_WINDOW, read_window};
use crate::backend::Error;
use crate::consume::Start;
use crate::durable::index::Known;
use crate::durable::loss::{Latch as LossLatch, Regions};
use crate::durable::read::chunk_source::last_committed;
use crate::durable::read::chunks::Chunks;
use crate::env::Env;

/// A read to make: the last position committed at or before `at`.
#[derive(Debug)]
pub(crate) struct StartJob {
    at: i64,
    /// The batches up to here are not held, and may answer.
    below: Option<LogPos>,
    head: LogPos,
    /// [`Deliverer::void`] calls until it was asked for.
    voids: u64,
    store_id: [u8; 16],
    damaged: Regions,
    latch: Arc<LossLatch>,
}

/// What a [`StartJob`] read.
#[derive(Clone, Copy, Debug)]
pub(crate) struct StartRead {
    at: i64,
    head: LogPos,
    voids: u64,
    position: LogPos,
}

/// The last instant before a start at `t`.
fn before(t: crate::Timestamp) -> i64 {
    t.0.saturating_sub(1)
}

impl Deliverer {
    /// The read `name`'s take needs before it, if any: for one that is new or has no cursor, at a time that the
    /// batches held do not answer for and `read` does not either.
    pub(crate) fn start_job(
        &self,
        name: &str,
        start: Start,
        read: Option<&StartRead>,
    ) -> Option<StartJob> {
        let Start::Time(t) = start else {
            return None;
        };
        let known = self.consumers.get(name);
        if known.is_some_and(|rt| rt.handle || !rt.dormant) {
            return None;
        }
        let at = before(t);
        let below = match self.index.commit_at(at) {
            Known::Held(Some(_)) => return None,
            Known::Held(None) => None,
            Known::Below(f) => Some(f.at),
        };
        if self.read_stands(at, read).is_some() {
            return None;
        }
        Some(StartJob {
            at,
            below,
            head: self.head,
            voids: self.voids,
            store_id: self.store_id,
            damaged: self.damaged.clone(),
            latch: self.latch.clone(),
        })
    }

    /// The last position committed before `t` (`spec.md` §2.3 As-of time): among the batches the index holds, else what
    /// `read` found, which [`Deliverer::start_job`] asked for.
    pub(super) fn position_before(
        &self,
        t: crate::Timestamp,
        read: Option<&StartRead>,
    ) -> Result<LogPos, Error> {
        let at = before(t);
        let found = match self.index.commit_at(at) {
            Known::Held(Some(p)) => Some(p),
            _ => self.read_stands(at, read),
        };
        found.ok_or_else(|| Error::Internal("a start at a time was not read for".into()))
    }

    /// None of the batches held when `read` was asked for answered, and one taken since is still held to be asked: the
    /// clock may have been set back.
    fn read_stands(&self, at: i64, read: Option<&StartRead>) -> Option<LogPos> {
        let held_since = |head| match self.index.commit_at(at) {
            Known::Below(f) => f.at <= head,
            Known::Held(_) => true,
        };
        read.filter(|r| r.at == at && r.voids == self.voids && held_since(r.head))
            .map(|r| r.position)
    }
}

impl StartJob {
    fn run(&self, dir: &Path, env: &Env) -> Result<LogPos, Error> {
        let chunks = Chunks::try_read(&*env.fs, dir, &self.store_id, u64::MAX);
        if let Some(through) = self.below {
            let found = match self.position_at(dir, env, chunks.as_ref().ok()) {
                Some(found) => found,
                None => read_back(dir, env, through, self.at)?,
            };
            if let Some(p) = found {
                return Ok(p);
            }
        }
        // The kept log holds no such batch: a released prefix's batches are only in the compacted files (Q-8082).
        let unreadable = || {
            Error::NotAvailable(
                "a compacted file that may hold the time's batch cannot be read".into(),
            )
        };
        let chunks = chunks.map_err(|_| unreadable())?;
        let through = self.below.unwrap_or(self.head);
        last_committed(&*env.fs, dir, self.store_id, &chunks, self.at, through)
            .map(Option::unwrap_or_default)
            .map_err(|_| unreadable())
    }

    /// What the log's segments say, as [`crate::durable::reader::DurableReader`] asks them; none where one that may hold
    /// the answer could not be read or is released with no compacted file.
    fn position_at(
        &self,
        dir: &Path,
        env: &Env,
        chunks: Option<&Chunks>,
    ) -> Option<Option<LogPos>> {
        let mut reader = crate::durable::start::log_reader(dir, env).ok()?;
        let mark = self.latch.followed_by(&mut reader);
        if let Some(c) = chunks {
            reader.serve_through(c.through());
        }
        let lost = |file_id, start, end| {
            let recorded = |f, a, z| self.damaged.covers(f, a, z);
            self.latch.judge(mark, recorded, file_id, start, end)
        };
        let found = reader.position_at(self.at, &lost);
        let _ = reader.close();
        let found = found.ok()?;
        (found.complete && found.released.is_none()).then_some(found.position)
    }
}

impl Hub {
    pub(crate) fn read_start(&self, job: &StartJob) -> Result<StartRead, Error> {
        #[cfg(test)]
        crate::durable::pause::at(self.dir(), crate::durable::pause::Point::StartRead);
        if job.below.is_some() {
            self.slow_reads.fetch_add(1, Ordering::Relaxed);
        }
        Ok(StartRead {
            at: job.at,
            head: job.head,
            voids: job.voids,
            position: job.run(self.dir(), self.env())?,
        })
    }
}

/// The last position up to `through` whose batch was committed at or before `at`, in log order after its voids; read
/// back from `through` a window at a time. A log that cannot be read answers nothing, as facts from too early a position would
/// be sent again.
fn read_back(dir: &Path, env: &Env, through: LogPos, at: i64) -> Result<Option<LogPos>, Error> {
    let mut span = BACK_WINDOW;
    loop {
        let mut commits: Vec<LogPos> = Vec::new();
        let whole = read_window((dir, env), through, span, |events| {
            events
                .iter()
                .for_each(|e| committed_by(&mut commits, e, through, at));
        })
        .ok_or_else(|| Error::NotAvailable("the log cannot be read for the time's batch".into()))?;
        if let Some(p) = commits.last() {
            return Ok(Some(*p));
        }
        if whole {
            return Ok(None);
        }
        span = span.saturating_mul(2);
    }
}

/// Adds to `commits` the end of a batch up to `through` committed by `at`; a void drops those it passes over.
fn committed_by(commits: &mut Vec<LogPos>, e: &ReadEvent, through: LogPos, at: i64) {
    match e {
        ReadEvent::Batch(b) if b.last <= through && b.commit_time <= at => commits.push(b.last),
        ReadEvent::Void { above, .. } => commits.retain(|p| p <= above),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use kvik_log::content::BatchContent;
    use kvik_log::reader::{ReadBatch, VoidCause};

    use super::*;

    #[test]
    fn a_log_that_cannot_be_read_is_not_one_without_the_batch() {
        let env = Env::test(crate::env::ManualClock::new(crate::Timestamp(0)));
        let through = LogPos {
            generation: 0,
            sequence: 9,
        };
        let read = read_back(Path::new("/no-log"), &env, through, 5);
        assert!(matches!(read, Err(Error::NotAvailable(_))), "{read:?}");
    }

    #[test]
    fn a_batch_a_void_took_back_answers_for_no_start() {
        let p = |sequence| LogPos {
            generation: 0,
            sequence,
        };
        let batch = |sequence, commit_time| {
            ReadEvent::Batch(ReadBatch {
                file_id: 1,
                offset: 0,
                first: p(sequence),
                last: p(sequence),
                commit_time,
                content: BatchContent {
                    first_sequence: sequence,
                    received_at: commit_time,
                    items: Vec::new(),
                },
            })
        };
        let void = ReadEvent::Void {
            above: p(2),
            cause: VoidCause::Recovery { entry: p(3) },
        };
        let mut commits = Vec::new();
        for e in [batch(1, 10), batch(2, 20), batch(3, 30), void, batch(3, 99)] {
            committed_by(&mut commits, &e, p(9), 40);
        }
        assert_eq!(commits, [p(1), p(2)]);
    }
}
