//! The bounded dirty set (design 7.1b A2.3 (a), (b), (g)) against an exact, unbounded oracle of (call, key).

use std::collections::{BTreeMap, BTreeSet};

use kvik_log::writer::Position as LogPos;
use kvik_tree::set::{DAY, QUARTER};
use proptest::prelude::*;

use super::dirty::{DAYS_MAX, Dirty, KEYS_MAX, Key, UNKNOWN, WORK_MAX, day_of};
use super::job::day_plan;

fn p(s: u64) -> LogPos {
    LogPos {
        generation: 1,
        sequence: s,
    }
}

fn q(day: i64, i: i64) -> i64 {
    day * DAY + i * QUARTER
}

#[test]
fn a_call_settling_after_its_keys_were_folded_lowers_the_day_mark_once() {
    let d = Dirty::with_bounds(2, 8);
    d.begin(&[(1, q(0, 0)), (1, q(0, 1))]);
    d.begin(&[(1, q(0, 2))]);
    assert_eq!(
        d.sizes().0,
        (0, 1, 0),
        "three keys over two folded into the day"
    );
    assert_eq!(d.covering((1, q(0, 0))).unwrap().1, 3);
    d.settle(&[(1, q(0, 0)), (1, q(0, 1))], Ok(Some(p(4))));
    assert_eq!(d.covering((1, q(0, 0))).unwrap(), (1, 1, p(4)));
    d.settle(&[(1, q(0, 2))], Ok(Some(p(6))));
    let (keys, days, series) = d.take();
    d.cleared(&keys, &days, &series, p(5));
    assert_eq!(d.len(), 1, "settled above that K");
    d.cleared(&keys, &days, &series, p(6));
    assert_eq!(d.len(), 0);
}

#[test]
fn a_key_is_not_recreated_under_its_day_mark() {
    let d = Dirty::with_bounds(1, 8);
    d.begin(&[(1, q(0, 0)), (1, q(0, 1))]);
    d.begin(&[(1, q(0, 5))]);
    d.fill(&BTreeMap::from([((1, q(0, 6)), p(3))]), &BTreeMap::new());
    assert_eq!(d.sizes().0, (0, 1, 0));
    assert!(d.routing_holds());
    assert_eq!(d.covering((1, q(0, 6))).unwrap(), (1, 3, p(3)));
}

#[test]
fn a_fold_keeps_the_highest_last_of_its_members() {
    let d = Dirty::with_bounds(1, 8);
    d.begin(&[(1, q(0, 0))]);
    d.settle(&[(1, q(0, 0))], Ok(Some(p(9))));
    d.begin(&[(1, q(0, 1))]);
    d.settle(&[(1, q(0, 1))], Ok(Some(p(5))));
    assert_eq!(d.covering((1, q(0, 0))).unwrap(), (1, 0, p(9)));
    let (keys, days, series) = d.take();
    d.cleared(&keys, &days, &series, p(5));
    assert_eq!(d.len(), 1);
}

#[test]
fn an_unknown_outcome_folded_into_a_day_and_then_a_series_is_never_cleared() {
    let d = Dirty::with_bounds(1, 1);
    d.begin(&[(1, q(0, 0)), (1, q(0, 1))]);
    d.settle(&[(1, q(0, 0)), (1, q(0, 1))], Err(()));
    d.begin(&[(1, q(1, 0)), (1, q(1, 1))]);
    assert_eq!(d.sizes().0, (0, 0, 1), "two days over one escalated");
    d.settle(&[(1, q(1, 0)), (1, q(1, 1))], Ok(Some(p(2))));
    assert_eq!(d.covering((1, q(0, 0))).unwrap(), (2, 0, UNKNOWN));
    let (keys, days, series) = d.take();
    d.cleared(&keys, &days, &series, p(u64::MAX - 1));
    assert_eq!(d.take().2, BTreeSet::from([1]));
}

#[test]
fn folds_take_the_series_with_the_most_keys_first() {
    let d = Dirty::with_bounds(8, 64);
    d.begin(&[(1, q(0, 0)), (1, q(0, 1))]);
    let many: Vec<Key> = (0..7).map(|i| (2, q(i, 0))).collect();
    d.begin(&many);
    assert_eq!(d.sizes().0, (2, 7, 0));
    assert_eq!(d.covering((1, q(0, 0))).unwrap().0, 0);
    assert_eq!(d.covering((2, q(3, 0))).unwrap().0, 1);
}

#[test]
fn a_series_escalated_takes_its_keys_and_days_and_every_later_call() {
    let d = Dirty::with_bounds(2, 8);
    d.begin(&[(1, q(0, 0)), (1, q(0, 1))]);
    d.begin(&[(1, q(1, 0)), (2, q(0, 0))]);
    d.rebuild(1);
    assert!(d.routing_holds());
    assert_eq!(d.covering((1, q(0, 0))).unwrap(), (2, 4, LogPos::default()));
    d.begin(&[(1, q(9, 0))]);
    assert_eq!(d.covering((1, q(9, 0))).unwrap(), (2, 5, LogPos::default()));
    assert_eq!(d.take().0, vec![(2, q(0, 0))]);
}

#[test]
fn the_work_bound_escalates_the_series_with_most_work_until_under_it() {
    let d = Dirty::with_bounds(1 << 20, 1 << 20);
    let a: Vec<Key> = (0..50).map(|i| (1, q(0, i))).collect();
    let b: Vec<Key> = (0..30).map(|i| (2, q(0, i))).collect();
    d.begin(&a);
    d.begin(&b);
    d.begin(&[(3, q(0, 0))]);
    assert_eq!(d.bound_work(80), vec![1]);
    assert_eq!(d.take().2, BTreeSet::from([1]));
    assert_eq!(d.bound_work(10), vec![2]);
    assert_eq!(d.bound_work(10), Vec::<u32>::new());
    assert_eq!(d.sizes().0, (1, 0, 2));
}

#[test]
fn the_dirty_set_stays_under_its_bounds_through_a_backfill() {
    let d = Dirty::default();
    let mut high = (0, 0);
    for s in 0..40u32 {
        for day in 0..400i64 {
            let call: Vec<Key> = (0..96).map(|i| (s, q(day, i))).collect();
            d.begin(&call);
            d.settle(&call, Ok(Some(p(1))));
            let ((k, ds, _), counts) = d.sizes();
            assert_eq!(counts, (k, ds), "the counts follow the marks");
            high = (high.0.max(k), high.1.max(ds));
        }
    }
    assert!(high.0 <= KEYS_MAX && high.1 <= DAYS_MAX, "{high:?}");
    assert!(d.routing_holds());
    assert!(!d.take().2.is_empty(), "a year of 40 series escalates some");
}

/// `series` series sharing 65,536 pairs, each in its own call: the many-small-series shape escalates one series per
/// outer pass of a quadratic path.
fn spread(d: &Dirty, series: u32) {
    let each = (1i64 << 16) / i64::from(series);
    for s in 0..series {
        let call: Vec<Key> = (0..each).map(|i| (s, q(i / 96, i % 96))).collect();
        d.begin(&call);
    }
}

/// The longest of `rounds` runs of `f`, in milliseconds.
fn longest(rounds: u32, mut f: impl FnMut() -> std::time::Duration) -> f64 {
    (0..rounds)
        .map(|_| f())
        .max()
        .unwrap_or_default()
        .as_secs_f64()
        * 1e3
}

/// Measured, not pinned (A2.3 (b), Q-10812, Q-11130): the `begin` that folds a full key map, and the one that escalates the
/// most series that each hold a day mark and a pair.
#[test]
#[ignore = "a measurement"]
fn measure_the_worst_begin() {
    for series in [64u32, 512, 65_536] {
        let ms = longest(3, || {
            let d = Dirty::default();
            spread(&d, series);
            let t0 = std::time::Instant::now();
            d.begin(&[(1 << 20, 0)]);
            let took = t0.elapsed();
            assert!(d.sizes().0.0 <= KEYS_MAX / 2 + 1);
            took
        });
        eprintln!("measure begin fold {series} series: {ms:.3} ms");
    }
    let ms = longest(3, || {
        let d = Dirty::default();
        let mut s = 0u32;
        while d.sizes().0.1 < DAYS_MAX - DAYS_MAX / 8 {
            d.begin(&(0..9).map(|i| (s, q(0, i))).collect::<Vec<Key>>());
            s += 1;
        }
        for x in 0..s {
            if d.covering((x, q(0, 0))).unwrap().0 == 1 {
                d.begin(&[(x, q(1, 0))]);
            }
        }
        let n = KEYS_MAX + 1 - d.sizes().0.0;
        let y: Vec<Key> = (0..n as i64).map(|i| (1 << 20, q(i, 0))).collect();
        d.begin(&y[..n - 1]);
        let t0 = std::time::Instant::now();
        d.begin(&y[n - 1..]);
        let took = t0.elapsed();
        assert!(d.routing_holds());
        took
    });
    eprintln!("measure begin escalating day holders: {ms:.3} ms");
}

/// Measured, not pinned (A2.3 (c), Q-10812): `bound_work` at [`WORK_MAX`] over 65,536 pairs in `series` series.
#[test]
#[ignore = "a measurement"]
fn measure_the_worst_bound_work() {
    for series in [64u32, 512, 65_536] {
        let d = Dirty::default();
        spread(&d, series);
        let t0 = std::time::Instant::now();
        let n = d.bound_work(WORK_MAX).len();
        let ms = t0.elapsed().as_secs_f64() * 1e3;
        eprintln!("measure bound_work {series} series: {ms:.3} ms, {n} escalated");
    }
}

#[derive(Clone, Debug)]
enum Op {
    Begin(Vec<(u32, i64, i64)>),
    Settle(usize, u8),
    Fill(u32, i64, i64),
    Rebuild(u32),
    BoundWork(usize),
    Take,
    Cleared,
}

fn op() -> impl Strategy<Value = Op> {
    let key = (0..3u32, 0..4i64, 0..6i64);
    prop_oneof![
        4 => prop::collection::vec(key.clone(), 1..6).prop_map(Op::Begin),
        4 => (any::<usize>(), 0..3u8).prop_map(|(i, o)| Op::Settle(i, o)),
        1 => key.prop_map(|(s, d, i)| Op::Fill(s, d, i)),
        1 => (0..3u32).prop_map(Op::Rebuild),
        1 => (0..200usize).prop_map(Op::BoundWork),
        2 => Just(Op::Take),
        2 => Just(Op::Cleared),
    ]
}

/// What the oracle holds of one (call, key): unsettled, or settled through a position ([`UNKNOWN`] when unknown).
type Entry = Option<LogPos>;

/// What a call marked: pairs, or a series for rebuilding.
#[derive(Clone, Debug)]
enum Marked {
    Keys(Vec<Key>),
    Series(u32),
}

#[derive(Default)]
struct Oracle {
    keys: BTreeMap<(usize, Key), Entry>,
    series: BTreeMap<(usize, u32), Entry>,
    calls: Vec<(Marked, bool)>,
    found: usize,
}

impl Oracle {
    fn settle(&mut self, call: usize, out: Option<Option<LogPos>>) {
        let (m, _) = self.calls[call].clone();
        self.calls[call].1 = true;
        let ks: Vec<Key> = match &m {
            Marked::Keys(ks) => ks.clone(),
            Marked::Series(_) => Vec::new(),
        };
        let set = |e: &mut Entry| *e = Some(out.flatten().unwrap_or(UNKNOWN));
        match out {
            Some(None) => {
                for k in &ks {
                    self.keys.remove(&(call, *k));
                }
                if let Marked::Series(s) = m {
                    self.series.remove(&(call, s));
                }
            }
            _ => {
                ks.iter()
                    .for_each(|k| set(self.keys.get_mut(&(call, *k)).unwrap()));
                if let Marked::Series(s) = m {
                    set(self.series.get_mut(&(call, s)).unwrap());
                }
            }
        }
    }

    fn cleared(&mut self, quarters: &BTreeSet<Key>, series: &BTreeSet<u32>, k: LogPos) {
        let within = |e: &Entry| e.is_some_and(|l| l <= k);
        self.keys.retain(|(_, key), e| {
            !(within(e) && (quarters.contains(key) || series.contains(&key.0)))
        });
        self.series
            .retain(|(_, s), e| !(within(e) && series.contains(s)));
    }
}

/// Every pair and series the oracle still holds is covered by a mark at least as unsettled and as late.
fn covers(d: &Dirty, o: &Oracle) -> Result<(), TestCaseError> {
    let check = |cov: Option<(u8, u32, LogPos)>, e: &Entry, min: u8, what: String| {
        let (level, pending, last) =
            cov.ok_or_else(|| TestCaseError::fail(format!("{what} uncovered")))?;
        prop_assert!(level >= min, "{what} under a finer mark");
        match e {
            None => prop_assert!(pending > 0, "{what} unsettled, mark settled"),
            Some(l) => prop_assert!(last >= *l, "{what} through {l:?}, mark through {last:?}"),
        }
        Ok(())
    };
    for ((c, k), e) in &o.keys {
        check(d.covering(*k), e, 0, format!("call {c} key {k:?}"))?;
    }
    for ((c, s), e) in &o.series {
        check(d.covering((*s, 0)), e, 2, format!("call {c} series {s}"))?;
    }
    Ok(())
}

/// A checkpoint's taken set and its K.
type Taken = (Vec<Key>, Vec<(u32, i64)>, BTreeSet<u32>, LogPos);

fn run(ops: &[Op]) -> Result<(), TestCaseError> {
    let d = Dirty::with_bounds(4, 2);
    let mut o = Oracle::default();
    let mut pos = 1u64;
    let mut taken: Option<Taken> = None;
    for op in ops {
        match op {
            Op::Begin(ks) => {
                let mut ks: Vec<Key> = ks.iter().map(|&(s, dd, i)| (s, q(dd, i))).collect();
                ks.sort_unstable();
                ks.dedup();
                let c = o.calls.len();
                for k in &ks {
                    o.keys.insert((c, *k), None);
                }
                o.calls.push((Marked::Keys(ks.clone()), false));
                d.begin(&ks);
            }
            Op::Rebuild(s) => {
                let c = o.calls.len();
                o.series.insert((c, *s), None);
                o.calls.push((Marked::Series(*s), false));
                d.rebuild(*s);
            }
            Op::Settle(i, out) => {
                let open: Vec<usize> = (0..o.calls.len()).filter(|&c| !o.calls[c].1).collect();
                if open.is_empty() {
                    continue;
                }
                let c = open[i % open.len()];
                pos += 1;
                let out = match out {
                    0 => Some(Some(p(pos))),
                    1 => Some(None),
                    _ => None,
                };
                let last = out.ok_or(());
                o.settle(c, out);
                match &o.calls[c].0 {
                    Marked::Keys(ks) => d.settle(ks, last),
                    Marked::Series(s) => d.settle_rebuild(*s, last),
                }
            }
            Op::Fill(s, dd, i) => {
                pos += 1;
                let k = (*s, q(*dd, *i));
                o.found += 1;
                o.keys.insert((usize::MAX - o.found, k), Some(p(pos)));
                d.fill(&BTreeMap::from([(k, p(pos))]), &BTreeMap::new());
            }
            Op::BoundWork(max) => drop(d.bound_work(*max)),
            Op::Take => {
                let (k, ds, s) = d.take();
                taken = Some((k, ds, s, p(pos)));
            }
            Op::Cleared => {
                if let Some((k, ds, s, at)) = taken.take() {
                    let quarters: BTreeSet<Key> = day_plan(&k, &ds).into_iter().collect();
                    o.cleared(&quarters, &s, at);
                    d.cleared(&k, &ds, &s, at);
                }
            }
        }
        prop_assert!(d.routing_holds(), "D1 or D2 broken after {op:?}");
        let ((k, ds, _), counts) = d.sizes();
        prop_assert_eq!(counts, (k, ds));
        covers(&d, &o)?;
    }
    drain(&d, &mut o, pos)
}

/// Settles every open call and clears at a K above them all: nothing is left but marks over an unknown outcome.
fn drain(d: &Dirty, o: &mut Oracle, mut pos: u64) -> Result<(), TestCaseError> {
    for c in 0..o.calls.len() {
        if o.calls[c].1 {
            continue;
        }
        pos += 1;
        o.settle(c, Some(Some(p(pos))));
        match &o.calls[c].0 {
            Marked::Keys(ks) => d.settle(ks, Ok(Some(p(pos)))),
            Marked::Series(s) => d.settle_rebuild(*s, Ok(Some(p(pos)))),
        }
    }
    let (k, ds, s) = d.take();
    let quarters: BTreeSet<Key> = day_plan(&k, &ds).into_iter().collect();
    o.cleared(&quarters, &s, p(pos));
    d.cleared(&k, &ds, &s, p(pos));
    prop_assert!(
        o.keys
            .values()
            .chain(o.series.values())
            .all(|e| *e == Some(UNKNOWN)),
        "the oracle kept a mark the drain settled"
    );
    let unknown: BTreeSet<Key> = o.keys.keys().map(|(_, k)| *k).collect();
    let series: BTreeSet<u32> = o.series.keys().map(|(_, s)| *s).collect();
    let (k, ds, s) = d.take();
    for key in &k {
        prop_assert!(unknown.contains(key), "{key:?} left after the drain");
    }
    for day in &ds {
        prop_assert!(
            unknown.iter().any(|x| x.0 == day.0 && day_of(x.1) == day.1),
            "day {day:?} left after the drain"
        );
    }
    for x in &s {
        prop_assert!(
            series.contains(x) || unknown.iter().any(|k| k.0 == *x),
            "series {x} left after the drain"
        );
    }
    Ok(())
}

proptest! {
    #[test]
    fn the_bounded_set_covers_every_mark_of_the_exact_set_and_drains_to_its_unknown_outcomes(
        ops in prop::collection::vec(op(), 1..80)
    ) {
        run(&ops)?;
    }
}

#[test]
fn day_plan_expands_a_day_to_its_covered_quarter_hours_and_keeps_each_pair_once() {
    let first = kvik_tree::FIRST_DAY;
    let mut want: Vec<Key> = (0..96).map(|i| (1, first + i * QUARTER)).collect();
    want.push((2, first));
    assert_eq!(day_plan(&[(2, first), (1, first + QUARTER)], &[(1, first)]), want);
    assert!(day_plan(&[], &[(1, first - DAY)]).is_empty(), "before the first day");
    let last = i64::MAX - i64::MAX.rem_euclid(QUARTER) - QUARTER;
    let plan = day_plan(&[], &[(3, day_of(last))]);
    assert_eq!(plan.last(), Some(&(3, last)), "the last day ends at its last whole quarter-hour");
    assert_eq!(plan.len() as i64, (last - day_of(last)) / QUARTER + 1);
}

#[test]
fn day_of_a_quarter_hour_is_its_utc_day() {
    assert_eq!(day_of(q(3, 95)), q(3, 0));
    assert_eq!(day_of(-QUARTER), -DAY);
}
