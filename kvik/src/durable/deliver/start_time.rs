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
                None => {
                    let lost =
                        |(f, a, z)| self.damaged.covers(f, a, z) || self.latch.covers(f, a, z);
                    read_back((dir, env), (through, self.at), BACK_WINDOW, &lost)?
                }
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

/// Whether a damaged region, by segment and bytes, is a known loss.
type Lost<'a> = &'a dyn Fn((u64, u64, u64)) -> bool;

/// What [`read_back`] met, in log order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Met {
    /// The end of a batch committed by the time.
    Batch(LogPos),
    /// Positions no segment holds, or that do not read, past this last one read before them.
    Missing(LogPos),
}

/// The end of a log read back a part at a time.
#[derive(Debug, Default)]
struct Back {
    met: Vec<Met>,
    /// The end of the last batch read.
    read: LogPos,
    /// The segment of a known loss that no batch has followed: the positions missing next are its own.
    open: Option<u64>,
}

impl Back {
    /// Takes in `e` of a log read up to `through`, for the time `at`; a void drops what it passes over.
    fn take(&mut self, e: &ReadEvent, (through, at): (LogPos, i64), lost: Lost<'_>) {
        match e {
            ReadEvent::Batch(b) if b.last <= through => {
                (self.read, self.open) = (b.last, None);
                if b.commit_time <= at {
                    self.met.push(Met::Batch(b.last));
                }
            }
            ReadEvent::Void { above, .. } => {
                self.met.retain(|m| match m {
                    Met::Batch(p) => p <= above,
                    Met::Missing(p) => p < above,
                });
                self.read = self.read.min(*above);
            }
            // A segment's hole comes after the regions at its head, which do not explain it.
            ReadEvent::Hole { file_id, first, .. }
                if *first <= through && self.open.is_none_or(|f| f == *file_id) =>
            {
                self.met.push(Met::Missing(self.read));
            }
            ReadEvent::Corruption {
                file_id, region, ..
            } if self.read < through => {
                if !lost((*file_id, region.start, region.end)) {
                    self.met.push(Met::Missing(self.read));
                } else if region.first_sequence_after.is_none() {
                    self.open = self.open.or(Some(*file_id));
                }
            }
            _ => {}
        }
    }
}

/// The last position up to `through` whose batch was committed at or before `at`, in log order after its voids; read
/// back from `through` a window at a time, the first of `span` positions. A log that cannot be read answers nothing, nor
/// does one where the time's batch may lie in positions missing above the last found: facts from too early a position
/// would be sent again.
fn read_back(
    log: (&Path, &Env),
    (through, at): (LogPos, i64),
    mut span: u64,
    lost: Lost<'_>,
) -> Result<Option<LogPos>, Error> {
    let unreadable = || Error::NotAvailable("the log cannot be read for the time's batch".into());
    loop {
        let mut back = Back::default();
        let whole = read_window(log, through, span, |events| {
            events
                .iter()
                .for_each(|e| back.take(e, (through, at), lost));
        })
        .ok_or_else(unreadable)?;
        match back.met.last() {
            Some(Met::Batch(p)) => return Ok(Some(*p)),
            Some(Met::Missing(_)) => return Err(unreadable()),
            None if whole => return Ok(None),
            None => span = span.saturating_mul(2),
        }
    }
}

#[cfg(test)]
mod tests {
    use kvik_log::content::BatchContent;
    use kvik_log::reader::{ReadBatch, VoidCause};
    use kvik_log::scan::{InvalidRegion, LossCause};

    use super::*;
    use crate::durable::read::chunk_rig::ChunkRig;

    #[test]
    fn a_log_that_cannot_be_read_is_not_one_without_the_batch() {
        let env = Env::test(crate::env::ManualClock::new(crate::Timestamp(0)));
        let through = LogPos {
            generation: 0,
            sequence: 9,
        };
        let read = read_back((Path::new("/no-log"), &env), (through, 5), 1, &|_| false);
        assert!(matches!(read, Err(Error::NotAvailable(_))), "{read:?}");
    }

    /// Read back from the end a position at a time at first, over a log of several segments.
    #[test]
    fn a_batch_far_below_the_end_is_found_by_wider_windows() {
        let rig = ChunkRig::new("start-time-wider", 1);
        let end = || rig.w.log().as_ref().unwrap().stats().durable;
        let wall = || crate::env::Clock::wall(&rig.clock).0;
        rig.emit(&[(0, 1, 1.0)]);
        let (first, at) = (end(), wall());
        for t in 2..6 {
            rig.seal_then(&[(0, t, 1.0)]);
        }
        let log = (rig.path(), &rig.config.env);
        let found = read_back(log, (end(), at), 1, &|_| false).unwrap();
        assert_eq!(found, Some(first));
        let none = read_back(log, (end(), i64::MIN), 1, &|_| false).unwrap();
        assert_eq!(none, None);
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
        let mut back = Back::default();
        for e in [batch(1, 10), batch(2, 20), batch(3, 30), void, batch(3, 99)] {
            back.take(&e, (p(9), 40), &|_| false);
        }
        assert_eq!(back.met, [Met::Batch(p(1)), Met::Batch(p(2))]);
    }

    #[test]
    fn a_batch_answers_only_with_nothing_missing_above_it() {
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
        let hole = |first, last| ReadEvent::Hole {
            file_id: 2,
            first: p(first),
            last: p(last),
        };
        let region = |file_id, start, first_sequence_after| ReadEvent::Corruption {
            file_id,
            generation: 0,
            earlier: false,
            region: InvalidRegion {
                start,
                end: start + 10,
                last_sequence_before: None,
                first_sequence_after,
                cause: LossCause::Corruption,
            },
            through: None,
        };
        let damage = |start| region(7, start, None);
        let with = |file_id, after| region(file_id, 100, after);
        let void = |above| ReadEvent::Void {
            above: p(above),
            cause: VoidCause::Recovery {
                entry: p(above + 1),
            },
        };
        let last = |events: &[ReadEvent]| {
            let mut back = Back::default();
            for e in events {
                back.take(e, (p(9), 40), &|(f, a, z)| {
                    [7, 8].contains(&f) && (a, z) == (100, 110)
                });
            }
            back.met.last().copied()
        };
        let one = batch(1, 10);
        assert_eq!(
            last(&[one.clone(), hole(2, 3), batch(4, 99)]),
            Some(Met::Missing(p(1)))
        );
        assert_eq!(
            last(&[one.clone(), hole(2, 3), batch(4, 40)]),
            Some(Met::Batch(p(4)))
        );
        assert_eq!(last(&[one.clone(), damage(200)]), Some(Met::Missing(p(1))));
        assert_eq!(
            last(&[one.clone(), damage(100)]),
            Some(Met::Batch(p(1))),
            "a known loss"
        );
        // The positions after a known loss at the end of segment 7, and not those below the segment it is the head of.
        let after = [one.clone(), damage(100), hole(2, 3)];
        assert_eq!(last(&after), Some(Met::Batch(p(1))));
        let after = [&after[..], &[batch(4, 99), hole(5, 6)]].concat();
        assert_eq!(last(&after), Some(Met::Missing(p(4))));
        let of_7 = ReadEvent::Hole {
            file_id: 7,
            first: p(2),
            last: p(3),
        };
        assert_eq!(
            last(&[one.clone(), damage(100), of_7]),
            Some(Met::Missing(p(1)))
        );
        // Of two known losses the first explains the hole; one that names the position after it explains none.
        let head = with(8, None);
        let of_8 = ReadEvent::Hole {
            file_id: 8,
            first: p(2),
            last: p(3),
        };
        let both = [one.clone(), damage(100), head, of_8];
        assert_eq!(last(&both), Some(Met::Batch(p(1))));
        let ended = [one.clone(), with(7, Some(2)), hole(2, 3)];
        assert_eq!(last(&ended), Some(Met::Missing(p(1))));
        // Voided with the batches around it, or above what is asked for.
        let voided = [one.clone(), hole(2, 3), batch(4, 99), void(1)];
        assert_eq!(last(&voided), Some(Met::Batch(p(1))));
        let kept = [one.clone(), hole(2, 3), batch(4, 99), void(4)];
        assert_eq!(last(&kept), Some(Met::Missing(p(1))));
        assert_eq!(last(&[one.clone(), hole(10, 12)]), Some(Met::Batch(p(1))));
        assert_eq!(
            last(&[one, batch(9, 99), damage(200)]),
            Some(Met::Batch(p(1)))
        );
    }
}
