//! The dirty set (design 7.1b section 5 Commit path): the `(series, quarter-hour)` pairs whose nodes a checkpoint
//! must bring up to its K, and the series whose nodes a registry entry changed.
//!
//! A call's pairs are marked before its facts are offered to the log, and a checkpoint takes K first and the set
//! after (Q-1830), so the set it takes holds the pair of every fact at or below K. A pair stays while a call that
//! marked it is unsettled or its last acknowledged position is above the K of the checkpoint that cleared it; a
//! series marked for rebuilding stays on the same terms (Q-2590).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Mutex;

use kvik_log::content::Item;
use kvik_log::entries::Entry;
use kvik_log::writer::Position as LogPos;
use kvik_tree::set::QUARTER;

use super::super::lock;
use super::super::registry::Registry;

/// A dirty `(series, quarter-hour start)`.
pub(crate) type Key = (u32, i64);

/// What is known of the calls that marked a pair.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Mark {
    /// Calls that marked it and are not yet settled.
    pending: u32,
    /// The highest last position of a settled call that marked it; [`UNKNOWN`] once one's outcome is unknown.
    last: LogPos,
}

impl Mark {
    /// Settles one marking call; true when nothing is left to mark.
    fn settle(&mut self, last: Result<Option<LogPos>, ()>) -> bool {
        self.pending = self.pending.saturating_sub(1);
        match last {
            Ok(Some(p)) => self.last = self.last.max(p),
            Ok(None) => {}
            Err(()) => self.last = UNKNOWN,
        }
        self.pending == 0 && self.last == LogPos::default()
    }

    /// Whether a checkpoint at `k` covers every call that marked it.
    fn within(&self, k: LogPos) -> bool {
        self.pending == 0 && self.last <= k
    }
}

/// The last position of a call whose outcome is unknown: no checkpoint clears its pairs.
const UNKNOWN: LogPos = LogPos {
    generation: u32::MAX,
    sequence: u64::MAX,
};

#[derive(Debug, Default)]
struct State {
    keys: HashMap<Key, Mark>,
    rebuild: BTreeMap<u32, Mark>,
}

/// See the module documentation.
#[derive(Debug, Default)]
pub(crate) struct Dirty(Mutex<State>);

/// The start of `t`'s quarter-hour when the whole quarter-hour fits in an `i64` and lies on or after
/// [`kvik_tree::FIRST_DAY`]. Any other is outside every covered range (Q-4163), so T1 never asks the tree for it and
/// it is never marked.
pub(crate) fn quarter_of(t: i64) -> Option<i64> {
    kvik_tree::span_start(t, QUARTER).filter(|&q| q >= kvik_tree::FIRST_DAY)
}

/// The pairs of a call's facts, each once.
pub(crate) fn keys_of(items: &[Item]) -> Vec<Key> {
    let mut v: Vec<Key> = items
        .iter()
        .filter_map(|i| match i {
            Item::Fact(r) => quarter_of(r.t).map(|q| (r.series_id, q)),
            Item::Entry(_) => None,
        })
        .collect();
    v.sort_unstable();
    v.dedup();
    v
}

/// The series whose stored nodes `entry` can change (Q-1428): a definition of an id already defined, a parameter
/// change of the expected interval, staleness limit, wrap or reset ceiling, and a retirement. Aliases, routing,
/// zone and tzdata entries, label changes, recovery entries (their losses are the global floor's, Q-1429), scale raises (decimal
/// series store no level), and the other parameters (recording, lateness, retention, precision) change no node.
pub(crate) fn node_changing(registry: &Registry, entry: &Entry) -> Option<u32> {
    match entry {
        Entry::Definition(d) => registry.get(d.id).map(|_| d.id),
        Entry::ParameterChange(c) => (c.expected_interval.is_some()
            || c.staleness.is_some()
            || c.wrap_at.is_some()
            || c.reset_ceiling_ppm.is_some())
        .then_some(c.id),
        Entry::Retirement { id, .. } => Some(*id),
        Entry::Alias { .. }
        | Entry::Routing(_)
        | Entry::SiteZone { .. }
        | Entry::Tzdata { .. }
        | Entry::Recovery(_)
        | Entry::ScaleRaise { .. }
        | Entry::Label(_)
        | Entry::Ignored { .. } => None,
    }
}

impl Dirty {
    /// Marks a call's pairs before it is offered.
    pub(crate) fn begin(&self, keys: &[Key]) {
        let mut s = lock(&self.0);
        for k in keys {
            s.keys.entry(*k).or_default().pending += 1;
        }
    }

    /// Settles a call that [`Dirty::begin`] marked: `Some(last)` committed through `last`, `None` not offered after
    /// all, `Err(())` with its outcome unknown.
    pub(crate) fn settle(&self, keys: &[Key], last: Result<Option<LogPos>, ()>) {
        let mut s = lock(&self.0);
        for k in keys {
            if s.keys.get_mut(k).is_some_and(|m| m.settle(last)) {
                s.keys.remove(k);
            }
        }
    }

    /// Marks pairs a start found in the log above K, at their positions (`dirty_from_log`).
    pub(crate) fn fill(&self, found: &BTreeMap<Key, LogPos>, series: &BTreeMap<u32, LogPos>) {
        let mut s = lock(&self.0);
        for (k, p) in found {
            let m = s.keys.entry(*k).or_default();
            m.last = m.last.max(*p);
        }
        for (id, p) in series {
            let m = s.rebuild.entry(*id).or_default();
            m.last = m.last.max(*p);
        }
    }

    /// Marks a series whose nodes a registry entry changed, before the entry is offered.
    pub(crate) fn rebuild(&self, series: u32) {
        lock(&self.0).rebuild.entry(series).or_default().pending += 1;
    }

    /// Settles an entry that [`Dirty::rebuild`] marked, as [`Dirty::settle`].
    pub(crate) fn settle_rebuild(&self, series: u32, last: Result<Option<LogPos>, ()>) {
        let mut s = lock(&self.0);
        if s.rebuild.get_mut(&series).is_some_and(|m| m.settle(last)) {
            s.rebuild.remove(&series);
        }
    }

    /// Whether any series is marked for rebuilding by a mark a checkpoint can clear: a settle is not at rest until
    /// one has taken it. A mark of unknown outcome never clears, so it does not hold a settle (Q-8460).
    pub(crate) fn rebuild_marked(&self) -> bool {
        lock(&self.0).rebuild.values().any(|m| m.last != UNKNOWN)
    }

    /// The pairs and series marked now, in ascending order.
    pub(crate) fn take(&self) -> (Vec<Key>, BTreeSet<u32>) {
        let s = lock(&self.0);
        let mut keys: Vec<Key> = s.keys.keys().copied().collect();
        keys.sort_unstable();
        (keys, s.rebuild.keys().copied().collect())
    }

    /// After a checkpoint at `k` that brought `keys` up to it and recorded `series` as rebuilding: clears each pair
    /// and series no unsettled call marked and none settled above `k`.
    pub(crate) fn cleared(&self, keys: &[Key], series: &BTreeSet<u32>, k: LogPos) {
        let mut s = lock(&self.0);
        for key in keys {
            if s.keys.get(key).is_some_and(|m| m.within(k)) {
                s.keys.remove(key);
            }
        }
        s.rebuild
            .retain(|x, m| !(series.contains(x) && m.within(k)));
    }

    /// How many pairs are marked.
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        lock(&self.0).keys.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: u64) -> LogPos {
        LogPos {
            generation: 1,
            sequence: s,
        }
    }

    #[test]
    fn a_pair_marked_by_a_call_not_yet_settled_survives_a_checkpoint_above_it() {
        let d = Dirty::default();
        d.begin(&[(1, 0)]);
        let (keys, _) = d.take();
        d.cleared(&keys, &BTreeSet::new(), p(100));
        assert_eq!(d.len(), 1);
        d.settle(&[(1, 0)], Ok(Some(p(101))));
        d.cleared(&keys, &BTreeSet::new(), p(100));
        assert_eq!(d.len(), 1, "committed above that K");
        d.cleared(&keys, &BTreeSet::new(), p(101));
        assert_eq!(d.len(), 0);
    }

    #[test]
    fn a_call_not_offered_after_all_leaves_nothing_and_an_unknown_outcome_is_never_cleared() {
        let d = Dirty::default();
        d.begin(&[(1, 0), (2, QUARTER)]);
        d.settle(&[(1, 0)], Ok(None));
        d.settle(&[(2, QUARTER)], Err(()));
        let (keys, _) = d.take();
        assert_eq!(keys, [(2, QUARTER)]);
        d.cleared(&keys, &BTreeSet::new(), p(u64::MAX - 1));
        assert_eq!(d.len(), 1);
    }

    #[test]
    fn a_pair_marked_again_after_the_set_was_taken_is_kept() {
        let d = Dirty::default();
        d.begin(&[(1, 0)]);
        d.settle(&[(1, 0)], Ok(Some(p(5))));
        let (keys, _) = d.take();
        d.begin(&[(1, 0)]);
        d.cleared(&keys, &BTreeSet::new(), p(5));
        assert_eq!(d.len(), 1);
    }

    #[test]
    fn a_series_marked_again_and_settled_above_k_keeps_its_rebuild_mark() {
        let d = Dirty::default();
        d.rebuild(1);
        d.settle_rebuild(1, Ok(Some(p(5))));
        let (_, series) = d.take();
        d.rebuild(1);
        d.cleared(&[], &series, p(5));
        assert!(d.take().1.contains(&1), "unsettled");
        d.settle_rebuild(1, Ok(Some(p(9))));
        d.cleared(&[], &series, p(5));
        assert!(d.take().1.contains(&1), "settled above K");
        d.cleared(&[], &BTreeSet::new(), p(9));
        assert!(d.take().1.contains(&1), "not rebuilt by that checkpoint");
        d.cleared(&[], &series, p(9));
        assert!(d.take().1.is_empty());
    }

    #[test]
    fn a_rebuild_mark_not_offered_goes_one_with_an_unknown_outcome_stays_and_a_found_one_waits_for_its_k()
     {
        let d = Dirty::default();
        d.rebuild(1);
        d.rebuild(2);
        d.settle_rebuild(1, Ok(None));
        d.settle_rebuild(2, Err(()));
        d.fill(&BTreeMap::new(), &BTreeMap::from([(3, p(7))]));
        let (_, series) = d.take();
        assert_eq!(series, BTreeSet::from([2, 3]));
        d.cleared(&[], &series, p(6));
        assert_eq!(d.take().1, series);
        d.cleared(&[], &series, p(u64::MAX - 1));
        assert_eq!(d.take().1, BTreeSet::from([2]));
    }

    #[test]
    fn keys_of_a_call_are_its_facts_quarter_hours_once_each() {
        use kvik_log::facts::{FactFlags, FactRow, Quality, Value};
        let row = |s: u32, t: i64| {
            Item::Fact(FactRow {
                series_id: s,
                t,
                quality: Quality::Good,
                flags: FactFlags::default(),
                value: Value::F64(0),
                changed_at: None,
            })
        };
        let items = [
            row(2, 1),
            row(1, QUARTER + 5),
            row(2, QUARTER - 1),
            row(2, -1),
        ];
        assert_eq!(keys_of(&items), [(1, QUARTER), (2, -QUARTER), (2, 0)]);
    }

    #[test]
    fn quarter_of_refuses_the_quarter_hours_that_do_not_fit() {
        assert_eq!(quarter_of(i64::MIN), None);
        assert_eq!(quarter_of(i64::MIN + 1), None);
        assert_eq!(quarter_of(i64::MAX), None);
        let last = i64::MAX - i64::MAX.rem_euclid(QUARTER) - QUARTER;
        assert_eq!(quarter_of(last + QUARTER - 1), Some(last));
        let first = i64::MIN + (QUARTER - i64::MIN.rem_euclid(QUARTER)) % QUARTER;
        assert_eq!(quarter_of(first), None);
        assert_eq!(quarter_of(kvik_tree::FIRST_DAY - 1), None);
        assert_eq!(quarter_of(kvik_tree::FIRST_DAY), Some(kvik_tree::FIRST_DAY));
        assert_eq!(quarter_of(-1), Some(-QUARTER));
    }
}
