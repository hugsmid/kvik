//! The one-pass checkpoint walk (Q-3505): a UTC day at a time, every dirty series of a slab of
//! quarter-hours read in one lookup and folded, then each series' day pushed in ascending id, so that a bulk-loaded
//! store is read once rather than once per series. It writes the parts the per-series walk writes
//! ([`Checkpoint::push_day`]).

use std::collections::BTreeSet;

use kvik_tree::set::{DAY, QUARTER};
use kvik_tree::write::{Checkpoint, SeriesAt, TreeFiles};

use super::{Writes, facts_from};
use crate::durable::index::Stored;
use crate::durable::read::source::each_row;
use crate::durable::read::view::View;
use crate::durable::reader::DurableReader;
use crate::durable::reader::facts::plan;
use crate::durable::windows;
use crate::read::View as ReadView;
use crate::types::SeriesId;

/// Where the walk stands: the days it writes, the day in hand, its first quarter not yet folded, and each series'
/// folded entries of that day.
pub(super) struct DayPass {
    days: Vec<i64>,
    d: usize,
    next: i64,
    at: Vec<SeriesAt>,
}

impl DayPass {
    pub(super) fn new(series: &[Writes]) -> Self {
        let days: Vec<i64> = series
            .iter()
            .flat_map(|w| w.quarters.iter().map(|&q| q - q.rem_euclid(DAY)))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        DayPass {
            next: days.first().copied().unwrap_or(0),
            days,
            d: 0,
            at: series.iter().map(|_| SeriesAt::default()).collect(),
        }
    }

    pub(super) fn done(&self) -> bool {
        self.d >= self.days.len()
    }
}

/// `w`'s dirty quarters in `[from, to)`.
fn within(w: &Writes, from: i64, to: i64) -> &[i64] {
    let a = w.quarters.partition_point(|&q| q < from);
    let b = w.quarters.partition_point(|&q| q < to);
    &w.quarters[a..b]
}

/// One unit: folds slabs of about `piece` series-quarters in all (at least one slab), pushing each day once its last
/// slab is folded; true once every day is pushed.
pub(super) fn unit(
    pass: &mut DayPass,
    c: &mut Checkpoint,
    files: &TreeFiles,
    r: &DurableReader,
    v: &View,
    series: &[Writes],
    piece: usize,
) -> Result<bool, String> {
    let registry = v.latest().registry();
    let params = |id: u32| {
        let s = registry.get(id).ok_or("a dirty series left the registry")?;
        Ok::<_, String>((crate::fold::node_params(&windows::params(&s.def)), s))
    };
    let mut left = piece.max(1);
    while left > 0 && !pass.done() {
        let day = pass.days[pass.d];
        let end = day + DAY;
        let from = series
            .iter()
            .filter_map(|w| within(w, pass.next, end).first().copied())
            .min();
        let Some(from) = from else {
            for (w, at) in series.iter().zip(pass.at.iter_mut()) {
                if !within(w, day, end).is_empty() {
                    let (np, _) = params(w.id)?;
                    c.push_day(files, u64::from(w.id), &np, at)
                        .map_err(|e| e.to_string())?;
                }
            }
            pass.d += 1;
            pass.next = pass.days.get(pass.d).copied().unwrap_or(end);
            continue;
        };
        let n = series
            .iter()
            .filter(|w| !within(w, from, end).is_empty())
            .count();
        let len = i64::try_from((left / n).max(1)).unwrap_or(i64::MAX);
        let to = from.saturating_add(len.saturating_mul(QUARTER)).min(end);
        let members: Vec<usize> = (0..series.len())
            .filter(|&i| !within(&series[i], from, to).is_empty())
            .collect();
        let ids: Vec<SeriesId> = members.iter().map(|&i| SeriesId(series[i].id)).collect();
        let plan = plan(r, v, &ids, ReadView::Current).map_err(|e| e.to_string())?;
        let mut rows: Vec<Vec<Stored>> = members.iter().map(|_| Vec::new()).collect();
        each_row(r, v, &plan, from, to - 1, |s| {
            if let Ok(k) = ids.binary_search(&SeriesId(s.row.series_id)) {
                rows[k].push(s);
            }
        })
        .map_err(|e| e.to_string())?;
        let held: usize = rows.iter().map(Vec::len).sum();
        let mut folded = 0;
        for (&i, rows) in members.iter().zip(rows) {
            let w = &series[i];
            let qs = within(w, from, to);
            let (np, s) = params(w.id)?;
            let facts = facts_from(s, rows);
            c.fold_quarters(&np, &w.levels, qs, &facts, held, &mut pass.at[i]);
            folded += qs.len();
        }
        left = left.saturating_sub(folded);
        pass.next = to;
    }
    Ok(pass.done())
}
