//! The latest `t` and the lateness reference of the series of a lost file, from the facts left (Q-13850): the files still
//! live and the kept log, searched back from the times known before in spans that double.
//!
//! A new `DurableReader` is refused beside a second damaged file (Q-13114), so the sources are read directly, and no
//! file met damaged here is marked: a check or a reader does that.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use kvik_log::facts::FactRow;
use kvik_log::reader::{LogReader, ReaderError, Wanted, Within};

use super::super::LogPos;
use super::super::state::Times;
use super::Judged;
use crate::durable::history::WINDOW_SPAN;
use crate::durable::loss::{Latch, recorded_holds};
use crate::durable::read::chunk_source::{Carried, ChunkSource, times_in};
use crate::durable::read::chunks::{Chunks, LiveFile};
use crate::durable::read::source::{Pass, Read, Source};
use crate::durable::start::log_reader;
use crate::env::Env;

/// Series looked for together, by one lookup in the log a round.
const GROUP: usize = 64;
/// The most rounds of one call, the series not done keeping their bounds; and the most bytes of facts one read keeps,
/// more making its span shorter.
const LIMITS: (usize, u64) = (1_024, 8 << 20);

fn limits() -> (usize, u64) {
    #[cfg(test)]
    return LIMITED.get();
    #[cfg(not(test))]
    LIMITS
}

#[cfg(test)]
thread_local! {
    /// [`LIMITS`] on this thread.
    pub(crate) static LIMITED: std::cell::Cell<(usize, u64)> = const { std::cell::Cell::new(LIMITS) };
    /// Series looked for, and rounds made, on this thread.
    pub(crate) static LOOKED: std::cell::Cell<(usize, usize)> = const { std::cell::Cell::new((0, 0)) };
}

/// What is left of the store once the file is recorded lost.
pub(crate) struct Left<'a> {
    pub(crate) env: &'a Env,
    pub(crate) dir: &'a Path,
    pub(crate) store_id: [u8; 16],
    pub(crate) latch: &'a Latch,
    /// The files live after the loss.
    pub(crate) chunks: Chunks,
    /// The names of the series judged, where known.
    pub(crate) names: BTreeMap<u32, String>,
}

/// A series looked for: nothing of it is left above `to` but what `got` holds.
struct Look {
    id: u32,
    to: i64,
    got: Times,
    /// Some fact counted for the lateness reference before the loss.
    referred: bool,
}

/// Why a round found nothing out.
enum Stop {
    /// The span held more than [`LIMITS`] allow.
    TooMany,
    /// What is left cannot be read.
    Unread,
}

/// The least and greatest `t` of some series.
type Extents = BTreeMap<u32, (i64, i64)>;

/// What the index of each live file read says of the series judged, and of no other: a file may list many more.
struct Indexes {
    judged: BTreeSet<u32>,
    /// By file id; `None` once the file could not be read.
    files: BTreeMap<u64, Option<Extents>>,
}

impl Judged<'_> {
    /// Finds the times of the facts left of each series judged. One whose facts left cannot all be read as far back as
    /// its times keeps its bounds.
    pub(crate) fn times_left(&mut self, left: &Left<'_>) {
        if self.bounds().is_empty() {
            return;
        }
        let Ok(mut log) = log_reader(left.dir, left.env) else {
            return;
        };
        let through = self.through();
        let mut looks: Vec<Look> = self
            .bounds()
            .iter()
            .filter_map(|(&id, b)| {
                Some(Look {
                    id,
                    to: b.latest?,
                    got: Times::default(),
                    referred: b.reference.is_some(),
                })
            })
            .collect();
        let mut indexes = Indexes {
            judged: looks.iter().map(|l| l.id).collect(),
            files: BTreeMap::new(),
        };
        let mut rounds = 0;
        for group in looks.chunks_mut(GROUP) {
            left.group(group, &mut log, &mut indexes, &mut rounds, through, |l| {
                self.found(l.id, l.got);
            });
        }
        #[cfg(test)]
        LOOKED.set((LOOKED.get().0 + looks.len(), LOOKED.get().1 + rounds));
        // A lease left behind ends by itself.
        let _ = log.close();
    }
}

impl Left<'_> {
    /// Calls `found` with each look of `group` that ends with every fact it asks for read.
    fn group(
        &self,
        group: &mut [Look],
        log: &mut LogReader,
        indexes: &mut Indexes,
        rounds: &mut usize,
        through: LogPos,
        mut found: impl FnMut(&Look),
    ) {
        let mut open: Vec<&mut Look> = group.iter_mut().collect();
        let mut span = WINDOW_SPAN;
        while !open.is_empty() && *rounds < limits().0 {
            *rounds += 1;
            let wanted: Vec<Wanted> = open
                .iter()
                .map(|l| Wanted {
                    series_id: l.id,
                    from: l.to.saturating_sub(span),
                    to: l.to,
                })
                .collect();
            let mut got = match self.in_log(log, &wanted, through) {
                Ok(got) => got,
                Err(Stop::TooMany) if span > 1 => {
                    span /= 4;
                    continue;
                }
                Err(_) => return,
            };
            let mut dense = false;
            open = open
                .into_iter()
                .zip(&wanted)
                .zip(&mut got)
                .filter_map(|((l, w), got)| {
                    let mut got = got.take()?;
                    // Facts below what the log answers with change nothing.
                    let enough = if l.referred {
                        got.reference
                    } else {
                        got.latest
                    };
                    let above = Wanted {
                        from: w.from.max(enough.unwrap_or(i64::MIN)),
                        ..*w
                    };
                    match self.in_files(&above, indexes, through, &mut got) {
                        Ok(()) => {}
                        Err(Stop::TooMany) if span > 1 => {
                            dense = true;
                            return Some(l);
                        }
                        Err(_) => return None,
                    }
                    l.got.latest = l.got.latest.max(got.latest);
                    l.got.reference = got.reference;
                    let done = l.got.latest.is_some() && (!l.referred || got.reference.is_some());
                    if done || w.from == i64::MIN {
                        found(l);
                        return None;
                    }
                    l.to = w.from - 1;
                    Some(l)
                })
                .collect();
            span = if dense {
                span / 4
            } else {
                span.max(1).saturating_mul(2)
            };
        }
    }

    /// The times of the facts of the log above C(g) and up to `through` in each range of `wanted`; `None` for a range
    /// not every place of which could be read.
    fn in_log(
        &self,
        log: &mut LogReader,
        wanted: &[Wanted],
        through: LogPos,
    ) -> Result<Vec<Option<Times>>, Stop> {
        let recorded = log.lost_ranges().to_vec();
        let mark = self.latch.followed_by(log);
        let lost = |f, a, z| {
            let recorded = |f, a, z| recorded_holds(&recorded, f, a, z);
            self.latch.judge(mark, recorded, f, a, z)
        };
        // Below C(g) the log may be released, and the files serve it (Q-12942).
        let spans = self.chunks.tail_spans(None, through);
        let within = Within {
            budget: limits().1,
            above: spans.first().map_or(Some(through), |s| s.0),
            upto: Some(through),
            expect: 0,
        };
        log.serve_through(self.chunks.through());
        let mut read = log.lookup_within(wanted, &lost, within);
        if let Err(ReaderError::Released { .. }) = read {
            read = log.lookup_within(wanted, &lost, within);
        }
        let l = read.map_err(|_| Stop::Unread)?;
        // Released since the files were listed, or gone: the facts are in neither.
        let gone = l
            .released
            .is_some_and(|e| self.chunks.epoch() < e || self.chunks.through().is_empty());
        if gone || l.vanished > 0 || l.durable < through {
            return Err(Stop::Unread);
        }
        if l.overflowed {
            return Err(Stop::TooMany);
        }
        let mut by: BTreeMap<u32, Times> = BTreeMap::new();
        for f in l
            .facts
            .iter()
            .filter(|f| !self.chunks.compacted(f.position))
        {
            by.entry(f.row.series_id).or_default().take(&f.row);
        }
        let times = wanted.iter().map(|w| by.remove(&w.series_id));
        Ok(times
            .zip(&l.complete)
            .map(|(t, whole)| whole.then(|| t.unwrap_or_default()))
            .collect())
    }

    /// Adds to `got` the times of the facts the files hold in the range `w`.
    fn in_files(
        &self,
        w: &Wanted,
        indexes: &mut Indexes,
        through: LogPos,
        got: &mut Times,
    ) -> Result<(), Stop> {
        let mut hold = Vec::new();
        for f in self.chunks.files().iter().filter(|f| self.may_hold(f, w)) {
            let index = indexes.files.entry(f.file_id).or_insert_with(|| {
                let key = (f.generation, f.file_id);
                let judged = |id| indexes.judged.contains(&id);
                times_in(&*self.env.fs, self.dir, self.store_id, key, judged)
            });
            let index = index.as_ref().ok_or(Stop::Unread)?;
            if index
                .get(&w.series_id)
                .is_some_and(|&(a, z)| a <= w.to && w.from <= z)
            {
                hold.push(f.clone());
            }
        }
        if hold.is_empty() {
            return Ok(());
        }
        let mut source = ChunkSource {
            fs: &*self.env.fs,
            dir: self.dir,
            store_id: self.store_id,
            chunks: &self.chunks.with_files(hold),
            history: true,
            latch: &Latch::default(),
            blocks: 0,
            carried: &Carried::default(),
        };
        let pass = Pass {
            series: &[w.series_id],
            from: w.from,
            to: w.to,
            above: None,
            upto: through,
            revisions: true,
        };
        match source.read(&pass, limits().1, 0) {
            Ok(Read::Rows(rows)) => rows.iter().for_each(|r| got.take(&r.row)),
            Ok(Read::TooMany) => return Err(Stop::TooMany),
            Err(_) => return Err(Stop::Unread),
        }
        Ok(())
    }

    /// Whether `f`, by what its publish record says, may hold a fact of the range `w`.
    fn may_hold(&self, f: &LiveFile, w: &Wanted) -> bool {
        let l = &f.layout;
        let end = l.period_start.saturating_add(l.period_len);
        let named = |(a, z): &(String, String)| {
            let name = self.names.get(&w.series_id);
            name.is_none_or(|n| a <= n && n <= z)
        };
        l.period_start <= w.to && w.from < end && l.name_range.as_ref().is_none_or(named)
    }
}

impl Times {
    fn take(&mut self, f: &FactRow) {
        self.latest = self.latest.max(Some(f.t));
        if !f.flags.future && !f.flags.unsynced_clock {
            self.reference = self.reference.max(Some(f.t));
        }
    }
}
