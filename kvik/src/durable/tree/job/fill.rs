//! The backfill in bounded units (design tree-memory section 6 Rebuild, backfill; Q-2651): one series' facts of one
//! day a unit, into a [`Backfill`] that publishes one settled period (or today and up) in one root. An empty range is
//! followed by probes below it, one series a unit over windows doubling from a day, to the next fact or to the end
//! of the facts, which the walk then covers. It is kept across checkpoints whose dirty keys miss the span it relies
//! on, and dropped at a stop like a merge.

use std::time::Duration;

use kvik_model::summary::Params;
use kvik_tree::part::Entry;
use kvik_tree::root::{Covered, Root};
use kvik_tree::set::{self, DAY, QUARTER, settled_period};
use kvik_tree::write::{Backfill, TreeFiles, backfill_cover, rollup_entries, series_entries};

use super::maintain::served;
use super::{POLICY, facts_of, stored};
use crate::durable::read::latest;
use crate::durable::read::view::View;
use crate::durable::reader::DurableReader;
use crate::durable::reader::facts::plan;
use crate::durable::windows;
use crate::read::View as ReadView;
use crate::series::SeriesKey;
use crate::types::SeriesId;

/// The facts one unit reads of one series: a few roll-up spans of two hours (Q-2651).
const PIECE: i64 = 6 * 3_600_000_000_000;
/// The widest window a probe below an empty range reads, from [`PIECE`] doubling, before it reads everything below
/// (Q-2651).
const PROBE_MAX: i64 = 1_024 * DAY;

/// A backfill walk in hand.
pub(crate) struct Fill {
    task: Backfill,
    wall: i64,
    /// The upper end of the cover it extends; `None` for no bound.
    to: Option<i64>,
    /// Facts are read over `[from, read_to)`, day by day.
    from: i64,
    read_to: i64,
    /// The lowest time its plan relies on: a dirty key at or above it, below `to`, drops it.
    lo: i64,
    /// The served series, ascending, and where the walk is among them.
    ids: Vec<u64>,
    at: usize,
    day: i64,
    /// The series in hand's quarter-hour entries, rolled up once its range is read.
    base: Vec<(u8, Entry)>,
    /// `covered` once published, which says what the entries are written for.
    probe: Root,
    /// `Some(window)` while probing below `from` for the next fact, with the latest found so far.
    probing: Option<(i64, Option<i64>)>,
}

fn day_floor(t: i64) -> i64 {
    t - t.rem_euclid(DAY)
}

impl Fill {
    /// Plans the walk over the range `backfill_next` names; `None` once nothing is left to cover.
    pub(super) fn plan(
        files: &mut TreeFiles,
        v: &View,
        range: (Option<i64>, Option<i64>),
        wall: i64,
    ) -> Result<Fill, String> {
        let root = files.root().clone();
        let ids = served(v, &root);
        let from = range.0.ok_or("a backfill range has a lower bound")?;
        let read_to = match range.1 {
            Some(b) => b,
            None => {
                let mut hi = from;
                for &id in &ids {
                    if let Some(t) = latest_t(v, id)? {
                        hi = hi.max(day_floor(t).saturating_add(DAY));
                    }
                }
                hi
            }
        };
        let mut f = Fill {
            task: files.begin_backfill(wall),
            wall,
            to: range.1,
            from,
            read_to,
            lo: from,
            ids,
            at: 0,
            day: from,
            base: Vec::new(),
            probe: root,
            probing: None,
        };
        f.reach(from);
        Ok(f)
    }

    fn reach(&mut self, from: i64) {
        self.from = from;
        self.day = from;
        self.at = 0;
        self.lo = self.lo.min(from);
        self.probe.covered = self
            .probe
            .covered
            .iter()
            .copied()
            .chain(self.cover(Some(from)))
            .collect();
    }

    fn cover(&self, from: Option<i64>) -> Vec<Covered> {
        backfill_cover(&self.probe.levels, from, self.to, self.wall, &POLICY)
    }

    /// The probe window, how many series it has probed and the walk's `from`, while probing.
    #[cfg(test)]
    pub(super) fn probed(&self) -> Option<(i64, usize, i64)> {
        self.probing.map(|(w, _)| (w, self.at, self.from))
    }

    /// Whether a dirty key of a checkpoint makes the walk's plan stale: any series, as one served after the plan
    /// gets its quarter-hours from the checkpoint and its roll-ups only from a walk (Q-2681).
    pub(super) fn touched_by(&self, quarter: i64) -> bool {
        quarter.saturating_add(QUARTER) > self.lo && self.to.is_none_or(|t| quarter < t)
    }

    /// One unit; `Ok(None)` once the walk has published or must be planned again.
    pub(super) fn unit(
        mut self,
        files: &mut TreeFiles,
        r: &DurableReader,
        v: &View,
        now: Duration,
    ) -> Result<Option<Fill>, String> {
        if let Some((window, found)) = self.probing {
            if let Some(&id) = self.ids.get(self.at) {
                let a = if window >= PROBE_MAX {
                    i64::MIN
                } else {
                    self.from.saturating_sub(window)
                };
                // A series with nothing at or above `from` has its newest fact below it at `latest_t`, unread; the
                // plan then relies on `(t, from)` holding nothing, so `lo` drops with every arm.
                self.lo = self.lo.min(a);
                let last = match latest_t(v, id)? {
                    None => None,
                    Some(t) if t < self.from => Some(t),
                    Some(_) => {
                        series_facts(r, v, id, a, self.from)?.and_then(|fs| fs.last().map(|f| f.t))
                    }
                };
                self.probing = Some((window, found.max(last)));
                self.at += 1;
                return Ok(Some(self));
            }
            let a = self.from.saturating_sub(window);
            match found {
                Some(t) if t >= a || window >= PROBE_MAX => {
                    let (ps, pl) = settled_period(t, self.wall, &POLICY)
                        .ok_or_else(|| format!("no period holds {t}"))?;
                    let pe = ps.saturating_add(i64::try_from(pl).unwrap_or(i64::MAX));
                    let (from, to) = if pe <= self.from {
                        (ps, pe)
                    } else {
                        (day_floor(t), self.from)
                    };
                    self.probing = None;
                    self.read_to = to;
                    self.reach(from);
                }
                None if window >= PROBE_MAX => {
                    let cover = self.cover(None);
                    files
                        .finish_backfill(self.task, cover, now)
                        .map_err(|e| e.to_string())?;
                    return Ok(None);
                }
                _ => {
                    self.probing = Some((window.saturating_mul(2), found));
                    self.at = 0;
                }
            }
            return Ok(Some(self));
        }
        if let Some(&id) = self.ids.get(self.at) {
            if self.day < self.read_to {
                let b = self.day.saturating_add(PIECE).min(self.read_to);
                self.write_piece(files, r, v, id, b)?;
                self.day = b;
            }
            if self.day >= self.read_to {
                self.end_series(files, v, id)?;
                self.at += 1;
                self.day = self.from;
            }
            return Ok(Some(self));
        }
        if self.task.is_empty() {
            self.probing = Some((PIECE, None));
            self.at = 0;
            return Ok(Some(self));
        }
        let cover = self.cover(Some(self.from));
        files
            .finish_backfill(self.task, cover, now)
            .map_err(|e| e.to_string())?;
        Ok(None)
    }

    /// Folds series `id`'s facts of `[self.day, b)` and pushes the folded levels' entries the walk covers.
    fn write_piece(
        &mut self,
        files: &mut TreeFiles,
        r: &DurableReader,
        v: &View,
        id: u64,
        b: i64,
    ) -> Result<(), String> {
        let Some((p, levels)) = self.levels(v, id) else {
            return Ok(());
        };
        let Some(facts) = series_facts(r, v, id, self.day, b)? else {
            return Ok(());
        };
        let np = crate::fold::node_params(&p);
        let probe = &self.probe;
        let folded: Vec<u8> = levels.iter().map(|l| l.id).collect();
        let keep = |l: u8, a: i64, b: i64| folded.contains(&l) && set::covered(probe, l, a, b);
        let quarter = levels.iter().find(|l| l.width == QUARTER).map(|l| l.id);
        let mut out = Vec::new();
        for (l, e) in series_entries(&probe.levels, &levels, &np, &facts, keep) {
            if Some(l) == quarter {
                self.base.push((l, e.clone()));
            }
            out.push((self.period(e.start)?, l, e));
        }
        files
            .backfill_push(&mut self.task, id, out)
            .map_err(|e| e.to_string())
    }

    /// Pushes the roll-ups over the series in hand's quarter-hour entries, its pieces being whole roll-up spans.
    fn end_series(&mut self, files: &mut TreeFiles, v: &View, id: u64) -> Result<(), String> {
        let base = std::mem::take(&mut self.base);
        if base.is_empty() {
            return Ok(());
        }
        let Some((p, _)) = self.levels(v, id) else {
            return Ok(());
        };
        let np = crate::fold::node_params(&p);
        let probe = &self.probe;
        let keep = |l: u8, a: i64, b: i64| set::covered(probe, l, a, b);
        let mut out = Vec::new();
        for (l, e) in rollup_entries(&probe.levels, &np, &base, keep) {
            out.push((self.period(e.start)?, l, e));
        }
        files
            .backfill_push(&mut self.task, id, out)
            .map_err(|e| e.to_string())
    }

    fn levels(&self, v: &View, id: u64) -> Option<(Params, Vec<kvik_tree::Level>)> {
        let registry = v.latest().registry();
        let series = u32::try_from(id).ok().and_then(|i| registry.get(i))?;
        let p = windows::params(&series.def);
        let levels = stored(&p, &self.probe.levels);
        (!levels.is_empty()).then_some((p, levels))
    }

    fn period(&self, t: i64) -> Result<(i64, u64), String> {
        settled_period(t, self.wall, &POLICY).ok_or_else(|| format!("no period holds {t}"))
    }
}

fn latest_t(v: &View, id: u64) -> Result<Option<i64>, String> {
    let id = u32::try_from(id).map_err(|e| e.to_string())?;
    let info = latest::series(v, &SeriesKey::Id(SeriesId(id))).map_err(|e| e.to_string())?;
    Ok(info.latest_t.map(|t| t.0))
}

/// Series `id`'s facts with `t` in `[a, b)` at `v`'s cut; `None` for a series no longer in the registry.
fn series_facts(
    r: &DurableReader,
    v: &View,
    id: u64,
    a: i64,
    b: i64,
) -> Result<Option<Vec<kvik_tree::write::Fact>>, String> {
    let registry = v.latest().registry();
    let Some(series) = u32::try_from(id).ok().and_then(|i| registry.get(i)) else {
        return Ok(None);
    };
    if a >= b {
        return Ok(Some(Vec::new()));
    }
    let plan =
        plan(r, v, &[SeriesId(series.def.id)], ReadView::Current).map_err(|e| e.to_string())?;
    facts_of(r, v, &plan, series, a, b - 1).map(Some)
}
