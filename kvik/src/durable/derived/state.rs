//! The bounded per-series state of the series directory's fold (`format.md` A.18, Q-777): what the writer's
//! [`super::SeriesFold`] keeps per series and a reader continues from a file it finds (roadmap 9.0c).

use std::collections::BTreeMap;

use kvik_log::directory::series::{Candidate, CandidateValue, Pending, SeriesEntry, StartCounts};
use kvik_log::facts::{FactRow, Quality, Value};
use kvik_log::writer::Position as LogPos;

use crate::durable::index::Stored;

/// A fact as the fold keeps it: enough to rank it and to lay out a candidate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Kept {
    pub(crate) t: i64,
    pub(crate) position: LogPos,
    pub(crate) changed_at: Option<u64>,
    pub(crate) quality: Quality,
    pub(crate) value: CandidateValue,
}

impl Kept {
    fn rank(&self, versioned: bool) -> (Option<u64>, LogPos) {
        (
            if versioned { self.changed_at } else { None },
            self.position,
        )
    }
}

/// The latest `t` and the lateness reference of some facts of a series (spec §2.2).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Times {
    pub(crate) latest: Option<i64>,
    pub(crate) reference: Option<i64>,
}

/// One series' bounded state.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct State {
    latest_t: Option<i64>,
    reference: Option<i64>,
    facts: u64,
    candidate: Option<Kept>,
    /// The candidate was corrected to bad: unsure until one with a later `t` than this replaces it.
    unsure_until: Option<i64>,
    /// Of the good facts ahead of the horizon, the earliest and the latest; `pending_more`: others lie between.
    pending: Option<Kept>,
    last_ahead: Option<Kept>,
    pending_more: bool,
    /// A kept fact ahead was corrected to bad: facts ahead may exist that the state does not bound.
    ahead_lost: bool,
    /// Versioned series: bad facts above the candidate's `t`, the highest rank at each, so that a good fact a bad one
    /// outranks is never taken; `bad_unknown`: bad facts not kept (past [`BAD_KEPT`], or before a continued file)
    /// may lie at or below this `t`.
    bad: BTreeMap<i64, (Option<u64>, LogPos)>,
    bad_unknown: Option<i64>,
    /// The start counts as of the last fact folded (A.18 fields 96 to 120).
    counts: StartCounts,
    /// Continued from an entry without start counts: the entries it gives carry none.
    counts_unknown: bool,
}

/// The most bad facts above the candidate a versioned series' state keeps.
const BAD_KEPT: usize = 16;

/// A fact's value as a candidate's, or `None` for a fact recorded without one (bad).
fn value_of(v: &Value) -> Option<CandidateValue> {
    Some(match v {
        Value::F64(b) => CandidateValue::F64(*b),
        Value::Decimal { units, scale } => CandidateValue::Decimal {
            units: *units,
            scale: *scale,
        },
        Value::State(s) => CandidateValue::State(*s),
        Value::Bool(b) => CandidateValue::Bool(*b),
        Value::Text(_) => CandidateValue::Text,
        Value::Absent { .. } => return None,
    })
}

/// The later of two facts by `t`, then rank.
fn later(a: Option<Kept>, b: Kept, versioned: bool) -> Kept {
    match a {
        Some(a) if (a.t, a.rank(versioned)) > (b.t, b.rank(versioned)) => a,
        _ => b,
    }
}

impl State {
    /// The live candidate: the latest current fact that is not bad and not ahead of the horizon.
    pub(crate) fn candidate(&self) -> Option<Kept> {
        self.candidate
    }

    /// The earliest and the latest good fact ahead of the horizon that the state keeps.
    pub(crate) fn ahead(&self) -> [Option<Kept>; 2] {
        [self.pending, self.last_ahead]
    }

    /// The facts folded, a fact a state continued from a file counted.
    pub(crate) fn count(&self) -> u64 {
        self.facts
    }

    /// The latest recorded `t` and the lateness reference (spec §2.2).
    pub(crate) fn latest(&self) -> (Option<i64>, Option<i64>) {
        (self.latest_t, self.reference)
    }

    /// Whether the candidate may not be the live fact (`format.md` A.18 bit 3).
    pub(crate) fn unsure(&self) -> bool {
        self.unsure_until.is_some() || self.ahead_unsure()
    }

    /// Facts ahead that fell due by `horizon` reach the candidate: once the latest has, every one has.
    pub(crate) fn promote(&mut self, horizon: i64, versioned: bool) {
        if let Some(l) = self.last_ahead.filter(|l| l.t <= horizon) {
            self.candidate = Some(later(self.candidate, l, versioned));
            self.pending = None;
            self.last_ahead = None;
            self.pending_more = false;
            return;
        }
        if let Some(p) = self.pending.filter(|p| p.t <= horizon) {
            self.candidate = Some(later(self.candidate, p, versioned));
            self.pending = None;
            if !self.pending_more {
                self.pending = self.last_ahead;
            }
        }
    }

    /// The candidate, and whether it may not be the live fact, once the facts ahead that fell due by `horizon` are
    /// promoted: what [`State::promote`] would leave, the state unchanged.
    pub(crate) fn promoted(&self, horizon: i64, versioned: bool) -> (Option<Kept>, bool) {
        let mut st = State {
            bad: BTreeMap::new(),
            ..*self
        };
        st.promote(horizon, versioned);
        (st.candidate, st.unsure())
    }

    /// Whether a fact ahead that the state does not name may have fallen due.
    pub(crate) fn ahead_unsure(&self) -> bool {
        self.ahead_lost || (self.pending.is_none() && self.pending_more)
    }

    pub(crate) fn apply(
        &mut self,
        f: &FactRow,
        position: LogPos,
        received_at: i64,
        versioned: bool,
        horizon: i64,
    ) {
        self.promote(horizon, versioned);
        self.facts += 1;
        self.counts.late += u64::from(f.flags.late);
        self.counts.future += u64::from(f.flags.future);
        self.counts.last_received_at = received_at;
        self.counts.last_revisable = f.changed_at.is_some();
        self.latest_t = Some(self.latest_t.map_or(f.t, |t| t.max(f.t)));
        if !f.flags.future && !f.flags.unsynced_clock {
            self.reference = Some(self.reference.map_or(f.t, |t| t.max(f.t)));
        }
        let value = value_of(&f.value).filter(|_| f.quality != Quality::Bad);
        let k = Kept {
            t: f.t,
            position,
            changed_at: f.changed_at,
            quality: f.quality,
            value: value.unwrap_or(CandidateValue::Text),
        };
        let good = value.is_some();
        if versioned && self.outranked(&k, good) {
            return;
        }
        if f.t > horizon {
            self.keep_ahead(k, good, versioned);
            return;
        }
        let unsure = |u: &mut Option<i64>| *u = Some(u.map_or(k.t, |x| x.max(k.t)));
        match self.candidate {
            // A candidate continued from a file has no `changed_at` to rank a revision of it by.
            Some(c) if c.t == k.t && versioned && c.changed_at.is_none() => {
                unsure(&mut self.unsure_until);
            }
            Some(c) if c.t == k.t => {
                if k.rank(versioned) > c.rank(versioned) {
                    if good {
                        self.candidate = Some(k);
                    } else {
                        // The candidate was corrected to bad: the fact in force before it is not kept.
                        unsure(&mut self.unsure_until);
                    }
                }
            }
            Some(c) if c.t > k.t => {}
            _ if !good => {}
            _ => {
                if versioned && self.bad_unknown.is_some_and(|u| u >= k.t) {
                    unsure(&mut self.unsure_until);
                }
                self.candidate = Some(k);
                self.bad = self.bad.split_off(&k.t);
                if self.unsure_until.is_some_and(|u| u < k.t) {
                    self.unsure_until = None;
                }
            }
        }
    }

    /// Versioned series: records a bad fact above the candidate, and tells whether a good one is outranked by a bad
    /// one kept at its `t` (and so not current).
    fn outranked(&mut self, k: &Kept, good: bool) -> bool {
        let rank = k.rank(true);
        if !good {
            if self.candidate.is_none_or(|c| c.t < k.t) {
                if self.bad.len() >= BAD_KEPT && !self.bad.contains_key(&k.t) {
                    self.bad_unknown = Some(self.bad_unknown.map_or(k.t, |u| u.max(k.t)));
                } else {
                    let e = self.bad.entry(k.t).or_insert(rank);
                    *e = (*e).max(rank);
                }
            }
            return false;
        }
        if self.bad.get(&k.t).is_some_and(|b| *b > rank) {
            return true;
        }
        self.bad.remove(&k.t);
        if self.bad_unknown.is_some_and(|u| u >= k.t) && self.candidate.is_none_or(|c| c.t < k.t) {
            self.ahead_lost = true;
            self.pending_more = true;
        }
        false
    }

    /// A fact ahead of the horizon: the earliest and latest good ones are kept, any between only counted.
    fn keep_ahead(&mut self, k: Kept, good: bool, versioned: bool) {
        let outranks = |o: Option<Kept>| {
            o.is_some_and(|o| o.t == k.t && k.rank(versioned) > o.rank(versioned))
        };
        let same = |o: Option<Kept>| o.is_some_and(|o| o.t == k.t);
        if !good {
            // A kept fact corrected to bad: what lies ahead is no longer bounded.
            if outranks(self.pending) || outranks(self.last_ahead) {
                self.ahead_lost = true;
                self.pending_more = true;
                if same(self.pending) {
                    self.pending = None;
                }
                if same(self.last_ahead) {
                    self.last_ahead = None;
                }
            }
            return;
        }
        let (Some(p), Some(l)) = (self.pending, self.last_ahead) else {
            if self.pending.is_none() && self.last_ahead.is_none() && !self.ahead_lost {
                self.pending = Some(k);
                self.last_ahead = Some(k);
            } else {
                self.pending_more = true;
                self.ahead_lost = true;
            }
            return;
        };
        if same(Some(p)) || same(Some(l)) {
            if outranks(Some(p)) {
                self.pending = Some(k);
            }
            if outranks(Some(l)) {
                self.last_ahead = Some(k);
            }
        } else if k.t < p.t {
            self.pending_more |= p.t < l.t;
            self.pending = Some(k);
        } else if k.t > l.t {
            self.pending_more |= p.t < l.t;
            self.last_ahead = Some(k);
        } else {
            self.pending_more = true;
        }
    }

    /// The state of released facts, `rows` in position order: every one at or above some `t`. The counts are of the
    /// kept log only (Q-13620).
    pub(crate) fn of_released(rows: &[Stored], versioned: bool) -> Self {
        let mut st = State::default();
        let mut horizon = i64::MIN;
        for r in rows {
            horizon = horizon.max(r.received_at);
            st.apply(&r.row, r.position, r.received_at, versioned, horizon);
        }
        st.facts = 0;
        st.counts = StartCounts::default();
        st
    }

    /// Takes the last fact by position, for the start counts.
    pub(crate) fn arrived(&mut self, last: &Stored) {
        self.counts.last_received_at = last.received_at;
        self.counts.last_revisable = last.row.changed_at.is_some();
    }

    /// Takes that good facts the state was not given may lie up to `t`: one with a later `t` clears it, unless `t` is
    /// ahead of `now`, since kept facts ahead that fall due do not bound those.
    pub(crate) fn unread_to(&mut self, t: i64, now: i64) {
        self.latest_t = self.latest_t.max(Some(t));
        self.unsure_until = self.unsure_until.max(Some(t));
        self.ahead_lost |= t > now;
        // Without a fact folded its last arrival is not known: a seeded start asks the log, as for a revisable one.
        self.counts.last_revisable = true;
    }

    /// Takes the lateness reference of facts the state was not given.
    pub(crate) fn refer(&mut self, t: i64) {
        self.reference = self.reference.max(Some(t));
    }

    /// The receive time of the last fact, unless it may have been outranked.
    pub(crate) fn last_arrival(&self) -> Option<i64> {
        (!self.counts.last_revisable).then_some(self.counts.last_received_at)
    }

    pub(crate) fn entry(&self, id: u32, defined: bool) -> SeriesEntry {
        SeriesEntry {
            series_id: id,
            latest_t: self.latest_t,
            lateness_reference: self.reference,
            fact_count: self.facts,
            orphan_count: if defined { 0 } else { self.facts },
            candidate: self.candidate.map(|c| Candidate {
                t: c.t,
                position: c.position,
                quality: c.quality,
                value: c.value,
            }),
            candidate_unsure: self.unsure_until.is_some() || self.ahead_unsure(),
            pending: self.pending.map(|p| Pending {
                t: p.t,
                position: p.position,
            }),
            // The entry names the earliest fact ahead only: with a later one kept, others are not named.
            pending_more: self.pending_more
                || self.ahead_lost
                || self
                    .pending
                    .zip(self.last_ahead)
                    .is_some_and(|(p, l)| p.t != l.t),
            counts: (!self.counts_unknown).then_some(self.counts),
        }
    }

    /// Judges the state without a file that held facts of the series: `latest_t` and the reference stay until those of
    /// the facts left are known (Q-13850), the counts as upper bounds (Q-13847), and nothing else the state named is left
    /// to be the live fact or one ahead. The candidate goes wherever it lies, since the file may have held the correction that ranked it first.
    pub(crate) fn judge_lost(&mut self, horizon: i64, versioned: bool) {
        self.promote(horizon, versioned);
        self.candidate = None;
        // No fact is later, so the next good one above it is the live fact.
        self.unsure_until = Some(self.latest_t.unwrap_or(i64::MIN));
        if self.pending.is_some() || self.last_ahead.is_some() {
            self.pending = None;
            self.last_ahead = None;
            self.pending_more = true;
            self.ahead_lost = true;
        }
        debug_assert!(self.ahead_lost || !self.pending_more);
        self.bad.clear();
        self.bad_unknown = self.latest_t;
        self.counts_unknown = true;
    }

    /// The latest `t` and the lateness reference, taken out: from now on the state holds those of later facts alone.
    pub(super) fn take_times(&mut self) -> Times {
        Times {
            latest: self.latest_t.take(),
            reference: self.reference.take(),
        }
    }

    /// Gives the state `times`, those of the facts before [`State::take_times`].
    pub(super) fn join_times(&mut self, times: Times) {
        self.latest_t = self.latest_t.max(times.latest);
        self.reference = self.reference.max(times.reference);
    }

    /// The state an entry describes, written at `written_at`, to continue the fold from (A.18 Crash and rebuild).
    pub(crate) fn of_entry(e: &SeriesEntry, written_at: i64) -> Self {
        let kept = |t, position: LogPos, quality, value| Kept {
            t,
            position,
            changed_at: None,
            quality,
            value,
        };
        let pending = e
            .pending
            .map(|p| kept(p.t, p.position, Quality::Good, CandidateValue::AtPosition));
        State {
            latest_t: e.latest_t,
            reference: e.lateness_reference,
            facts: e.fact_count,
            candidate: e
                .candidate
                .map(|c| kept(c.t, c.position, c.quality, c.value)),
            unsure_until: e.candidate_unsure.then_some(written_at),
            pending,
            // The latest fact ahead is not in the entry: with others ahead, they are unbounded.
            last_ahead: pending.filter(|_| !e.pending_more),
            pending_more: e.pending_more,
            ahead_lost: e.pending_more,
            bad: BTreeMap::new(),
            bad_unknown: e.latest_t,
            counts: e.counts.unwrap_or_default(),
            counts_unknown: e.counts.is_none(),
        }
    }
}
