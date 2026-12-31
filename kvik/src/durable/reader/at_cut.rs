//! The reads a reader makes at a view's cut because its latest values cannot tell (Q-1004): lookups by event time
//! and by position, the candidates' full facts read once, and the live facts searched for, kept while they hold.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::PoisonError;
use std::sync::atomic::Ordering;

use kvik_log::mark::ResetStamp as LogStamp;
use kvik_log::reader::{FoundFact, LogReader, Lookup, ReaderError, Wanted, WantedAt, Within};
use kvik_log::writer::Position as LogPos;

use super::{DurableReader, query_error, query_error_at};
use crate::durable::derived::state::Kept;
use crate::durable::index::Stored;
use crate::durable::read::chunk_source::Span;
use crate::durable::read::latest::{self, Searched};
use crate::durable::read::source::Read;
use crate::durable::read::view::View;
use crate::error::QueryError;

/// Why a read by the lookups' log reader gave no answer.
#[derive(Debug)]
pub(super) enum Ended {
    /// A segment it needs was released by a record the view's cut is not older than.
    Released(ReaderError),
    With(QueryError),
}

impl From<QueryError> for Ended {
    fn from(e: QueryError) -> Self {
        Ended::With(e)
    }
}

impl DurableReader {
    /// The facts in the `wanted` ranges at `v`'s cut, from the compacted files and the log above them: the regions
    /// the manifest records or the process found are lost, any other damage or a segment that cannot be read is
    /// `NotAvailable`, and a mark under another reset stamp or generation than the cut's ends it.
    pub(crate) fn lookup(&self, v: &View, wanted: &[Wanted]) -> Result<Vec<FoundFact>, QueryError> {
        let within = Within {
            above: log_above(v, None, v.cut().durable),
            ..Within::default()
        };
        let cleared = self.latch.held_cleared();
        let log = self.at_cut(v, |r, lost| r.lookup_within(wanted, lost, within))?;
        self.note_read(v, &log, cleared);
        let ranges: Vec<_> = wanted.iter().map(|w| (w.series_id, w.from, w.to)).collect();
        Ok(self
            .split(v, &ranges, v.cut().durable, log, u64::MAX)?
            .expect("an unbounded budget"))
    }

    /// [`DurableReader::lookup`] within `within`, with the count of [`Lookup::vanished`]; no facts when they would pass
    /// its budget. Facts at or below C(g) come from the compacted files.
    pub(crate) fn lookup_within(
        &self,
        v: &View,
        wanted: &[Wanted],
        within: Within,
    ) -> Result<(Option<Vec<FoundFact>>, u64), QueryError> {
        let upto = within.upto.unwrap_or(v.cut().durable).min(v.cut().durable);
        let log = Within {
            above: log_above(v, within.above, upto),
            ..within
        };
        let (found, vanished) = self.log_within(v, wanted, log)?;
        if v.chunks().files().is_empty() {
            return Ok((found, vanished));
        }
        let Some(found) = found else {
            return Ok((None, vanished));
        };
        let ranges: Vec<_> = wanted.iter().map(|w| (w.series_id, w.from, w.to)).collect();
        let Some(mut found) = self.split(v, &ranges, upto, found, within.budget)? else {
            return Ok((None, vanished));
        };
        found.retain(|f| within.above.is_none_or(|a| f.position > a));
        Ok((Some(found), vanished))
    }

    /// [`DurableReader::lookup_within`] from the log alone.
    pub(crate) fn log_within(
        &self,
        v: &View,
        wanted: &[Wanted],
        within: Within,
    ) -> Result<(Option<Vec<FoundFact>>, u64), QueryError> {
        let cleared = self.latch.held_cleared();
        let got = self.once_more(|| self.log_once(v, wanted, within))?;
        self.note_read(v, got.0.as_deref().unwrap_or_default(), cleared);
        Ok(got)
    }

    fn log_once(
        &self,
        v: &View,
        wanted: &[Wanted],
        within: Within,
    ) -> Result<(Option<Vec<FoundFact>>, u64), Ended> {
        // Segments read through their series batches are read without the lookups' lock (Q-1150).
        let (mut l, planned) = self.read_at_cut(
            v,
            |r, lost| r.lookup_planned(wanted, lost, within),
            |(l, _)| (l.stamp, l.durable, l.released),
        )?;
        #[cfg(test)]
        if let Some(hook) = self
            .after_plan
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_mut()
        {
            hook();
        }
        let ran = planned.run(&mut l);
        self.with_lookups(v, |r, lost| r.finish_planned(&mut l, &planned, ran, lost))?;
        self.note_hole(l.hole);
        #[cfg(test)]
        if let Some(hook) = self
            .after_lookup
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_mut()
        {
            hook();
        }
        #[cfg(test)]
        self.listed.fetch_add(l.segments_listed, Ordering::Relaxed);
        if l.overflowed {
            #[cfg(test)]
            self.overflows.fetch_add(1, Ordering::Relaxed);
            return Ok((None, l.vanished));
        }
        let vanished = l.vanished;
        Ok((Some(complete(l, v)?), vanished))
    }

    /// About how many facts a lookup of `wanted` would find ([`LogReader::estimate`]); `None` before the lookups' log
    /// reader has met the segments.
    pub(crate) fn estimate(&self, wanted: &[Wanted]) -> Option<u64> {
        let g = self.lookups.lock().unwrap_or_else(PoisonError::into_inner);
        g.as_ref()?.estimate(wanted)
    }

    /// The last position at or below `v`'s cut whose batch was committed at or before `at` (`spec.md` §2.3 As-of
    /// time); the origin when there is none.
    pub(crate) fn position_at(&self, v: &View, at: i64) -> Result<LogPos, QueryError> {
        let f = self.once_more(|| {
            self.read_at_cut(
                v,
                |r, lost| r.position_at(at, lost),
                |f| (f.stamp, f.durable, f.released),
            )
        })?;
        self.note_hole(f.hole);
        if !f.complete {
            return Err(unreadable());
        }
        let cut = v.cut().durable;
        if let Some(p) = f.position {
            return Ok(p.min(cut));
        }
        // The kept log holds no such batch: a released prefix's batches are only in the compacted files (Q-8044).
        let chunks = v.chunks();
        if chunks.files().is_empty() {
            return Ok(LogPos::default());
        }
        crate::durable::read::admit::as_of_files_read(chunks.files().len() as u64);
        crate::durable::read::chunk_source::last_committed(
            &*self.env.fs,
            &self.dir,
            self.store_id,
            chunks,
            at,
            cut,
        )
        .map(Option::unwrap_or_default)
        .map_err(|_| QueryError::NotAvailable {
            reason: "a compacted file that may hold the time's batch cannot be read".into(),
        })
    }

    /// The facts at the positions `wanted` names, at `v`'s cut: those at or below C(g) from the compacted files, as
    /// their segments may be released (Q-12874), each other from the one segment that holds it.
    pub(crate) fn lookup_at(
        &self,
        v: &View,
        wanted: &[WantedAt],
    ) -> Result<Vec<FoundFact>, QueryError> {
        let above: Vec<_> = wanted
            .iter()
            .filter(|w| !v.chunks().compacted(w.position))
            .copied()
            .collect();
        // With none left it still judges the cut by the mark.
        let cleared = self.latch.held_cleared();
        let log = self.at_cut(v, |r, lost| r.lookup_at(&above, lost))?;
        self.note_read(v, &log, cleared);
        let ranges: Vec<_> = wanted
            .iter()
            .filter(|w| v.chunks().compacted(w.position))
            .map(|w| (w.series_id, w.t, w.t))
            .collect();
        let mut found = self
            .split(v, &ranges, v.cut().durable, log, u64::MAX)?
            .expect("an unbounded budget");
        let at: BTreeSet<_> = wanted.iter().map(|w| (w.series_id, w.position)).collect();
        found.retain(|f| at.contains(&(f.row.series_id, f.position)));
        Ok(found)
    }

    /// `log`'s facts above C(g) with the compacted files' facts at or below it and at or below `upto` in the
    /// `ranges` (series, from, to), in log order (chunk design 5.1 C2e, V-2); `None` when the files' facts would
    /// pass `budget` bytes. What the log was still read for below C(g) (Q-4046) is dropped, and the dedup
    /// joins ranges that overlap.
    fn split(
        &self,
        v: &View,
        ranges: &[Span],
        upto: LogPos,
        mut log: Vec<FoundFact>,
        budget: u64,
    ) -> Result<Option<Vec<FoundFact>>, QueryError> {
        let chunks = v.chunks();
        if chunks.files().is_empty() || ranges.is_empty() {
            return Ok(Some(log));
        }
        log.retain(|f| !chunks.compacted(f.position));
        let mut ranges = ranges.to_vec();
        ranges.sort_unstable();
        ranges.dedup();
        let mut source = self.chunk_source(v, true);
        match source.read_spans(&ranges, None, upto, budget)? {
            Read::Rows(rows) => log.extend(rows.into_iter().map(|s| FoundFact {
                position: s.position,
                received_at: s.received_at,
                row: s.row,
            })),
            Read::TooMany => return Ok(None),
        }
        log.sort_by_key(|f| f.position);
        log.dedup_by_key(|f| (f.position, f.row.series_id));
        Ok(Some(log))
    }

    fn at_cut(
        &self,
        v: &View,
        mut read: impl FnMut(
            &mut LogReader,
            &dyn Fn(u64, u64, u64) -> bool,
        ) -> Result<Lookup, ReaderError>,
    ) -> Result<Vec<FoundFact>, QueryError> {
        let l = self
            .once_more(|| self.read_at_cut(v, &mut read, |l| (l.stamp, l.durable, l.released)))?;
        self.note_hole(l.hole);
        complete(l, v)
    }

    /// `read`, once more if it met a segment released by a record its view's cut knows of: that lookup let the
    /// segment go, and the compacted files the view holds serve its facts (Q-12837).
    fn once_more<T>(&self, mut read: impl FnMut() -> Result<T, Ended>) -> Result<T, QueryError> {
        let got = match read() {
            Err(Ended::Released(_)) => read(),
            got => got,
        };
        got.map_err(|e| match e {
            Ended::Released(e) => query_error(&self.dir, e),
            Ended::With(e) => e,
        })
    }

    /// Has the hole a lookup met examined; a process that writes nothing keeps it only.
    fn note_hole(&self, hole: Option<kvik_log::reader::LookupHole>) {
        if let Some(h) = hole {
            self.latch.note_hole(h.into());
        }
    }

    /// `read` on the lookups' log reader, opened at the first, with the regions taken as lost at `v`: those the
    /// manifest records and those the process found.
    pub(super) fn with_lookups<T>(
        &self,
        v: &View,
        read: impl FnOnce(&mut LogReader, &dyn Fn(u64, u64, u64) -> bool) -> Result<T, ReaderError>,
    ) -> Result<T, Ended> {
        let mut g = self.lookups.lock().unwrap_or_else(PoisonError::into_inner);
        if g.is_none() {
            *g = Some(
                self.second_reader()
                    .map_err(|e| query_error(&self.dir, e))?,
            );
        }
        let reader = g.as_mut().expect("opened above");
        let mark = self.latch.followed_by(reader);
        reader.serve_through(v.chunks().through());
        let recorded = v.lost_ranges();
        let skip = |file_id: u64, start: u64, end: u64| {
            let in_recorded = |f: u64, a: u64, z: u64| {
                recorded.iter().any(|l| {
                    l.file_id == f && l.offset <= a && z <= l.offset.saturating_add(l.length)
                })
            };
            self.latch.judge(mark, in_recorded, file_id, start, end)
        };
        let epoch = v.cut().epoch;
        read(reader, &skip).map_err(|e| match e {
            ReaderError::Released { record, .. } if record <= epoch => Ended::Released(e),
            e => Ended::With(query_error_at(&self.dir, e, epoch)),
        })
    }

    /// [`DurableReader::with_lookups`], ended when `mark`, what the read says of the stamp and position it read up to and
    /// of what was released (Q-12937), does not hold `v`'s cut.
    fn read_at_cut<T>(
        &self,
        v: &View,
        read: impl FnOnce(&mut LogReader, &dyn Fn(u64, u64, u64) -> bool) -> Result<T, ReaderError>,
        mark: impl FnOnce(&T) -> (LogStamp, LogPos, Option<u64>),
    ) -> Result<T, Ended> {
        #[cfg(test)]
        self.lookups_made.fetch_add(1, Ordering::Relaxed);
        let l = self.with_lookups(v, read)?;
        let cut = v.cut();
        let (stamp, durable, released) = mark(&l);
        #[cfg(test)]
        if self
            .expire_lookups
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1))
            .is_ok()
        {
            return Err(QueryError::CutExpired.into());
        }
        if stamp != cut.stamp
            || durable.generation != cut.durable.generation
            || durable < cut.durable
            || released.is_some_and(|record| cut.epoch < record)
        {
            return Err(QueryError::CutExpired.into());
        }
        Ok(l)
    }

    /// The full fact of series `id`'s candidate `k`, which the fold did not meet: read at its position once, with
    /// every such candidate of `v` the first time.
    pub(crate) fn resolved(
        &self,
        v: &View,
        id: u32,
        k: Kept,
        now: i64,
    ) -> Result<Option<Stored>, QueryError> {
        let hit = |rows: &BTreeMap<u32, Stored>| {
            rows.get(&id).filter(|s| s.position == k.position).cloned()
        };
        if let Some(s) = hit(&self.rows.lock().unwrap_or_else(PoisonError::into_inner)) {
            return Ok(Some(s));
        }
        let first = !self.rows_read.swap(true, Ordering::SeqCst);
        let read = match latest::rows_for(self, v, id, k, now, first) {
            Err(QueryError::CutExpired) => {
                self.rows_read.store(!first, Ordering::SeqCst);
                return Err(QueryError::CutExpired);
            }
            // Another candidate's place may be what cannot be read.
            Err(_) if first => latest::rows_for(self, v, id, k, now, false)?,
            read => read?,
        };
        let mut rows = self.rows.lock().unwrap_or_else(PoisonError::into_inner);
        rows.extend(read);
        Ok(hit(&rows))
    }

    /// Counts a live value found in the log because a state could not tell.
    pub(crate) fn count_search(&self) {
        self.searches.fetch_add(1, Ordering::Relaxed);
    }

    /// Whether this is the first call under the bounds numbered `version` (Q-13608).
    pub(crate) fn first_under(&self, version: u64) -> bool {
        self.bounds_read.swap(version, Ordering::SeqCst) != version
    }

    /// The live fact last searched for in series `id`, if any.
    pub(crate) fn searched(&self, id: u32) -> Option<Searched> {
        self.searched
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&id)
            .cloned()
    }

    /// Keeps a live fact searched for in series `id`.
    pub(crate) fn keep_searched(&self, id: u32, s: Searched) {
        self.searched
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(id, s);
    }
}

/// The position above which a lookup of the facts above `above` and at or below `upto` asks the log. Below C(g) it is not
/// asked, so that a segment gone or damaged there is not missed (Q-12942, Q-13724); a lookup wholly there asks above all
/// the log holds, and reads its mark alone.
fn log_above(v: &View, above: Option<LogPos>, upto: LogPos) -> Option<LogPos> {
    if v.chunks().files().is_empty() {
        return above;
    }
    let spans = v.chunks().tail_spans(above, upto);
    let first = spans.first();
    first.map_or(Some(v.cut().durable), |s| s.0)
}

fn unreadable() -> QueryError {
    QueryError::NotAvailable {
        reason: "a log segment that may hold the series cannot be read".into(),
    }
}

/// The facts of a complete lookup at or below `v`'s cut; an incomplete one is `NotAvailable` (Q-1004).
fn complete(l: Lookup, v: &View) -> Result<Vec<FoundFact>, QueryError> {
    if l.complete.iter().any(|c| !c) {
        return Err(unreadable());
    }
    let durable = v.cut().durable;
    Ok(l.facts
        .into_iter()
        .filter(|f| f.position <= durable)
        .collect())
}
