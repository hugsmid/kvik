//! What a state's fold did not read (Q-13608): positions in a released prefix, in a lost range, or of a file listed
//! again, whose facts only the compacted files may hold. Each series with a fact there is bounded by its greatest `t`
//! in the files' indexes: a candidate at or below the bound may not be the live fact.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU64, Ordering};

use super::*;
use crate::durable::read::chunks::{Chunks, LiveFile, linear};

/// First and last position of a range, as numbers.
type Range = (u128, u128);

/// See the module documentation.
#[derive(Clone, Debug, Default)]
pub(super) struct Below {
    /// The ranges the fold passed over so far. One wider than what was missed costs a search, never an answer.
    gaps: Vec<Range>,
    /// The last position taken, or what the directory covers.
    taken: LogPos,
    /// The ranges the bounds are of, and the catalogue's epoch.
    asked: Vec<Range>,
    epoch: u64,
    /// Live files whose index is in `bounds`.
    read: Arc<BTreeSet<(u32, u64)>>,
    bounds: Arc<BTreeMap<u32, i64>>,
    /// The greatest `t` of any fact of the files whose index could not be read: a bound of every series.
    unread: Option<i64>,
    /// Another number for each change of the bounds, 0 while there is no compacted file.
    version: u64,
}

/// Nothing in `f` has a greater `t`, by its publish record.
fn top(f: &LiveFile) -> i64 {
    let l = &f.layout;
    let end = l.period_start.saturating_add(l.period_len);
    end.saturating_sub(1).min(l.max_reach)
}

impl Below {
    pub(super) fn seeded(through: LogPos) -> Self {
        Below {
            taken: through,
            ..Self::default()
        }
    }

    pub(super) fn batch(&mut self, first: LogPos, last: LogPos) {
        let next = linear(self.taken) + 1;
        if linear(first) > next {
            self.gaps.push((next, linear(first) - 1));
        }
        self.taken = last;
    }

    /// Positions above `above` may be given again.
    pub(super) fn void(&mut self, above: LogPos) {
        self.taken = self.taken.min(above);
    }

    /// Brings the bounds to the files of `chunks`, for a fold up to `durable`; `whole` with no trust in the fold.
    /// `newest` reads a file's greatest `t` by series over the chunks that its argument takes.
    pub(super) fn meet<E>(
        &mut self,
        chunks: &Chunks,
        durable: LogPos,
        whole: bool,
        mut newest: impl FnMut(
            &LiveFile,
            &dyn Fn(LogPos, LogPos) -> bool,
        ) -> Result<BTreeMap<u32, i64>, E>,
    ) {
        let asked = if chunks.files().is_empty() {
            Vec::new()
        } else if whole {
            vec![(0, u128::MAX)]
        } else {
            let tail = (linear(self.taken) + 1, linear(durable));
            let back = chunks.back().iter().map(|(a, b)| (linear(*a), linear(*b)));
            let ranges = self.gaps.iter().copied().chain([tail]).chain(back);
            ranges.filter(|(a, b)| a <= b).collect()
        };
        let same = asked == self.asked;
        if same && self.unread.is_none() && self.epoch == chunks.epoch() {
            return;
        }
        self.epoch = chunks.epoch();
        let mut changed = !same || (self.version == 0 && !chunks.files().is_empty());
        if !same {
            self.read = Arc::default();
            self.bounds = Arc::default();
            self.asked = asked;
        }
        let meets = |a: LogPos, b: LogPos| {
            let (a, b) = (linear(a), linear(b));
            self.asked.iter().any(|(from, to)| a <= *to && *from <= b)
        };
        let mut read = BTreeSet::new();
        let mut unread = None;
        for f in chunks.files() {
            if f.layout.fact_count == 0 || !meets(f.range.0, f.range.1) {
                continue;
            }
            let key = (f.generation, f.file_id);
            if !self.read.contains(&key) {
                let Ok(found) = newest(f, &meets) else {
                    unread = unread.max(Some(top(f)));
                    continue;
                };
                changed |= !found.is_empty();
                let bounds = Arc::make_mut(&mut self.bounds);
                for (id, t) in found {
                    let b = bounds.entry(id).or_insert(t);
                    *b = t.max(*b);
                }
            }
            read.insert(key);
        }
        self.read = Arc::new(read);
        changed |= unread != self.unread;
        self.unread = unread;
        if changed {
            // Unique in the process: a reader keeps what it searched for across a new seed.
            static NEXT: AtomicU64 = AtomicU64::new(1);
            self.version = NEXT.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// No fact of series `id` that the fold did not read has a greater `t`; `None` when there is none.
    pub(super) fn bound(&self, id: u32) -> Option<i64> {
        self.bounds.get(&id).copied().max(self.unread)
    }

    /// The greatest `t` of series `id` in the indexes read: that of a fact.
    pub(super) fn newest(&self, id: u32) -> Option<i64> {
        self.bounds.get(&id).copied()
    }

    pub(super) fn version(&self) -> u64 {
        self.version
    }
}

impl Latest {
    /// The series unsure at `now` with no fact later than it, each asked at its latest `t`: its live fact is there
    /// or earlier. One that a file with an unread index may hold is left out.
    fn asked(&self, now: i64) -> Vec<Wanted> {
        let state = |id: u32| self.series.get(&id).map(|h| &h.state);
        let ids: BTreeSet<u32> = self
            .series
            .iter()
            .map(|(id, _)| id)
            .chain(self.below.bounds.keys())
            .copied()
            .collect();
        ids.into_iter()
            .filter_map(|id| {
                let p = windows::params(&self.registry.get(id)?.def);
                let t = state(id)
                    .and_then(|s| s.latest().0)
                    .max(self.below.newest(id));
                let within =
                    t > self.below.unread && t <= Some(now) && p.timing != KmTiming::Forecast;
                let unsure = within
                    && !state(id).is_some_and(State::ahead_unsure)
                    && matches!(self.judge(id, self.versioned(id), &p, now), Judged::Unsure);
                let t = t.filter(|_| unsure)?;
                Some(Wanted {
                    series_id: id,
                    from: t,
                    to: t,
                })
            })
            .collect()
    }
}

/// The first time under these bounds, reads the facts of every [`Latest::asked`] series in one lookup,
/// and keeps each that is the live fact at `now`. The rest are searched for alone, and so is each when the lookup
/// fails, so that a place that cannot be read fails only the series that may lie there.
pub(super) fn seek(r: &DurableReader, v: &View, now: i64) -> Result<(), QueryError> {
    let latest = v.latest();
    let version = latest.below.version();
    if latest.passed_over || version == 0 || !r.first_under(version) {
        return Ok(());
    }
    let wanted = latest.asked(now);
    if wanted.is_empty() {
        return Ok(());
    }
    let facts = match r.lookup(v, &wanted) {
        Ok(facts) => facts,
        Err(QueryError::CutExpired) => {
            r.first_under(0);
            return Err(QueryError::CutExpired);
        }
        Err(_) => return Ok(()),
    };
    let mut by: BTreeMap<u32, Vec<FoundFact>> = BTreeMap::new();
    for f in facts {
        by.entry(f.row.series_id).or_default().push(f);
    }
    for (id, facts) in by {
        let Some(series) = registry(v).get(id) else {
            continue;
        };
        let p = windows::params(&series.def);
        let versioned = latest.versioned(id);
        let found = current(facts, versioned)
            .into_values()
            .next()
            .filter(|s| windows::may_be_live(series, &p, s, now));
        if found.is_some() {
            r.keep_searched(
                id,
                Searched {
                    facts: latest.fact_count(id),
                    stamp: v.state().stamp,
                    bounds: version,
                    losses: losses_known(v),
                    from: now,
                    until: i64::MAX,
                    found,
                },
            );
        }
    }
    Ok(())
}
