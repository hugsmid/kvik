//! Fetching the facts every planned chart needs, once for them all.

use kvik_tree as kt;

use super::super::super::read::source::each_row;
use super::super::super::read::view::View;
use super::super::super::reader::DurableReader;
use super::super::super::reader::facts::plan;
use super::super::reading_of;
#[cfg(test)]
use super::FETCHED_MOST;
use super::Planned;
use crate::error::QueryError;
use crate::fold::Reading;
use crate::read::View as ReadView;
use crate::types::SeriesId;

/// Reads the spans `wanted` once for every chart, joined where they touch, and gives each chart its readings there;
/// `false`, holding none, once they pass what one pass of the reader's memory would be granted (Q-2130, Q-2260).
pub(super) fn fetch(
    r: &DurableReader,
    v: &View,
    planned: &mut [Planned<'_>],
    mut wanted: Vec<(i64, i64)>,
) -> Result<bool, QueryError> {
    if planned.is_empty() {
        return Ok(true);
    }
    let budget = r.memory().rows_hint();
    let (mut held, mut over) = (0u64, false);
    wanted.sort_unstable();
    let ranges = joined(&wanted);
    let mut ids: Vec<(u32, usize)> = planned
        .iter()
        .enumerate()
        .map(|(i, (_, c, _))| (c.id, i))
        .collect();
    ids.sort_unstable();
    let plan = plan(
        r,
        v,
        &ids.iter().map(|(id, _)| SeriesId(*id)).collect::<Vec<_>>(),
        ReadView::Current,
    )?;
    for (s, e) in ranges {
        each_row(r, v, &plan, s, e - 1, |row| {
            if over {
                return;
            }
            if let Ok(k) = ids.binary_search_by_key(&row.row.series_id, |(id, _)| *id) {
                let c = &mut planned[ids[k].1].1;
                if let Some(x) = reading_of(c.series, &row) {
                    held = held.saturating_add(bytes_of(&x));
                    over = held > budget;
                    if !over {
                        c.fetched.push(x);
                        c.positions.push(row.position);
                    }
                }
            }
        })?;
        #[cfg(test)]
        note_held(planned);
        if over {
            for (_, c, _) in planned.iter_mut() {
                c.fetched = Vec::new();
                c.positions = Vec::new();
            }
            return Ok(false);
        }
    }
    Ok(true)
}

#[cfg(test)]
pub(super) fn note_held(planned: &[Planned<'_>]) {
    let held: u64 = planned
        .iter()
        .flat_map(|(_, c, _)| &c.fetched)
        .map(bytes_of)
        .sum();
    FETCHED_MOST.with(|c| c.set(c.get().max(held)));
}

/// The bytes a fetched reading holds, its text included.
pub(super) fn bytes_of(r: &Reading) -> u64 {
    let text = match &r.1 {
        kt::Value::Text(t) => t.capacity(),
        _ => 0,
    };
    (std::mem::size_of::<Reading>() + text) as u64
}

/// Sorted spans joined where they overlap or touch.
fn joined(sorted: &[(i64, i64)]) -> Vec<(i64, i64)> {
    let mut out: Vec<(i64, i64)> = Vec::new();
    for &(s, e) in sorted {
        match out.last_mut() {
            Some(l) if s <= l.1 => l.1 = l.1.max(e),
            _ => out.push((s, e)),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::joined;

    #[test]
    fn joined_spans_keep_a_long_span_that_holds_a_shorter_one_and_join_touching_ones() {
        assert_eq!(
            joined(&[(0, 100), (10, 20), (100, 120), (130, 140)]),
            [(0, 120), (130, 140)]
        );
    }
}
