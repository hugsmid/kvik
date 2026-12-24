//! The one-pass checkpoint walk (Q-3505): a UTC day at a time, every dirty series of a slab of
//! quarter-hours read in one lookup and folded, then each series' day pushed in ascending id, so that a bulk-loaded
//! store is read once rather than once per series. The day is walked once for each group of series whose folded day
//! fits half the work memory (Q-3505), the groups in ascending id. It writes the parts the per-series walk writes
//! ([`Checkpoint::push_day`]).

use std::collections::BTreeSet;
use std::ops::Range;

use kvik_tree::part::ENTRY_WEIGHT;
use kvik_tree::set::{DAY, QUARTER};
use kvik_tree::write::{Checkpoint, Fact, SeriesAt, TreeFiles};

use super::losses::report;
use super::{Writes, facts_from};
use crate::durable::index::Stored;
use crate::durable::read::source::each_row;
use crate::durable::read::view::View;
use crate::durable::reader::DurableReader;
use crate::durable::reader::facts::plan;
use crate::durable::windows;
use crate::read::View as ReadView;
use crate::types::SeriesId;

/// Where the walk stands: the days it writes, the day in hand, the group of series in hand, its first quarter not yet
/// folded, and the folded entries of the group's series for that day.
pub(super) struct DayPass {
    days: Vec<i64>,
    d: usize,
    groups: Vec<Range<usize>>,
    g: usize,
    next: i64,
    at: Vec<SeriesAt>,
}

/// Splits `series` into runs whose folded day, at [`ENTRY_WEIGHT`] for each node of each dirty quarter of its busiest
/// day, is at most `budget` bytes; a series heavier than that is a run alone.
fn groups(series: &[Writes], budget: usize) -> Vec<Range<usize>> {
    let cost = |w: &Writes| {
        let mut busiest = 0;
        let mut run = 0;
        let mut day = i64::MIN;
        for &q in &w.quarters {
            let Some(d) = kvik_tree::span_start(q, DAY) else {
                continue;
            };
            run = if d == day { run + 1 } else { 1 };
            day = d;
            busiest = busiest.max(run);
        }
        let per_quarter: i64 = w.levels.iter().map(|l| QUARTER / l.width).sum();
        busiest * usize::try_from(per_quarter + 1).unwrap_or(1) * ENTRY_WEIGHT
    };
    let mut out = Vec::new();
    let (mut from, mut held) = (0, 0);
    for (i, w) in series.iter().enumerate() {
        let c = cost(w);
        if i > from && held + c > budget {
            out.push(from..i);
            (from, held) = (i, 0);
        }
        held += c;
    }
    if from < series.len() {
        out.push(from..series.len());
    }
    out
}

impl DayPass {
    /// A walk of `series`, each group's folded day within `budget` bytes.
    pub(super) fn new(series: &[Writes], budget: usize) -> Self {
        let days: Vec<i64> = series
            .iter()
            .flat_map(|w| {
                w.quarters
                    .iter()
                    .filter_map(|&q| kvik_tree::span_start(q, DAY))
            })
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let groups = groups(series, budget);
        let first = groups.first().cloned().unwrap_or(0..0);
        DayPass {
            next: days.first().copied().unwrap_or(0),
            days,
            d: 0,
            at: first.map(|_| SeriesAt::default()).collect(),
            groups,
            g: 0,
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
        let range = pass.groups[pass.g].clone();
        let series = &series[range];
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
            pass.g += 1;
            if pass.g == pass.groups.len() {
                (pass.g, pass.d) = (0, pass.d + 1);
            }
            pass.at = pass.groups[pass.g.min(pass.groups.len() - 1)]
                .clone()
                .map(|_| SeriesAt::default())
                .collect();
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
        for rows in &rows {
            report(r, v, rows);
        }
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
        let entries: usize = pass.at.iter().map(SeriesAt::entries).sum();
        c.note(held * size_of::<Fact>() + entries * ENTRY_WEIGHT);
        left = left.saturating_sub(folded);
        pass.next = to;
    }
    Ok(pass.done())
}

#[cfg(test)]
mod tests {
    use super::*;
    use kvik_tree::LEVELS;

    fn series(id: u32, quarters: i64) -> Writes {
        Writes {
            id,
            quarters: (0..quarters).map(|q| q * QUARTER).collect(),
            levels: LEVELS.to_vec(),
            base: true,
        }
    }

    fn one_quarter() -> usize {
        let per: i64 = LEVELS.iter().map(|l| QUARTER / l.width).sum();
        (usize::try_from(per).unwrap() + 1) * ENTRY_WEIGHT
    }

    #[test]
    fn series_that_fill_the_budget_exactly_share_a_group_and_one_byte_less_splits_them() {
        let c = one_quarter();
        let two = [series(1, 1), series(2, 1)];
        assert_eq!(groups(&two, 2 * c), vec![0..2]);
        assert_eq!(groups(&two, 2 * c - 1), vec![0..1, 1..2]);
    }

    #[test]
    fn a_series_heavier_than_the_budget_is_a_group_alone_with_no_empty_group_before_it() {
        let heavy = [series(1, 8), series(2, 1)];
        assert_eq!(groups(&heavy, one_quarter()), vec![0..1, 1..2]);
    }

    #[test]
    fn a_groups_cost_is_that_of_its_busiest_day() {
        let c = one_quarter();
        let mut w = series(1, 2);
        w.quarters.push(DAY);
        assert_eq!(groups(&[w, series(2, 1)], 3 * c), vec![0..2]);
    }
}
