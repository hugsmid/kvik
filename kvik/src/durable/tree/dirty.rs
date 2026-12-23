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
use kvik_tree::set::{DAY, QUARTER};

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
pub(crate) const UNKNOWN: LogPos = LogPos {
    generation: u32::MAX,
    sequence: u64::MAX,
};

/// A dirty `(series, UTC day start)`: every quarter-hour of the day (A2.3 (a)).
pub(crate) type Day = (u32, i64);

/// Most quarter-hour marks; past it the series with the most are folded into day marks (A2.3 (b)).
pub(crate) const KEYS_MAX: usize = 1 << 16;
/// Most day marks; past it the series with the most are escalated to a rebuild (A2.3 (b)).
pub(crate) const DAYS_MAX: usize = 1 << 13;
/// Most quarter-hours one checkpoint recomputes; past it the series with the most work are escalated before K is
/// taken (A2.3 (c), Q-10811). More than this many series written in one interval are over it at every checkpoint, and
/// the excess is escalated to whole-history rebuilds each time (Q-11131).
pub(crate) const WORK_MAX: usize = 1 << 15;
/// Quarter-hours in a day mark's work.
const DAY_WORK: usize = (DAY / QUARTER) as usize;

/// The marks, under D1 to D4 of A2.3 (a): a key never sits under its day mark, and neither under its series' rebuild
/// mark; every call goes to the coarsest mark present; a fold sums `pending` and keeps the highest `last`.
#[derive(Debug, Default)]
#[cfg_attr(test, derive(Clone, PartialEq))]
struct State {
    /// A2.3 (f): the K and distance past which a settled call wakes the job, once; cleared when it has.
    wake_above: Option<(LogPos, u64)>,
    wake: Option<kvik_log::writer::MaintWake>,
    #[cfg(test)]
    woken: u64,
    keys: HashMap<Key, Mark>,
    days: BTreeMap<Day, Mark>,
    rebuild: BTreeMap<u32, Mark>,
    key_count: HashMap<u32, u32>,
    day_count: HashMap<u32, u32>,
    relisted: Vec<relisted::Relisted>,
    relist_due: bool,
    /// [`KEYS_MAX`] and [`DAYS_MAX`]; smaller in tests that fold.
    #[cfg(test)]
    bounds: Option<(usize, usize)>,
    /// A work bound below the checkpoint's, in tests that escalate.
    #[cfg(test)]
    work: Option<usize>,
}

#[cfg(test)]
thread_local! {
    /// `(keys, days, work)` bounds for a set made on this thread, as a store opens it.
    pub(crate) static BOUNDS_AT_OPEN: std::cell::Cell<Option<(usize, usize, usize)>> =
        const { std::cell::Cell::new(None) };
}

/// The day of quarter-hour `q`.
pub(crate) fn day_of(q: i64) -> i64 {
    q - q.rem_euclid(DAY)
}

fn join(into: &mut Mark, m: Mark) {
    into.pending = into.pending.saturating_add(m.pending);
    into.last = into.last.max(m.last);
}

fn count_down(counts: &mut HashMap<u32, u32>, s: u32) {
    if let Some(n) = counts.get_mut(&s) {
        *n -= 1;
        if *n == 0 {
            counts.remove(&s);
        }
    }
}

/// Series in descending `count`, ties by id, enough that dropping their counts takes `total` to `target` or below.
fn largest(
    counts: impl IntoIterator<Item = (u32, usize)>,
    total: usize,
    target: usize,
) -> Vec<u32> {
    let mut by: Vec<(usize, u32)> = counts.into_iter().map(|(s, n)| (n, s)).collect();
    by.sort_unstable_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    let mut left = total;
    let mut out = Vec::new();
    for (n, s) in by {
        if left <= target {
            break;
        }
        left = left.saturating_sub(n);
        out.push(s);
    }
    out
}

fn widen(counts: &HashMap<u32, u32>) -> impl Iterator<Item = (u32, usize)> + '_ {
    counts.iter().map(|(&s, &n)| (s, n as usize))
}

impl State {
    /// The coarsest mark over `k`, made as a key when there is none (D3).
    fn mark(&mut self, k: Key) -> &mut Mark {
        let (s, q) = k;
        if self.rebuild.contains_key(&s) {
            return self.rebuild.get_mut(&s).expect("checked");
        }
        let d = (s, day_of(q));
        if self.days.contains_key(&d) {
            return self.days.get_mut(&d).expect("checked");
        }
        if !self.keys.contains_key(&k) {
            *self.key_count.entry(s).or_default() += 1;
        }
        self.keys.entry(k).or_default()
    }

    /// Applies `f` to the coarsest existing mark over `k`, removing it when `f` says nothing is left.
    fn settle_at(&mut self, k: Key, f: impl FnOnce(&mut Mark) -> bool) {
        let (s, q) = k;
        if let Some(m) = self.rebuild.get_mut(&s) {
            if f(m) {
                self.rebuild.remove(&s);
            }
            return;
        }
        let d = (s, day_of(q));
        if let Some(m) = self.days.get_mut(&d) {
            if f(m) {
                self.days.remove(&d);
                count_down(&mut self.day_count, s);
            }
            return;
        }
        if self.keys.get_mut(&k).is_some_and(f) {
            self.keys.remove(&k);
            count_down(&mut self.key_count, s);
        }
    }

    fn remove_key(&mut self, k: &Key) -> Option<Mark> {
        let m = self.keys.remove(k)?;
        count_down(&mut self.key_count, k.0);
        Some(m)
    }

    fn remove_day(&mut self, d: &Day) -> Option<Mark> {
        let m = self.days.remove(d)?;
        count_down(&mut self.day_count, d.0);
        Some(m)
    }

    /// Folds every key and day of `series` into its rebuild mark (D2, D4), made if absent.
    fn escalate(&mut self, series: u32) {
        self.escalate_all(&[series]);
    }

    /// [`State::escalate`] for each of `series`, in one pass over the keys (Q-11130).
    fn escalate_all(&mut self, series: &[u32]) {
        let mut marks: HashMap<u32, Mark> = series
            .iter()
            .map(|s| (*s, self.rebuild.remove(s).unwrap_or_default()))
            .collect();
        let mut any_keys = false;
        for s in series {
            any_keys |= self.key_count.remove(s).is_some();
        }
        if any_keys {
            self.keys.retain(|k, x| match marks.get_mut(&k.0) {
                Some(m) => {
                    join(m, *x);
                    false
                }
                None => true,
            });
        }
        for s in series {
            if self.day_count.remove(s).is_some() {
                let ds: Vec<Day> = self
                    .days
                    .range((*s, i64::MIN)..=(*s, i64::MAX))
                    .map(|(d, _)| *d)
                    .collect();
                let m = marks.get_mut(s).expect("listed");
                for d in ds {
                    join(m, self.days.remove(&d).expect("listed"));
                }
            }
        }
        self.rebuild.extend(marks);
    }

    /// Folds the keys of `series` into their day marks (D1, D4) in one pass over the keys.
    fn fold_keys(&mut self, series: &BTreeSet<u32>) {
        let mut folded: HashMap<Day, Mark> = HashMap::new();
        self.keys.retain(|k, m| {
            let fold = series.contains(&k.0);
            if fold {
                join(folded.entry((k.0, day_of(k.1))).or_default(), *m);
            }
            !fold
        });
        for s in series {
            self.key_count.remove(s);
        }
        for (d, m) in folded {
            let into = self.days.entry(d).or_insert_with(|| {
                *self.day_count.entry(d.0).or_default() += 1;
                Mark::default()
            });
            join(into, m);
        }
    }

    fn bounds(&self) -> (usize, usize) {
        #[cfg(test)]
        if let Some(b) = self.bounds {
            return b;
        }
        (KEYS_MAX, DAYS_MAX)
    }

    /// Keeps the marks under [`KEYS_MAX`] and [`DAYS_MAX`] (A2.3 (b)).
    fn bound(&mut self) {
        let (keys_max, days_max) = self.bounds();
        if self.keys.len() > keys_max {
            let s = largest(widen(&self.key_count), self.keys.len(), keys_max / 2);
            self.fold_keys(&s.into_iter().collect());
        }
        if self.days.len() > days_max {
            let s = largest(widen(&self.day_count), self.days.len(), days_max / 2);
            self.escalate_all(&s);
        }
    }

    fn work(&self) -> usize {
        self.keys.len() + DAY_WORK * self.days.len()
    }

    /// See [`Dirty::bound_work`].
    fn bound_work(&mut self, max: usize) -> Vec<u32> {
        let mut by: HashMap<u32, usize> = widen(&self.key_count).collect();
        for (s, n) in widen(&self.day_count) {
            *by.entry(s).or_default() += DAY_WORK * n;
        }
        // Escalating a series removes exactly its own work, so the greedy order is one sort.
        let out = largest(by, self.work(), max);
        self.escalate_all(&out);
        out
    }
}

/// See the module documentation.
#[derive(Debug)]
pub(crate) struct Dirty(Mutex<State>);

impl Default for Dirty {
    fn default() -> Self {
        #[cfg(test)]
        if let Some((keys, days, work)) = BOUNDS_AT_OPEN.get() {
            return Dirty(Mutex::new(State {
                bounds: Some((keys, days)),
                work: Some(work),
                ..State::default()
            }));
        }
        Dirty(Mutex::new(State::default()))
    }
}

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
            s.mark(*k).pending += 1;
        }
        s.bound();
    }

    /// Settles a call that [`Dirty::begin`] marked: `Some(last)` committed through `last`, `None` not offered after
    /// all, `Err(())` with its outcome unknown.
    pub(crate) fn settle(&self, keys: &[Key], last: Result<Option<LogPos>, ()>) {
        let mut s = lock(&self.0);
        for k in keys {
            s.settle_at(*k, |m| m.settle(last));
        }
        let Ok(Some(p)) = last else { return };
        if s.wake_above
            .is_some_and(|(k, d)| super::read::past_stretch(p, k, d))
        {
            s.wake_above = None;
            #[cfg(test)]
            {
                s.woken += 1;
            }
            let wake = s.wake.clone();
            drop(s);
            if let Some(w) = wake {
                w.wake();
            }
        }
    }

    /// Wakes the job once a call settles more than `d` positions past `k` (A2.3 (f)).
    pub(crate) fn wake_above(&self, k: LogPos, d: u64) {
        lock(&self.0).wake_above = Some((k, d));
    }

    /// The log's wake for the job's step.
    pub(crate) fn wake_with(&self, w: kvik_log::writer::MaintWake) {
        lock(&self.0).wake = Some(w);
    }

    /// Wakes asked for so far.
    #[cfg(test)]
    pub(crate) fn woken(&self) -> u64 {
        lock(&self.0).woken
    }

    /// Marks pairs a start found in the log above K, at their positions (`dirty_from_log`).
    pub(crate) fn fill(&self, found: &BTreeMap<Key, LogPos>, series: &BTreeMap<u32, LogPos>) {
        let mut s = lock(&self.0);
        for (id, p) in series {
            s.escalate(*id);
            let m = s.rebuild.get_mut(id).expect("escalated");
            m.last = m.last.max(*p);
        }
        for (k, p) in found {
            let m = s.mark(*k);
            m.last = m.last.max(*p);
            s.bound();
        }
    }

    /// Marks a series whose nodes a registry entry changed, before the entry is offered; its pairs and days join the
    /// mark (D2).
    pub(crate) fn rebuild(&self, series: u32) {
        let mut s = lock(&self.0);
        s.escalate(series);
        s.rebuild.get_mut(&series).expect("escalated").pending += 1;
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

    /// Escalates the series with the most work until the set's work is at most `max` quarter-hours (A2.3 (c));
    /// returns the series escalated.
    pub(crate) fn bound_work(&self, max: usize) -> Vec<u32> {
        let mut s = lock(&self.0);
        #[cfg(test)]
        let max = s.work.unwrap_or(max);
        s.bound_work(max)
    }

    /// The pairs, days and series marked now, in ascending order.
    pub(crate) fn take(&self) -> (Vec<Key>, Vec<Day>, BTreeSet<u32>) {
        let s = lock(&self.0);
        let mut keys: Vec<Key> = s.keys.keys().copied().collect();
        keys.sort_unstable();
        (
            keys,
            s.days.keys().copied().collect(),
            s.rebuild.keys().copied().collect(),
        )
    }

    /// After a checkpoint at `k` that brought `keys` and `days` up to it and recorded `series` as rebuilding: clears
    /// each mark no unsettled call made and none settled above `k`.
    pub(crate) fn cleared(&self, keys: &[Key], days: &[Day], series: &BTreeSet<u32>, k: LogPos) {
        let mut s = lock(&self.0);
        for key in keys {
            if s.keys.get(key).is_some_and(|m| m.within(k)) {
                s.remove_key(key);
            }
        }
        for d in days {
            if s.days.get(d).is_some_and(|m| m.within(k)) {
                s.remove_day(d);
            }
        }
        s.rebuild
            .retain(|x, m| !(series.contains(x) && m.within(k)));
    }

    /// A set folding past `keys` pairs and escalating past `days` days.
    #[cfg(test)]
    pub(crate) fn with_bounds(keys: usize, days: usize) -> Self {
        Dirty(Mutex::new(State {
            bounds: Some((keys, days)),
            ..State::default()
        }))
    }

    /// How many pairs and days are marked.
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        let s = lock(&self.0);
        s.keys.len() + s.days.len()
    }

    /// `(keys, days, series)` marked, and the counts kept for them.
    #[cfg(test)]
    pub(crate) fn sizes(&self) -> ((usize, usize, usize), (usize, usize)) {
        let s = lock(&self.0);
        (
            (s.keys.len(), s.days.len(), s.rebuild.len()),
            (
                s.key_count.values().map(|&n| n as usize).sum(),
                s.day_count.values().map(|&n| n as usize).sum(),
            ),
        )
    }

    /// The coarsest mark over `k`: which (0 key, 1 day, 2 series), its unsettled calls and its last position.
    #[cfg(test)]
    pub(crate) fn covering(&self, k: Key) -> Option<(u8, u32, LogPos)> {
        let s = lock(&self.0);
        let at = |l: u8, m: &Mark| (l, m.pending, m.last);
        s.rebuild
            .get(&k.0)
            .map(|m| at(2, m))
            .or_else(|| s.days.get(&(k.0, day_of(k.1))).map(|m| at(1, m)))
            .or_else(|| s.keys.get(&k).map(|m| at(0, m)))
    }

    /// Whether D1 and D2 hold.
    #[cfg(test)]
    pub(crate) fn routing_holds(&self) -> bool {
        let s = lock(&self.0);
        s.keys
            .keys()
            .all(|k| !s.days.contains_key(&(k.0, day_of(k.1))) && !s.rebuild.contains_key(&k.0))
            && s.days.keys().all(|d| !s.rebuild.contains_key(&d.0))
    }
}

#[path = "relisted.rs"]
mod relisted;
pub(crate) use relisted::Relisted;

#[cfg(test)]
#[path = "escalate_tests.rs"]
mod escalate_tests;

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
        let (keys, _, _) = d.take();
        d.cleared(&keys, &[], &BTreeSet::new(), p(100));
        assert_eq!(d.len(), 1);
        d.settle(&[(1, 0)], Ok(Some(p(101))));
        d.cleared(&keys, &[], &BTreeSet::new(), p(100));
        assert_eq!(d.len(), 1, "committed above that K");
        d.cleared(&keys, &[], &BTreeSet::new(), p(101));
        assert_eq!(d.len(), 0);
    }

    #[test]
    fn a_call_not_offered_after_all_leaves_nothing_and_an_unknown_outcome_is_never_cleared() {
        let d = Dirty::default();
        d.begin(&[(1, 0), (2, QUARTER)]);
        d.settle(&[(1, 0)], Ok(None));
        d.settle(&[(2, QUARTER)], Err(()));
        let (keys, _, _) = d.take();
        assert_eq!(keys, [(2, QUARTER)]);
        d.cleared(&keys, &[], &BTreeSet::new(), p(u64::MAX - 1));
        assert_eq!(d.len(), 1);
    }

    #[test]
    fn a_pair_marked_again_after_the_set_was_taken_is_kept() {
        let d = Dirty::default();
        d.begin(&[(1, 0)]);
        d.settle(&[(1, 0)], Ok(Some(p(5))));
        let (keys, _, _) = d.take();
        d.begin(&[(1, 0)]);
        d.cleared(&keys, &[], &BTreeSet::new(), p(5));
        assert_eq!(d.len(), 1);
    }

    #[test]
    fn a_series_marked_again_and_settled_above_k_keeps_its_rebuild_mark() {
        let d = Dirty::default();
        d.rebuild(1);
        d.settle_rebuild(1, Ok(Some(p(5))));
        let (_, _, series) = d.take();
        d.rebuild(1);
        d.cleared(&[], &[], &series, p(5));
        assert!(d.take().2.contains(&1), "unsettled");
        d.settle_rebuild(1, Ok(Some(p(9))));
        d.cleared(&[], &[], &series, p(5));
        assert!(d.take().2.contains(&1), "settled above K");
        d.cleared(&[], &[], &BTreeSet::new(), p(9));
        assert!(d.take().2.contains(&1), "not rebuilt by that checkpoint");
        d.cleared(&[], &[], &series, p(9));
        assert!(d.take().2.is_empty());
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
        let (_, _, series) = d.take();
        assert_eq!(series, BTreeSet::from([2, 3]));
        d.cleared(&[], &[], &series, p(6));
        assert_eq!(d.take().2, series);
        d.cleared(&[], &[], &series, p(u64::MAX - 1));
        assert_eq!(d.take().2, BTreeSet::from([2]));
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
