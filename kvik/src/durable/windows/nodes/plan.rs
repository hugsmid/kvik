//! Planning a chart's buckets into stored and fact pieces (design 7.1b section 6).

use km::registry::Timing;
use kvik_log::writer::Position;
use kvik_model as km;
use kvik_tree::MINUTE;
use kvik_tree::set::{QUARTER, Tile, cover_by, covered};

use super::super::super::tree::read::Miss;
use super::super::stream::needs_last;
use super::{Bucket, Chart, LEVEL, MINUTE_LEVEL, ceil_m, ceil_q, floor_m, floor_q};
use crate::fold;

pub(super) enum Piece {
    /// A covered span: the key `(level, start)` of its stored node, fetched when the bucket is evaluated; `None` for an
    /// empty one.
    Stored(Option<(u8, i64)>, i64, i64, Position),
    Facts(i64, i64),
}

/// How a bucket is evaluated: as an interval series' credit, wholly ahead of `now`, or up to its credit limit.
pub(super) enum Eval {
    Interval,
    Future,
    Point(i64),
}

impl Chart<'_> {
    /// Each bucket's evaluation and pieces, adding the spans of facts they need to `wanted`; `None` when an automatic
    /// resolution may give raw facts.
    pub(super) fn plan(
        &self,
        spans: &[(i64, i64)],
        (a, b, max): (i64, i64, Option<usize>),
        wanted: &mut Vec<(i64, i64)>,
    ) -> Result<Option<Vec<Bucket>>, Miss> {
        if let Some(max) = max
            && self.readings_at_most(ceil_q(a), floor_q(b), max)?
        {
            return Ok(None);
        }
        let limit = match self.p.timing {
            // A reading is credited once its interval has ended; every one of a quarter-hour has by its end.
            Timing::Observed => floor_q(self.now),
            Timing::Scheduled | Timing::Forecast => i64::MAX,
        };
        let mut buckets = Vec::with_capacity(spans.len());
        for &(lo, hi) in spans {
            let (eval, pieces) = if self.p.interval.is_some() {
                (Eval::Interval, self.pieces(lo, hi, limit)?)
            } else if self.p.wholly_future(lo, self.now) {
                (Eval::Future, Vec::new())
            } else {
                let until = self.p.credit_limit(hi, self.now).max(lo);
                (Eval::Point(until), self.pieces(lo, until, until)?)
            };
            for piece in &pieces {
                if let Piece::Facts(s, e) = piece {
                    wanted.push((self.reach(*s), *e));
                }
            }
            buckets.push((eval, pieces));
        }
        if needs_last(&self.p, a, self.now) && floor_q(a) < a {
            wanted.push((floor_q(a), a));
        }
        Ok(Some(buckets))
    }

    /// Whether the nodes of the whole quarter-hours `[from, to)` hold at most `max` readings, so that the facts may be
    /// fewer than an automatic resolution's most points. A node's count stays a lower bound on its span's facts at any
    /// later cut, dirty or stale included: a fact gives at most one reading, and a `t` once held keeps a fact.
    pub(super) fn readings_at_most(&self, from: i64, to: i64, max: usize) -> Result<bool, Miss> {
        let mut n: u64 = 0;
        self.tree
            .each_visible(self.w, self.id, LEVEL, (from, to), |seen| {
                n = n.saturating_add(seen.node.as_ref().map_or(0, |x| x.count));
                n <= max as u64
            })?;
        Ok(n <= max as u64)
    }

    /// The pieces of `[lo, end)`: nodes for the whole quarter-hours ending at or before `limit`, the edges as
    /// [`Chart::edge`] gives them.
    pub(super) fn pieces(&self, lo: i64, end: i64, limit: i64) -> Result<Vec<Piece>, Miss> {
        let (qlo, x) = (ceil_q(lo), floor_q(end.min(limit)));
        let mut pieces = Vec::new();
        if qlo >= x {
            self.edge(&mut pieces, lo, end, limit);
        } else {
            self.edge(&mut pieces, lo, qlo, limit);
            self.tiles(&mut pieces, qlo, x)?;
            self.edge(&mut pieces, x, end, limit);
        }
        Ok(pieces)
    }

    /// An edge `[s, e)` inside quarter-hours: stored minute nodes for its whole minutes ending at or before `limit`
    /// when the chart takes them, facts elsewhere. A limit on quarter-hours holds for minutes too: every reading of a
    /// minute before it is credited there.
    pub(super) fn edge(&self, out: &mut Vec<Piece>, s: i64, e: i64, limit: i64) {
        let (mlo, x) = (ceil_m(s), floor_m(e.min(limit)));
        if !self.by_minute || mlo >= x {
            push_facts(out, s, e);
            return;
        }
        push_facts(out, s, mlo);
        for m in (mlo..x).step_by(MINUTE as usize) {
            self.minute(out, m);
        }
        push_facts(out, x, e);
    }

    /// T-min-1: the minute at `m` is stored when level 1 covers it, its quarter-hour is clean in the stretch and its
    /// entry is not stale; otherwise facts.
    pub(super) fn minute(&self, out: &mut Vec<Piece>, m: i64) {
        let q = floor_q(m);
        if !covered(&self.w.root, MINUTE_LEVEL, m, m + MINUTE)
            || self.tree.dirty(self.id, q, q + QUARTER)
        {
            push_facts(out, m, m + MINUTE);
            return;
        }
        match self.minutes.binary_search_by_key(&m, |x| x.0) {
            Ok(k) if self.minutes[k].1 => push_facts(out, m, m + MINUTE),
            Ok(k) => {
                let key = self.minutes[k].2.then_some((MINUTE_LEVEL, m));
                push_stored(out, key, m, m + MINUTE, self.minutes[k].3);
            }
            Err(_) => push_stored(out, None, m, m + MINUTE, Position::default()),
        }
    }

    /// Records the visible minute entries of `ranges`, once each and ascending.
    pub(super) fn seen_minutes(&mut self, ranges: &[(i64, i64)]) -> Result<(), Miss> {
        let mut seen = Vec::new();
        for (a, b) in merged(ranges) {
            self.tree
                .each_visible(self.w, self.id, MINUTE_LEVEL, (a, b), |e| {
                    seen.push((e.start, e.stale, e.node.is_some(), e.as_of));
                    true
                })?;
        }
        self.minutes = seen;
        Ok(())
    }

    pub(super) fn tiles(&self, out: &mut Vec<Piece>, from: i64, to: i64) -> Result<(), Miss> {
        let tiles = cover_by::<()>(&self.w.root, u64::from(self.id), from, to, |_, _| None);
        for tile in tiles {
            match tile {
                Tile::Node {
                    level, start, end, ..
                } => {
                    let seen = if self.tree.dirty(self.id, start, end) {
                        None
                    } else {
                        Some(self.tree.entry(self.w, self.id, level, start)?)
                    };
                    match seen {
                        Some(seen) if !seen.as_ref().is_some_and(|s| s.stale) => {
                            let as_of = seen.as_ref().map_or_else(Position::default, |s| s.as_of);
                            let key = seen.filter(|s| s.node.is_some()).map(|_| (level, start));
                            push_stored(out, key, start, end, as_of);
                        }
                        _ if level == LEVEL => push_facts(out, start, end),
                        // A roll-up with a dirty or stale child: its clean quarter-hours still serve.
                        _ => {
                            for q in (start..end).step_by(QUARTER as usize) {
                                self.quarter(out, q)?;
                            }
                        }
                    }
                }
                Tile::Facts { start, end } => push_facts(out, start, end),
            }
        }
        Ok(())
    }

    pub(super) fn quarter(&self, out: &mut Vec<Piece>, q: i64) -> Result<(), Miss> {
        if !covered(&self.w.root, LEVEL, q, q + QUARTER) || self.tree.dirty(self.id, q, q + QUARTER)
        {
            push_facts(out, q, q + QUARTER);
            return Ok(());
        }
        match self.tree.entry(self.w, self.id, LEVEL, q)? {
            Some(s) if s.stale => push_facts(out, q, q + QUARTER),
            seen => {
                let as_of = seen.as_ref().map_or_else(Position::default, |s| s.as_of);
                let key = seen.filter(|s| s.node.is_some()).map(|_| (LEVEL, q));
                push_stored(out, key, q, q + QUARTER, as_of);
            }
        }
        Ok(())
    }

    /// Where the readings a facts piece `[s, …)` folds begin: an interval series' readings reach back into it.
    pub(super) fn reach(&self, s: i64) -> i64 {
        match self.p.interval {
            Some(_) => fold::reach(&self.p, s),
            None => s,
        }
    }
}

/// The non-empty `ranges`, each from its minute, sorted and joined where they touch or overlap.
fn merged(ranges: &[(i64, i64)]) -> Vec<(i64, i64)> {
    let mut v: Vec<(i64, i64)> = ranges
        .iter()
        .filter(|(a, b)| a < b)
        .map(|&(a, b)| (floor_m(a), b))
        .collect();
    v.sort_unstable();
    let mut out: Vec<(i64, i64)> = Vec::with_capacity(v.len());
    for (a, b) in v {
        match out.last_mut() {
            Some(last) if a <= last.1 => last.1 = last.1.max(b),
            _ => out.push((a, b)),
        }
    }
    out
}

/// Pushes a stored piece; empty nodes side by side are one empty piece, as the empty node is the merge's identity.
pub(super) fn push_stored(
    out: &mut Vec<Piece>,
    node: Option<(u8, i64)>,
    s: i64,
    e: i64,
    as_of: Position,
) {
    match (out.last_mut(), node) {
        (Some(Piece::Stored(None, _, end, v)), None) if *end == s => {
            *end = e;
            *v = (*v).max(as_of);
        }
        _ => out.push(Piece::Stored(node, s, e, as_of)),
    }
}

pub(super) fn push_facts(out: &mut Vec<Piece>, s: i64, e: i64) {
    if s >= e {
        return;
    }
    match out.last_mut() {
        Some(Piece::Facts(_, end)) if *end == s => *end = e,
        _ => out.push(Piece::Facts(s, e)),
    }
}

#[cfg(test)]
mod push_tests {
    use super::{Piece, merged, push_facts, push_stored};
    use kvik_log::writer::Position;

    #[test]
    fn push_facts_drops_an_empty_range_and_joins_an_adjacent_one() {
        let mut out = Vec::new();
        push_facts(&mut out, 5, 5);
        assert!(out.is_empty());
        push_facts(&mut out, 1, 3);
        push_facts(&mut out, 3, 3);
        push_facts(&mut out, 3, 7);
        assert!(matches!(out[..], [Piece::Facts(1, 7)]));
    }

    #[test]
    fn push_stored_joins_adjacent_empty_pieces_under_the_higher_version() {
        let (low, high) = (
            Position::default(),
            Position {
                generation: 1,
                sequence: 9,
            },
        );
        let mut out = Vec::new();
        push_stored(&mut out, None, 0, 5, low);
        push_stored(&mut out, None, 5, 9, high);
        assert!(matches!(out[..], [Piece::Stored(None, 0, 9, v)] if v == high));
    }

    #[test]
    fn merged_ranges_are_sorted_from_their_minute_and_joined_where_they_overlap() {
        let m = 60_000_000_000;
        let got = merged(&[
            (9 * m, 11 * m),
            (5 * m + 7, 5 * m + 7),
            (2 * m + 3, 8 * m),
            (4 * m, 7 * m),
        ]);
        assert_eq!(got, [(2 * m, 8 * m), (9 * m, 11 * m)]);
    }
}
