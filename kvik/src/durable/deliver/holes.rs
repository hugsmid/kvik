//! Consumers whose next position is in no segment (`spec.md` §4 Resync, Overflow; Q-13016, Q-13017), and the ranges
//! recorded lost while the store runs.

use std::collections::{BTreeMap, VecDeque};

use kvik_log::reader::VoidCause;

use super::recent::Unread;
use super::*;
use crate::durable::pass_missing::{chunks_now, file_of, pass_missing};
use crate::durable::read::chunks::Chunks;
use crate::durable::start::{log_reader, log_reader_past};

/// How long a consumer that waits at a hole leaves the log unread.
const LOOK_AGAIN: i64 = SECOND;

/// Reads of the log that fail for this long name their segment in health.
const NAMED_AFTER: i64 = 60 * SECOND;

/// By what health's names of [`Read`]s are kept, beside those of the examination.
const NAMES: u8 = 16;

/// Whose reads fail.
#[derive(Clone, Copy, Debug)]
pub(super) enum Read {
    /// The deliverer's own.
    Own,
    /// A consumer's catch-up.
    CatchUp,
}

#[derive(Debug)]
pub(super) struct Holes {
    /// `repair.copy_wait`.
    copy_wait: Duration,
    /// Holes the deliverer's own read met, not yet reached by the batches taken.
    met: VecDeque<(LogPos, LogPos)>,
    /// When a consumer first waited at the hole that ends at each position, on the monotonic clock.
    waited: BTreeMap<LogPos, i64>,
    /// The latch's ranges taken, and those not yet reached by the batches taken.
    seen: usize,
    recorded: Vec<(LogPos, LogPos)>,
    /// The deliverer's reader was started again or went back: what it returns up to here was taken before (Q-13249).
    again: Option<LogPos>,
    /// When to try again to get past a segment that is gone.
    retry: Option<i64>,
    /// Per [`Read`], the segment that stops it and since when.
    failing: [Option<(u64, i64)>; 2],
}

impl Default for Holes {
    fn default() -> Self {
        Holes {
            copy_wait: crate::config::RepairConfig::default().copy_wait,
            met: VecDeque::new(),
            waited: BTreeMap::new(),
            seen: 0,
            recorded: Vec::new(),
            again: None,
            retry: None,
            failing: [None; 2],
        }
    }
}

impl Deliverer {
    /// How long a consumer waits at a hole for a copy of what it held.
    pub(crate) fn set_copy_wait(&mut self, wait: Duration) {
        self.holes.copy_wait = wait;
    }

    /// Queues what a read of the log returned, less what was taken before the reader was started again.
    pub(super) fn queue_events(&mut self, events: Vec<ReadEvent>) {
        for e in events {
            match e {
                ReadEvent::Batch(b) => {
                    if self.holes.again.is_some_and(|t| b.last <= t) {
                        continue;
                    }
                    self.holes.again = None;
                    self.pending.push_back(b);
                }
                // No start truncates the log while the store runs: the last batches read were damaged. What was taken
                // stays so, and what is lost is a hole (Q-13249).
                ReadEvent::Void {
                    cause: VoidCause::Rewritten,
                    ..
                } if !self.loading => {
                    let taken = self.taken();
                    self.holes.again.get_or_insert(taken);
                }
                // A start's, applied when it was first read.
                ReadEvent::Void {
                    cause: VoidCause::Recovery { .. },
                    ..
                } if self.holes.again.is_some() => {}
                ReadEvent::Void { above, .. } => {
                    self.holes.again = None;
                    self.void(above);
                }
                ReadEvent::Hole { first, last, .. } => {
                    let taken = self.taken();
                    if !self.loading && last > taken {
                        self.holes.met.push_back((first.max(next(taken)), last));
                    }
                }
                ReadEvent::Corruption {
                    file_id, region, ..
                } => {
                    let (start, end) = (region.start, region.end);
                    if self.holes.again.is_none() || !self.damaged.covers(file_id, start, end) {
                        self.stats.corruptions += 1;
                        self.damaged.insert(file_id, start, end);
                        self.gate_starts_void();
                    }
                }
            }
        }
    }

    /// The last position read, taken or not.
    fn taken(&self) -> LogPos {
        self.pending
            .back()
            .map_or(self.head, |b| b.last)
            .max(self.head)
    }

    /// Reads what was written since the last call, past segments that are gone where nothing of them is still needed or
    /// the compacted files serve it. A refresh that fails changes nothing the reader holds; the next one reads it
    /// again. It is counted.
    pub(super) fn read_own(&mut self, ctx: &Ctx<'_>) {
        let mut writer = ctx.watch.map(|w| w.stats().durable);
        loop {
            let Some(r) = self.reader.get_mut().as_mut() else {
                return;
            };
            let gone = match read_new(r, writer) {
                Ok(u) => {
                    if let Some(u) = u {
                        self.take_events(u.events, u.state.durable);
                    }
                    return self.note_read(Read::Own, None, ctx);
                }
                Err(
                    ReaderError::SegmentMissing { file_id } | ReaderError::Released { file_id, .. },
                ) if self.holes.retry.is_none_or(|t| t <= ctx.mono) => file_id,
                Err(e) => return self.own_failed(file_of(&e), ctx),
            };
            if !self.pass_gone(gone, ctx) {
                self.holes.retry = Some(ctx.mono.saturating_add(LOOK_AGAIN));
                return self.own_failed(Some(gone), ctx);
            }
            // A reader opened now is at the writer's position by its mark alone.
            writer = None;
        }
    }

    fn own_failed(&mut self, file_id: Option<u64>, ctx: &Ctx<'_>) {
        self.stats.refresh_errors += 1;
        self.note_read(Read::Own, Some(file_id), ctx);
    }

    /// Replaces the reader with one started past segment `file_id`, which is gone, and those gone after it.
    fn pass_gone(&mut self, file_id: u64, ctx: &Ctx<'_>) -> bool {
        // First what lies below it.
        while let Some(r) = self.reader.get_mut().as_mut() {
            let Ok((u, more)) = r.refresh_some(opening::LOAD_PART) else {
                break;
            };
            self.take_events(u.events, u.state.durable);
            if !more {
                return true;
            }
        }
        let taken = self.taken();
        // Its lookups go on leaving out the start's torn prefix (Q-7645) where that still can be told.
        let Ok(mut reader) =
            log_reader_past(ctx.dir, ctx.env, self.past).or_else(|_| log_reader(ctx.dir, ctx.env))
        else {
            return false;
        };
        reader.restart();
        let chunks = chunks_now(ctx.dir, ctx.env, &reader);
        let run = match pass_missing(&mut reader, file_id, &chunks, &self.latch, None) {
            Ok(Some(p)) => {
                let (first, last) = (p.run.first, p.run.last);
                let on = p.served
                    || last <= taken
                    || self.wait_over(last, chunks.found_at(first, last), ctx);
                on.then_some((first, last))
            }
            _ => None,
        };
        let Some((first, last)) = run else {
            let _ = reader.close();
            return false;
        };
        if let Some(old) = self.reader.get_mut().replace(reader) {
            let _ = old.close();
        }
        (self.holes.retry, self.holes.again) = (None, Some(taken));
        if last > taken {
            self.holes.met.push_back((first.max(next(taken)), last));
            if self.pending.is_empty() {
                self.cross_holes(next(last));
            }
        }
        true
    }

    /// Notes whether a read failed, and at which segment: one that goes on failing there is named in health.
    pub(super) fn note_read(&mut self, by: Read, failed: Option<Option<u64>>, ctx: &Ctx<'_>) {
        let slot = &mut self.holes.failing[by as usize];
        let subject = (NAMES, by as u64, 0);
        match failed.flatten() {
            Some(f) => {
                let since = slot.filter(|(g, _)| *g == f).map_or(ctx.mono, |(_, t)| t);
                *slot = Some((f, since));
                if ctx.mono.saturating_sub(since) >= NAMED_AFTER {
                    self.latch.name_hole(subject, Some(f));
                }
            }
            None if slot.take().is_some() => self.latch.name_hole(subject, None),
            None => {}
        }
    }

    /// Whether a consumer has waited `repair.copy_wait` at the hole that ends at `last`: since the record of the
    /// finding, so that a restart does not begin again, or with none since a consumer first waited there (Q-13017).
    pub(super) fn wait_over(&mut self, last: LogPos, found_at: Option<i64>, ctx: &Ctx<'_>) -> bool {
        let met = *self.holes.waited.entry(last).or_insert(ctx.mono);
        let waited = found_at
            .map(|t| ctx.wall.saturating_sub(t))
            .filter(|d| *d >= 0)
            .unwrap_or_else(|| ctx.mono.saturating_sub(met));
        u128::try_from(waited).is_ok_and(|d| d >= self.holes.copy_wait.as_nanos())
    }

    /// Consumer `name` waits at a hole.
    pub(super) fn wait_at_hole(&mut self, name: &str, ctx: &Ctx<'_>) {
        if let Some(rt) = self.consumers.get_mut(name) {
            rt.owed = Some(ctx.mono.saturating_add(LOOK_AGAIN));
        }
    }

    /// Wakes the consumers whose wait at a hole is due a look.
    pub(super) fn wake_waiting(&mut self, ctx: &Ctx<'_>) {
        let due = |rt: &Rt| rt.owed.is_some_and(|t| t <= ctx.mono);
        let names = self.consumers.iter().filter(|(_, rt)| due(rt));
        self.notify.extend(names.map(|(n, _)| n.clone()));
    }

    /// Before a batch from `first` is taken: the holes and the recorded ranges below it.
    pub(super) fn before_batch(&mut self, first: LogPos) {
        self.take_recorded(before(first));
        self.cross_holes(first);
    }

    /// The deliverer's read went past the holes that end below `at`. The kept records no longer reach across them, and
    /// a live consumer reads on from the log, which tells what each is: its positions may yet be found (Q-13253).
    fn cross_holes(&mut self, at: LogPos) {
        while let Some((first, last)) = self.holes.met.pop_front_if(|h| h.1 < at) {
            self.gate_starts_void();
            self.items = self.items.split_off(&next(last));
            self.items_from = self.items_from.max(next(last));
            for (name, rt) in &mut self.consumers {
                if rt.attached && !rt.dormant && rt.behind.is_none() {
                    (rt.behind, rt.view) = (Some(first), None);
                    self.notify.insert(name.clone());
                }
            }
        }
    }

    /// Takes the ranges recorded lost since the last call that end at or below `upto`: each is a reset point for a
    /// consumer that has not passed it, and one that has gets a plain resync (`spec.md` §4 Resync).
    pub(super) fn take_recorded(&mut self, upto: LogPos) {
        let new = self.latch.recorded_since(&mut self.holes.seen);
        self.holes.recorded.extend(new);
        if self.holes.recorded.is_empty() {
            return;
        }
        let (now, later) = std::mem::take(&mut self.holes.recorded)
            .into_iter()
            .partition(|r| r.1 <= upto);
        self.holes.recorded = later;
        let now: Vec<(LogPos, LogPos)> = now;
        for (first, last) in now {
            self.gate_starts_void();
            let above = before(first);
            let e = self.resets.entry(last).or_insert(above);
            *e = (*e).min(above);
            self.holes
                .waited
                .retain(|end, _| *end < first || last < *end);
            for (name, rt) in &mut self.consumers {
                rt.owed = None;
                // One not taken in this run meets it in its resume.
                if rt.dormant || !rt.attached {
                    continue;
                }
                let at = rt.behind.unwrap_or(next(self.head));
                if at <= last {
                    rt.behind = Some(at);
                } else if !matches!(
                    rt.queue.back(),
                    Some(Pend::Resync {
                        cause: ResyncCause::ResetPoint,
                        ..
                    })
                ) {
                    rt.queue.push_back(Pend::Resync {
                        cause: ResyncCause::ResetPoint,
                        forget_above: None,
                        position: before(at),
                        funnels: Vec::new(),
                        gates: Vec::new(),
                        gate_frontier: None,
                        reset: false,
                        unchecked: false,
                    });
                }
                self.notify.insert(name.clone());
            }
        }
    }

    /// Takes the ranges `lost`, whose reset points a start has built, as told.
    pub(super) fn told_at_start(&mut self, lost: &[(LogPos, LogPos)]) {
        self.latch.seed_recorded(lost.iter().copied());
        let new = self.latch.recorded_since(&mut self.holes.seen);
        let held = |r: &(LogPos, LogPos)| lost.iter().any(|l| l.0 <= r.0 && r.1 <= l.1);
        self.holes.recorded = new.into_iter().filter(|r| !held(r)).collect();
    }

    /// The ranges recorded lost in this run whose reset points stand.
    pub(super) fn ranges_seen(&self) -> usize {
        self.holes.seen
    }

    /// Forgets the holes above `above`.
    pub(super) fn void_holes(&mut self, above: LogPos) {
        self.holes.met.retain(|h| h.0 <= above);
    }
}

/// The positions from `at` on that the manifest records lost now.
pub(super) fn lost_from(
    at: LogPos,
    dir: &Path,
    env: &Env,
) -> Result<Vec<(LogPos, LogPos)>, Unread> {
    let reader = log_reader(dir, env).map_err(|e| Unread::Failed(file_of(&e)))?;
    let of = |l: &kvik_log::manifest::LostRange| (log_pos(l.first), log_pos(l.last));
    let all = reader.lost_ranges().iter().map(of);
    let from = all
        .filter(|r| at <= r.1)
        .map(|r| (r.0.max(at), r.1))
        .collect();
    let _ = reader.close();
    Ok(from)
}

/// What the log holds of `first..=last`, a hole met on the way from `at` to `to`: `None` when it lies below, and the
/// read goes on; else where the read ends, `None` for at `to`.
pub(super) fn hole_ends(
    (first, last): (LogPos, LogPos),
    (at, to): (LogPos, LogPos),
    chunks: &Chunks,
) -> Option<Result<Option<LogPos>, Unread>> {
    if last < at {
        None
    } else if first >= to {
        Some(Ok(None))
    } else if first > at {
        Some(Ok(Some(first)))
    } else if chunks.compacted(at) {
        Some(Err(Unread::Below))
    } else {
        let found_at = chunks.found_at(first, last);
        Some(Err(Unread::Owed { last, found_at }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(sequence: u64) -> LogPos {
        LogPos {
            generation: 0,
            sequence,
        }
    }

    #[test]
    fn a_hole_ends_a_read_only_from_where_it_starts_up_to_where_the_read_does() {
        let ends = |first, last| hole_ends((p(first), p(last)), (p(5), p(9)), &Chunks::default());
        assert!(ends(1, 4).is_none());
        assert!(matches!(ends(5, 6), Some(Err(Unread::Owed { .. }))));
        assert!(matches!(ends(6, 9), Some(Ok(Some(f))) if f == p(6)));
        // Position 9 is not read: the hole does not cut the read short.
        assert!(matches!(ends(9, 12), Some(Ok(None))));
    }
}
