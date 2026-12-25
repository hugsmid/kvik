//! The readings of a series as of a position, read from the log a block of event time at a time (Q-13449): a window's
//! seed walks its ranges in order, so each fact is read once however many ranges it asks for, and only a few blocks
//! are held (Q-8240). The current fact at a `t` depends on the facts at that `t` alone, so a block needs no other.

use kvik_log::reader::FoundFact;
use kvik_model::types::{DAY, HOUR, Nanos, Position, SeriesId};

use super::fact_item;
use crate::durable::deliver::Deliverer;
use crate::fold::{self, Reading};
use crate::gates::{HistoryError, SeriesParams};
use crate::wfold::Sourced;

/// Blocks held.
const HELD: usize = 6;

/// The longest span of a block, and the facts below which the next one after it spans more.
const LONGEST: Nanos = 16 * DAY;
const FEW: usize = 1_024;

/// Spans searched back from a block's start for the reading before it, before the rest of the series.
const BACK: [Nanos; 4] = [HOUR, DAY, 16 * DAY, 256 * DAY];

/// What a read is of.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Of {
    pub series: SeriesId,
    pub through: Position,
}

/// The current readings with `t` in `[lo, hi)`, and the last one before `lo` once known.
struct Block {
    of: Of,
    lo: Nanos,
    hi: Nanos,
    before: Option<Option<Reading>>,
    readings: Vec<Reading>,
}

/// The blocks held, the one used last at the end.
pub(super) struct Blocks {
    held: Vec<Block>,
    /// Of the next block that follows the one read last.
    span: Nanos,
}

impl Default for Blocks {
    fn default() -> Self {
        Blocks {
            held: Vec::new(),
            span: HOUR,
        }
    }
}

/// A read of the log: the series' facts with `t` in a range, both ends inside.
pub(super) type Read<'a> = &'a dyn Fn(Nanos, Nanos) -> Result<Vec<FoundFact>, HistoryError>;

/// The readings of `facts`, which are in position order: at each `t` the fact of the highest revision, then position
/// (spec §2.2).
fn current(facts: &[FoundFact], sp: &SeriesParams, d: &Deliverer) -> Vec<Reading> {
    let mut by_t: Vec<&FoundFact> = facts.iter().collect();
    by_t.sort_by_key(|f| (f.row.t, f.row.changed_at.unwrap_or(0), f.position));
    let mut out = Vec::with_capacity(by_t.len());
    for (i, f) in by_t.iter().enumerate() {
        if by_t.get(i + 1).is_none_or(|n| n.row.t != f.row.t) {
            out.extend(sp.reading(&fact_item(&f.row, d)));
        }
    }
    out
}

impl Blocks {
    /// The readings with `t` in `[from, to)` and the last one before `from`.
    pub fn readings(
        &mut self,
        of: Of,
        from: Nanos,
        to: Nanos,
        sp: &SeriesParams,
        d: &Deliverer,
        read: Read<'_>,
    ) -> Result<Sourced, HistoryError> {
        let mut out = Sourced {
            complete: true,
            ..Sourced::default()
        };
        let mut at = from;
        loop {
            self.reach(of, at, to, sp, d, read)?;
            let b = self.held.last_mut().expect("reached above");
            if at == from {
                let inside = fold::before(&b.readings, from).cloned();
                out.before = match (inside, &b.before) {
                    (Some(r), _) => Some(r),
                    (None, Some(known)) => known.clone(),
                    (None, None) => {
                        let found = last_before(b.lo, sp, d, read)?;
                        b.before = Some(found.clone());
                        found
                    }
                };
            }
            out.within
                .extend_from_slice(fold::within(&b.readings, at, to));
            if to <= b.hi {
                return Ok(out);
            }
            at = b.hi;
        }
    }

    /// Makes the block holding `at` the last one: one held, or read from the log in whole UTC hours, more of them for
    /// one that follows another (a minute's step of a window must not read its day), the rest of the series at once
    /// where the range asked for has no end.
    fn reach(
        &mut self,
        of: Of,
        at: Nanos,
        to: Nanos,
        sp: &SeriesParams,
        d: &Deliverer,
        read: Read<'_>,
    ) -> Result<(), HistoryError> {
        let holds = |b: &Block| b.of == of && b.lo <= at && (at < b.hi || b.hi == Nanos::MAX);
        if let Some(i) = self.held.iter().position(holds) {
            let b = self.held.remove(i);
            self.held.push(b);
            return Ok(());
        }
        let lo = if to == Nanos::MAX {
            at
        } else {
            at.div_euclid(HOUR).saturating_mul(HOUR)
        };
        let prior = self.held.iter().position(|b| b.of == of && b.hi == lo);
        if prior.is_none() {
            self.span = HOUR;
        }
        let hi = if to == Nanos::MAX {
            to
        } else {
            lo.saturating_add(self.span)
        };
        let facts = read(lo, hi.saturating_sub(1))?;
        self.span = if facts.len() < FEW {
            self.span.saturating_mul(4).min(LONGEST)
        } else {
            (self.span / 4).max(HOUR)
        };
        let prior = prior.map(|i| &self.held[i]);
        let before = prior.and_then(|b| match b.readings.last() {
            Some(r) => Some(Some(r.clone())),
            None => b.before.clone(),
        });
        if self.held.len() >= HELD {
            self.held.remove(0);
        }
        self.held.push(Block {
            of,
            lo,
            hi,
            before,
            readings: current(&facts, sp, d),
        });
        Ok(())
    }
}

/// The last reading before `t`, from ranges ever further back, none read twice.
fn last_before(
    t: Nanos,
    sp: &SeriesParams,
    d: &Deliverer,
    read: Read<'_>,
) -> Result<Option<Reading>, HistoryError> {
    let mut hi = t;
    for lo in BACK
        .iter()
        .map(|span| t.saturating_sub(*span))
        .chain([Nanos::MIN])
    {
        if lo < hi
            && let Some(r) = current(&read(lo, hi - 1)?, sp, d).pop()
        {
            return Ok(Some(r));
        }
        hi = lo;
    }
    Ok(None)
}
