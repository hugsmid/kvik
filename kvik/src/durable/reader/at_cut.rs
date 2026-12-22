//! The reads a reader makes at a view's cut because its latest values cannot tell (Q-1004): lookups by event time
//! and by position, the candidates' full facts read once, and the live facts searched for, kept while they hold.

use std::collections::BTreeMap;
use std::sync::PoisonError;
use std::sync::atomic::Ordering;

use kvik_log::mark::ResetStamp as LogStamp;
use kvik_log::reader::{FoundFact, LogReader, Lookup, ReaderError, Wanted, WantedAt, Within};
use kvik_log::writer::Position as LogPos;

use super::{DurableReader, query_error, query_error_at};
use crate::durable::derived::state::Kept;
use crate::durable::index::Stored;
use crate::durable::read::latest::{self, Searched};
use crate::durable::read::source::{Pass, Read, Source};
use crate::durable::read::view::View;
use crate::error::QueryError;

impl DurableReader {
    /// The facts in the `wanted` ranges at `v`'s cut, read from the log: the regions the manifest records or the
    /// process found are lost, any other damage or a segment that cannot be read is `NotAvailable`, and a mark under
    /// another reset stamp or generation than the cut's ends it.
    pub(crate) fn lookup(&self, v: &View, wanted: &[Wanted]) -> Result<Vec<FoundFact>, QueryError> {
        let log = self.at_cut(v, |r, lost| r.lookup(wanted, lost))?;
        let ranges: Vec<_> = wanted.iter().map(|w| (w.series_id, w.from, w.to)).collect();
        Ok(self
            .split(v, &ranges, v.cut().durable, log, u64::MAX)?
            .expect("an unbounded budget"))
    }

    /// [`DurableReader::lookup`] within `within`, with the segments listed; no facts when they would pass its
    /// budget. Facts at or below C(g) come from the compacted files (chunk design 5.1 C2e).
    pub(crate) fn lookup_within(
        &self,
        v: &View,
        wanted: &[Wanted],
        within: Within,
    ) -> Result<(Option<Vec<FoundFact>>, Vec<u64>), QueryError> {
        let (found, listed) = self.log_within(v, wanted, within)?;
        if v.chunks().files().is_empty() {
            return Ok((found, listed));
        }
        let Some(found) = found else {
            return Ok((None, listed));
        };
        let ranges: Vec<_> = wanted.iter().map(|w| (w.series_id, w.from, w.to)).collect();
        let upto = within.upto.unwrap_or(v.cut().durable).min(v.cut().durable);
        let Some(mut found) = self.split(v, &ranges, upto, found, within.budget)? else {
            return Ok((None, listed));
        };
        found.retain(|f| within.above.is_none_or(|a| f.position > a));
        Ok((Some(found), listed))
    }

    /// [`DurableReader::lookup_within`] from the log alone.
    pub(crate) fn log_within(
        &self,
        v: &View,
        wanted: &[Wanted],
        within: Within,
    ) -> Result<(Option<Vec<FoundFact>>, Vec<u64>), QueryError> {
        // Segments read through their series batches are read without the lookups' lock (Q-1150).
        let (mut l, planned) = self.read_at_cut(
            v,
            |r, lost| r.lookup_planned(wanted, lost, within),
            |(l, _)| (l.stamp, l.durable),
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
        let listed = std::mem::take(&mut l.listed);
        if l.overflowed {
            #[cfg(test)]
            self.overflows.fetch_add(1, Ordering::Relaxed);
            return Ok((None, listed));
        }
        Ok((Some(complete(l, v)?), listed))
    }

    /// About how many facts a lookup of `wanted` would find ([`LogReader::estimate`]); `None` before the lookups' log
    /// reader has listed the segments.
    pub(crate) fn estimate(&self, wanted: &[Wanted]) -> Option<u64> {
        let g = self.lookups.lock().unwrap_or_else(PoisonError::into_inner);
        g.as_ref()?.estimate(wanted)
    }

    /// The last position at or below `v`'s cut whose batch was committed at or before `at` (`spec.md` §2.3 As-of
    /// time); the origin when there is none.
    pub(crate) fn position_at(&self, v: &View, at: i64) -> Result<LogPos, QueryError> {
        let f = self.read_at_cut(
            v,
            |r, lost| r.position_at(at, lost),
            |f| (f.stamp, f.durable),
        )?;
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
        let log = self.at_cut(v, |r, lost| r.lookup_at(&above, lost))?;
        let ranges: Vec<_> = wanted.iter().map(|w| (w.series_id, w.t, w.t)).collect();
        let mut found = self
            .split(v, &ranges, v.cut().durable, log, u64::MAX)?
            .expect("an unbounded budget");
        found.retain(|f| {
            wanted
                .iter()
                .any(|w| w.series_id == f.row.series_id && w.position == f.position)
        });
        Ok(found)
    }

    /// `log`'s facts above C(g) with the compacted files' facts at or below it and at or below `upto` in the
    /// `ranges` (series, from, to), in log order (chunk design 5.1 C2e, V-2); `None` when the files' facts would
    /// pass `budget` bytes. The log is still read below C(g) (Q-4046); its rows there are dropped and the dedup
    /// joins ranges that overlap.
    fn split(
        &self,
        v: &View,
        ranges: &[(u32, i64, i64)],
        upto: LogPos,
        mut log: Vec<FoundFact>,
        budget: u64,
    ) -> Result<Option<Vec<FoundFact>>, QueryError> {
        let chunks = v.chunks();
        if chunks.files().is_empty() {
            return Ok(Some(log));
        }
        log.retain(|f| !chunks.compacted(f.position));
        let mut ranges = ranges.to_vec();
        ranges.sort_unstable();
        ranges.dedup();
        let mut source = self.chunk_source(v, true);
        let mut held = 0u64;
        for &(id, from, to) in &ranges {
            let pass = Pass {
                series: &[id],
                from,
                to,
                above: None,
                upto,
                revisions: true,
            };
            match source.read(&pass, budget.saturating_sub(held), 0)? {
                Read::Rows(rows) => {
                    held += crate::durable::read::cache::held(&rows);
                    log.extend(rows.into_iter().map(|s| FoundFact {
                        position: s.position,
                        received_at: s.received_at,
                        row: s.row,
                    }));
                }
                Read::TooMany => return Ok(None),
            }
        }
        log.sort_by_key(|f| f.position);
        log.dedup_by_key(|f| (f.position, f.row.series_id));
        Ok(Some(log))
    }

    fn at_cut(
        &self,
        v: &View,
        read: impl FnOnce(&mut LogReader, &dyn Fn(u64, u64, u64) -> bool) -> Result<Lookup, ReaderError>,
    ) -> Result<Vec<FoundFact>, QueryError> {
        let l = self.read_at_cut(v, read, |l| (l.stamp, l.durable))?;
        complete(l, v)
    }

    /// `read` on the lookups' log reader, opened at the first, with the regions taken as lost at `v`: those the
    /// manifest records and those the process found.
    fn with_lookups<T>(
        &self,
        v: &View,
        read: impl FnOnce(&mut LogReader, &dyn Fn(u64, u64, u64) -> bool) -> Result<T, ReaderError>,
    ) -> Result<T, QueryError> {
        let mut g = self.lookups.lock().unwrap_or_else(PoisonError::into_inner);
        if g.is_none() {
            *g = Some(
                self.second_reader()
                    .map_err(|e| query_error(&self.dir, e))?,
            );
        }
        let reader = g.as_mut().expect("opened above");
        reader.serve_through(v.chunks().through());
        let recorded = v.lost_ranges();
        let skip = |file_id: u64, start: u64, end: u64| {
            let in_recorded = |f: u64, a: u64, z: u64| {
                recorded.iter().any(|l| {
                    l.file_id == f && l.offset <= a && z <= l.offset.saturating_add(l.length)
                })
            };
            self.latch.judge(in_recorded, file_id, start, end)
        };
        read(reader, &skip).map_err(|e| query_error_at(&self.dir, e, v.cut().epoch))
    }

    fn read_at_cut<T>(
        &self,
        v: &View,
        read: impl FnOnce(&mut LogReader, &dyn Fn(u64, u64, u64) -> bool) -> Result<T, ReaderError>,
        mark: impl FnOnce(&T) -> (LogStamp, LogPos),
    ) -> Result<T, QueryError> {
        #[cfg(test)]
        self.lookups_made.fetch_add(1, Ordering::Relaxed);
        let l = self.with_lookups(v, read)?;
        let cut = v.cut();
        let (stamp, durable) = mark(&l);
        #[cfg(test)]
        if self
            .expire_lookups
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1))
            .is_ok()
        {
            return Err(QueryError::CutExpired);
        }
        if stamp != cut.stamp
            || durable.generation != cut.durable.generation
            || durable < cut.durable
        {
            return Err(QueryError::CutExpired);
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
        let read = latest::rows_for(self, v, id, k, now, first)?;
        let mut rows = self.rows.lock().unwrap_or_else(PoisonError::into_inner);
        rows.extend(read);
        Ok(hit(&rows))
    }

    /// Counts a live value found in the log because a state could not tell.
    pub(crate) fn count_search(&self) {
        self.searches.fetch_add(1, Ordering::Relaxed);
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
