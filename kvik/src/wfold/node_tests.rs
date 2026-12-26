//! `Source::node`: a fold fed stored nodes against the reference model's window, and which units it asks for.

use super::tests::{CAP, Op, Spans, Store, T0, g, gauge, kinds, ops_within, oracle, steps};
use super::units::{Coalesce, minute_floor};
use super::{Evaluated, Fold, RAW_WIDTH, SEED_READ_MAX, SEED_SPAN, Source, Sourced};
use crate::fold::{self, Reading};
use kvik_model as km;
use kvik_model::summary::Params;
use kvik_model::types::{DAY, HOUR, MINUTE, Nanos, QUARTER, SECOND};
use kvik_tree as kt;
use proptest::prelude::*;

mod bounded;

/// An hour edge: `T0` is 17 s past it.
const H0: Nanos = T0 - 17 * SECOND;
const WIDEST: Nanos = 400 * DAY;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Ask {
    Read(Nanos, Nanos),
    /// Answered with a node.
    Taken(Nanos, Nanos),
    Declined(Nanos, Nanos),
}

/// Which aligned units are answered with a node.
#[derive(Clone, Copy, Debug)]
enum Mask {
    Never,
    Always,
    /// Declines one unit in `one_in`, drawn by `seed`.
    Drawn {
        seed: u64,
        one_in: u64,
    },
    /// Declines whole UTC days, one in `one_in`, drawn by `seed`.
    Days {
        seed: u64,
        one_in: u64,
    },
    /// Declines every unit that touches `[from, to)`.
    Gap(Nanos, Nanos),
    /// Declines every unit that touches the first quarter of one of the `.1` hours from `.0`.
    FirstQuarters(Nanos, i64),
}

fn drawn(x: u64, one_in: u64) -> bool {
    !(x.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 40).is_multiple_of(one_in)
}

impl Mask {
    fn answers(self, from: Nanos, to: Nanos) -> bool {
        match self {
            Mask::Never => false,
            Mask::Always => true,
            Mask::Drawn { seed, one_in } => drawn(
                (from / QUARTER) as u64 ^ seed ^ ((to - from) as u64),
                one_in,
            ),
            Mask::Days { seed, one_in } => drawn(from.div_euclid(DAY) as u64 ^ seed, one_in),
            Mask::Gap(a, b) => to <= a || b <= from,
            Mask::FirstQuarters(a, n) => !(0..n).any(|h| {
                let q = a + h * HOUR;
                from < q + QUARTER && q < to
            }),
        }
    }
}

/// A store that also answers nodes: the fold over the readings it holds.
struct Noded {
    store: Store,
    np: kt::Params,
    mask: Mask,
    asked: Vec<Ask>,
}

impl Noded {
    fn new(p: &Params, mask: Mask) -> Noded {
        Noded {
            store: Store::default(),
            np: fold::node_params(p),
            mask,
            asked: Vec::new(),
        }
    }

    fn put(&mut self, f: &mut Fold, t: Nanos, v: kt::Value) {
        self.store.facts.insert(t, v.clone());
        f.touched(t, Some(&(t, v)));
    }

    fn asked(&mut self) -> Vec<Ask> {
        std::mem::take(&mut self.asked)
    }
}

impl Source for Noded {
    fn readings(&mut self, s: u32, from: Nanos, to: Nanos) -> Sourced {
        self.asked.push(Ask::Read(from, to));
        self.store.readings(s, from, to)
    }

    fn node(&mut self, _: u32, from: Nanos, to: Nanos) -> Option<kt::Node> {
        let len = to - from;
        assert!(len == QUARTER || len == HOUR, "a quarter or an hour: {len}");
        assert_eq!(from.rem_euclid(len), 0, "aligned");
        if !self.mask.answers(from, to) {
            self.asked.push(Ask::Declined(from, to));
            return None;
        }
        self.asked.push(Ask::Taken(from, to));
        let held: Vec<Reading> = self
            .store
            .facts
            .range(from..to)
            .map(|(t, v)| (*t, v.clone()))
            .collect();
        Some(kt::fold(&self.np, from, to, &held))
    }
}

fn names() -> Vec<String> {
    (0..3).map(|i| format!("s{i}")).collect()
}

/// The reference model's window `[now − width, now)` over `all`.
fn model_window(p: &Params, all: &[Reading], width: Nanos, now: Nanos) -> km::summary::Node {
    let names = names();
    let all: Vec<(Nanos, km::types::Value)> = all
        .iter()
        .map(|(t, v)| {
            let v = match v {
                kt::Value::F64(x) => km::types::Value::Num(*x),
                kt::Value::Bool(b) => km::types::Value::Bool(*b),
                kt::Value::State(i) => km::types::Value::Str(names[usize::from(*i)].clone()),
                kt::Value::Text(s) => km::types::Value::Str(s.clone()),
            };
            (*t, v)
        })
        .collect();
    km::oracle::window(p, &all, now - width, now, now)
}

/// Runs `ops`, the source answering nodes by `masks` in turn. Every complete evaluation is compared with the model's
/// window and, as the node itself, with the fold over the readings.
fn run(
    f: &mut Fold,
    p: &Params,
    width: Nanos,
    ops: &[Op],
    masks: &[Mask],
) -> Result<Vec<Evaluated>, TestCaseError> {
    let mut src = Noded::new(p, Mask::Never);
    let mut out = Vec::new();
    let mut now = T0;
    for op in ops {
        match op {
            Op::Put(t, v) => src.put(f, *t, v.clone()),
            Op::Drop(t) => {
                if src.store.facts.remove(t).is_some() {
                    f.touched(*t, None);
                }
            }
            Op::At(n) => {
                now = now.max(*n);
                src.mask = masks[out.len() % masks.len()];
                let short = src.store.short;
                let e = f.node(now, &mut src);
                let (mut reads, mut taken) = (0, 0);
                for a in src.asked() {
                    let (from, to) = match a {
                        Ask::Read(..) => {
                            reads += 1;
                            continue;
                        }
                        Ask::Taken(from, to) => {
                            taken += 1;
                            (from, to)
                        }
                        Ask::Declined(from, to) => (from, to),
                    };
                    prop_assert!(width > RAW_WIDTH && p.interval.is_none());
                    prop_assert!(from >= minute_floor(now - width) + MINUTE);
                    prop_assert!(to <= minute_floor(now));
                }
                prop_assert_eq!((e.reopened, e.nodes), (reads, taken));
                if e.deferred {
                    prop_assert!(f.bounded && width > SEED_READ_MAX);
                    prop_assert_eq!((e.complete, reads), (false, 0));
                } else if !short || e.complete {
                    prop_assert!(e.complete);
                    let all = src.store.all();
                    let want = oracle(p, &all, width, now);
                    prop_assert_eq!(&e.node, &want, "now {} width {}", now - T0, width);
                    prop_assert_eq!(
                        fold::model_node(e.node.clone(), &names()),
                        model_window(p, &all, width, now)
                    );
                }
                out.push(e);
            }
            Op::Short => src.store.short = true,
            Op::Reset => f.reset(),
        }
    }
    Ok(out)
}

fn widths() -> impl Strategy<Value = Nanos> {
    prop_oneof![
        2 => 1i64..=RAW_WIDTH,
        8 => RAW_WIDTH + 1..6 * HOUR,
        6 => 6 * HOUR..4 * DAY,
        1 => 4 * DAY..30 * DAY,
        1 => 30 * DAY..=WIDEST,
        1 => Just(WIDEST),
    ]
}

/// [`histories`] over widths past a day, with masks that decline whole days: some evaluations of a bounded fold need
/// more readings than it may ask for.
fn gapped() -> impl Strategy<Value = (Params, Nanos, Vec<Op>, Vec<Mask>)> {
    let width = prop_oneof![
        1 => DAY + 1..2 * DAY,
        6 => 2 * DAY..8 * DAY,
        1 => 8 * DAY..=WIDEST,
    ];
    let mask = (0u8..4, any::<u64>());
    (
        kinds(),
        width,
        any::<bool>(),
        steps(),
        prop::collection::vec(mask, 1..5),
    )
        .prop_map(|(p, width, deep, steps, masks)| {
            let span = if deep { width } else { 6 * HOUR } + 10 * MINUTE;
            let ops = ops_within(&p, width, span, 2 * DAY, &steps);
            let masks = masks
                .into_iter()
                .map(|(m, seed)| match m {
                    0 => Mask::Never,
                    1 => Mask::Always,
                    2 => Mask::Drawn { seed, one_in: 8 },
                    _ => Mask::Days { seed, one_in: 3 },
                })
                .collect();
            (p, width, ops, masks)
        })
}

/// A drawn history: parameters, width, its operations and the masks in turn. Half the wide histories reach over the
/// whole width with their late facts. Past four days no mask declines every unit, since a seed from readings folds
/// every minute of the width.
fn histories() -> impl Strategy<Value = (Params, Nanos, Vec<Op>, Vec<Mask>)> {
    let mask = (0u8..4, any::<u64>());
    (
        kinds(),
        widths(),
        any::<bool>(),
        steps(),
        prop::collection::vec(mask, 1..5),
    )
        .prop_map(|(p, width, deep, steps, masks)| {
            let near = width.min(3 * HOUR) * 2;
            let span = if deep { near.max(width) } else { near } + 10 * MINUTE;
            let ops = ops_within(&p, width, span, width.min(DAY), &steps);
            let masks = masks
                .into_iter()
                .map(|(m, seed)| match m {
                    0 if width <= 4 * DAY => Mask::Never,
                    0 | 1 => Mask::Always,
                    _ if width <= 4 * DAY => Mask::Drawn { seed, one_in: 2 },
                    _ => Mask::Drawn { seed, one_in: 64 },
                })
                .collect();
            (p, width, ops, masks)
        })
}

proptest! {
    /// W1: whichever units are served as nodes, every complete evaluation is the model's window.
    #[test]
    fn a_fold_fed_nodes_equals_the_models_window_at_every_step(
        (p, width, ops, masks) in histories(),
        small in any::<bool>(),
    ) {
        let mut f = Fold::new(3, p, width);
        if small {
            f = f.with_coalesce(Coalesce { minutes: 2, quarters: 3 });
        }
        run(&mut f, &p, width, &ops, &masks)?;
    }

    /// The same for a bounded fold, which has a value whenever it was not deferred (Q-12926).
    #[test]
    fn a_bounded_fold_fed_nodes_with_gaps_equals_the_models_window_or_is_deferred(
        (p, width, ops, masks) in gapped(),
        small in any::<bool>(),
    ) {
        let mut f = Fold::new(3, p, width).bounded();
        if small {
            f = f.with_coalesce(Coalesce { minutes: 2, quarters: 3 });
        }
        run(&mut f, &p, width, &ops, &masks)?;
    }
}

#[test]
fn the_drawn_gaps_defer_a_seed_and_a_held_fold_and_are_recovered_from() {
    use proptest::strategy::ValueTree;
    use proptest::test_runner::TestRunner;
    let mut runner = TestRunner::deterministic();
    let (mut seeds, mut held, mut back) = (0, 0, 0);
    for _ in 0..128 {
        let (p, width, ops, masks) = gapped().new_tree(&mut runner).unwrap().current();
        let mut f = Fold::new(3, p, width).bounded();
        let es = run(&mut f, &p, width, &ops, &masks).unwrap();
        seeds += u32::from(es.first().is_some_and(|e| e.deferred));
        for w in es.windows(2) {
            held += u32::from(!w[0].deferred && w[1].deferred);
            back += u32::from(w[0].deferred && !w[1].deferred);
        }
    }
    assert!(
        seeds >= 8 && held >= 8 && back >= 8,
        "{seeds} {held} {back}"
    );
}

#[test]
fn the_drawn_histories_take_nodes_at_a_seed_and_for_a_dirtied_unit() {
    use proptest::strategy::ValueTree;
    use proptest::test_runner::TestRunner;
    let mut runner = TestRunner::deterministic();
    let (mut seeded, mut again) = (0, 0);
    for _ in 0..64 {
        let (p, width, ops, masks) = histories().new_tree(&mut runner).unwrap().current();
        let mut f = Fold::new(3, p, width);
        for (i, e) in run(&mut f, &p, width, &ops, &masks)
            .unwrap()
            .iter()
            .enumerate()
        {
            // A seed reads at least the head minute and the readings ahead.
            if i == 0 {
                seeded += u32::from(e.nodes > 0);
            } else if e.reopened == 0 {
                again += u32::from(e.nodes > 0);
            }
        }
    }
    assert!(seeded >= 16 && again >= 8, "{seeded} {again}");
}

fn hm(h: i64, m: i64) -> Nanos {
    H0 + h * HOUR + m * MINUTE
}

fn every(step: Nanos, from: Nanos, to: Nanos, s: &mut Store) {
    let mut t = from;
    while t < to {
        s.facts.insert(t, g((t.div_euclid(step) % 97) as f64));
        t += step;
    }
}

#[test]
fn a_wide_seed_takes_clean_aligned_units_as_nodes_and_reads_only_the_rest() {
    let (p, width, now) = (gauge(), 3 * HOUR, hm(5, 20) + 17 * SECOND);
    let mut src = Noded::new(&p, Mask::Always);
    every(20 * SECOND, hm(2, 0), now, &mut src.store);
    let e = Fold::new(1, p, width).node(now, &mut src);
    assert_eq!(e.node, oracle(&p, &src.store.all(), width, now));
    assert_eq!((e.reopened, e.nodes), (3, 5));
    use Ask::{Read, Taken};
    assert_eq!(
        src.asked(),
        [
            Taken(hm(2, 30), hm(2, 45)),
            Read(hm(2, 20), hm(2, 30)),
            Taken(hm(2, 45), hm(3, 0)),
            Taken(hm(3, 0), hm(4, 0)),
            Taken(hm(4, 0), hm(5, 0)),
            Taken(hm(5, 0), hm(5, 15)),
            Read(hm(5, 15), hm(5, 21)),
            Read(hm(5, 21), Nanos::MAX),
        ]
    );
}

#[test]
fn a_source_without_nodes_is_asked_for_an_hour_of_readings_at_a_time() {
    let (width, now) = (3 * HOUR, hm(5, 20) + 17 * SECOND);
    let (lo, hi) = (hm(2, 20), hm(5, 21));
    let mut want = vec![
        (lo, hm(3, 0)),
        (hm(3, 0), hm(4, 0)),
        (hm(4, 0), hm(5, 0)),
        (hm(5, 0), hi),
        (hi, Nanos::MAX),
    ];
    assert_eq!(want[1].1 - want[1].0, SEED_SPAN);
    let mut plain = Spans(Store::default(), Vec::new());
    every(20 * SECOND, hm(2, 0), now, &mut plain.0);
    let mut f = Fold::new(1, gauge(), width);
    f.node(now, &mut plain);
    assert_eq!(plain.1, want);
    // A source that declines every unit is asked for the same readings as one without nodes.
    let mut src = Noded::new(&gauge(), Mask::Never);
    every(20 * SECOND, hm(2, 0), now, &mut src.store);
    let e = Fold::new(1, gauge(), width).node(now, &mut src);
    let mut reads = src.asked();
    reads.retain(|a| matches!(a, Ask::Read(..)));
    assert_eq!(
        reads,
        want.iter()
            .map(|(a, b)| Ask::Read(*a, *b))
            .collect::<Vec<_>>()
    );
    assert_eq!(e.nodes, 0);
    // A dirtied hour is one range, too.
    f.touched(hm(3, 10), None);
    plain.0.facts.remove(&hm(3, 10));
    f.node(now + 1, &mut plain);
    want.push((hm(3, 0), hm(4, 0)));
    assert_eq!(plain.1, want);
}

#[test]
fn a_dirtied_hour_asks_for_its_node_again_and_reads_it_when_declined() {
    let (p, width, now) = (gauge(), 12 * HOUR, hm(20, 20));
    let mut src = Noded::new(&p, Mask::Always);
    every(MINUTE, hm(8, 0), now, &mut src.store);
    let mut f = Fold::new(1, p, width);
    f.node(now, &mut src);
    src.asked();
    let hour = (hm(12, 0), hm(13, 0));

    src.put(&mut f, hour.0 + 7 * SECOND, g(1000.0));
    let e = f.node(now + 1, &mut src);
    assert_eq!(src.asked(), [Ask::Taken(hour.0, hour.1)]);
    assert_eq!(e.node, oracle(&p, &src.store.all(), width, now + 1));

    src.mask = Mask::Never;
    src.put(&mut f, hour.0 + 9 * SECOND, g(2000.0));
    let e = f.node(now + 2, &mut src);
    // No quarter of it either: it is read at once.
    let quarters = (0..4).map(|k| (hour.0 + k * QUARTER, hour.0 + (k + 1) * QUARTER));
    let mut want: Vec<Ask> = std::iter::once(hour)
        .chain(quarters)
        .map(|(a, b)| Ask::Declined(a, b))
        .collect();
    want.push(Ask::Read(hour.0, hour.1));
    assert_eq!(src.asked(), want);
    assert_eq!(e.node, oracle(&p, &src.store.all(), width, now + 2));
}

#[test]
fn the_minutes_holding_the_edges_are_never_taken_as_nodes() {
    let p = gauge();
    // The start is on an hour edge, `now` one nanosecond before a quarter's end.
    for (start, now, first, last) in [
        (hm(2, 0), hm(5, 30) - 1, hm(2, 15), hm(5, 15)),
        (hm(2, 0), hm(5, 30), hm(2, 15), hm(5, 30)),
        (hm(1, 59), hm(5, 0) - 1, hm(2, 0), hm(5, 0) - QUARTER),
    ] {
        let mut src = Noded::new(&p, Mask::Always);
        every(20 * SECOND, hm(1, 0), now, &mut src.store);
        let e = Fold::new(1, p, now - start).node(now, &mut src);
        assert_eq!(e.node, oracle(&p, &src.store.all(), now - start, now));
        let taken: Vec<(Nanos, Nanos)> = src
            .asked()
            .into_iter()
            .filter_map(|a| match a {
                Ask::Taken(from, to) => Some((from, to)),
                _ => None,
            })
            .collect();
        assert_eq!(taken.first().unwrap().0, first);
        assert_eq!(taken.last().unwrap().1, last);
    }
}

/// Refuses to be asked for a node.
struct NoNodes(Store);

impl Source for NoNodes {
    fn readings(&mut self, s: u32, from: Nanos, to: Nanos) -> Sourced {
        self.0.readings(s, from, to)
    }

    fn node(&mut self, _: u32, from: Nanos, to: Nanos) -> Option<kt::Node> {
        panic!("asked for the node of [{from}, {to})")
    }
}

#[test]
fn a_narrow_or_interval_fold_never_asks_for_a_node() {
    for (p, width) in [
        (gauge(), RAW_WIDTH),
        (Params::interval(MINUTE, 0), RAW_WIDTH),
        (Params::interval(MINUTE, 0), CAP),
    ] {
        let mut src = NoNodes(Store::default());
        every(MINUTE, H0 - CAP, H0 + HOUR, &mut src.0);
        let mut f = Fold::new(1, p, width);
        for i in 0..40 {
            let now = T0 + i * MINUTE;
            let late = minute_floor(now - width / 2);
            src.0.facts.insert(late, g(500.0));
            f.touched(late, Some(&(late, g(500.0))));
            let e = f.node(now, &mut src);
            assert_eq!(e.node, oracle(&p, &src.0.all(), width, now));
        }
    }
}

/// Answers every unit with a node spoilt by `.1`.
struct Spoilt(Noded, fn(&mut kt::Node));

impl Source for Spoilt {
    fn readings(&mut self, s: u32, from: Nanos, to: Nanos) -> Sourced {
        self.0.readings(s, from, to)
    }

    fn node(&mut self, s: u32, from: Nanos, to: Nanos) -> Option<kt::Node> {
        let mut n = self.0.node(s, from, to)?;
        (self.1)(&mut n);
        Some(n)
    }
}

#[test]
fn a_node_over_another_span_or_kind_is_declined() {
    let (p, width, now) = (gauge(), 12 * HOUR, hm(20, 20));
    let spoil: [fn(&mut kt::Node); 3] = [
        |n| n.start -= MINUTE,
        |n| n.end += MINUTE,
        |n| *n = kt::Node::empty(kt::Kind::Text, n.start, n.end),
    ];
    for spoil in spoil {
        let mut src = Spoilt(Noded::new(&p, Mask::Always), spoil);
        every(MINUTE, hm(8, 0), now, &mut src.0.store);
        let mut f = Fold::new(1, p, width);
        let e = f.node(now, &mut src);
        assert_eq!(e.nodes, 0);
        assert_eq!(e.node, oracle(&p, &src.0.store.all(), width, now));
        src.0.put(&mut f, hm(12, 0) + SECOND, g(1000.0));
        let e = f.node(now + 1, &mut src);
        assert_eq!((e.reopened, e.nodes), (1, 0));
        assert_eq!(e.node, oracle(&p, &src.0.store.all(), width, now + 1));
    }
}

#[test]
fn a_cached_middle_is_dropped_by_a_touch_a_crossing_and_a_reset() {
    let p = gauge();
    let whole = |f: &Fold| {
        let last = f.units.len() - 1;
        f.middle.span() == Some((f.units[1].start, f.units[last].start))
    };
    for width in [10 * MINUTE, 12 * HOUR] {
        let mut now = hm(20, 20);
        let mut src = Noded::new(&p, Mask::Always);
        every(MINUTE, now - width - HOUR, now, &mut src.store);
        let mut f = Fold::new(1, p, width);
        let check = |f: &mut Fold, src: &mut Noded, now, what| {
            let e = f.node(now, src);
            assert_eq!(e.node, oracle(&p, &src.store.all(), width, now), "{what}");
            assert!(whole(f), "{what}");
        };
        check(&mut f, &mut src, now, "seed");
        let (first, end) = (f.units[0].end, f.units.back().unwrap().start);

        // Touches in the first and last middle units and between them; the edge minutes leave the middle alone.
        for t in [first, now - width / 2, end - 1] {
            src.put(&mut f, t, g(1000.0));
            assert!(!whole(&f), "{t}");
            now += 1;
            check(&mut f, &mut src, now, "a touch");
        }
        for t in [first - 1, end] {
            src.put(&mut f, t, g(2000.0));
            assert!(whole(&f), "{t}");
            now += 1;
            check(&mut f, &mut src, now, "a touch at an edge");
        }

        // The head's minute and the tail's end together, `now` having started at a minute's edge.
        now += MINUTE;
        check(&mut f, &mut src, now, "a crossing");

        f.reset();
        assert_eq!(f.middle.span(), None);
        src.store.facts.remove(&(now - width / 2 - MINUTE));
        src.store.facts.insert(end - MINUTE - 1, g(-5.0));
        check(&mut f, &mut src, now, "a reset");
    }
}

#[test]
fn a_cached_middle_is_dropped_when_only_one_edge_crosses_a_minute() {
    let p = gauge();
    // The start is 30 s behind `now` within the minute, so the edges cross apart.
    let (width, t0) = (HOUR + 30 * SECOND, hm(20, 20) + 10 * SECOND);
    let mut src = Noded::new(&p, Mask::Never);
    every(7 * SECOND, hm(18, 0), hm(20, 30), &mut src.store);
    let mut f = Fold::new(1, p, width);
    for i in 0..40 {
        let now = t0 + i * 10 * SECOND;
        let e = f.node(now, &mut src);
        assert_eq!(e.node, oracle(&p, &src.store.all(), width, now), "{i}");
    }
}

#[test]
fn a_wide_seed_from_readings_keeps_no_room_for_a_unit_a_minute() {
    let p = gauge();
    let now = hm(20, 20);
    let mut src = Noded::new(&p, Mask::Never);
    every(MINUTE, now - DAY - HOUR, now, &mut src.store);
    let mut f = Fold::new(1, p, DAY);
    let e = f.node(now, &mut src);
    assert_eq!(e.node, oracle(&p, &src.store.all(), DAY, now));
    let (room, held) = (f.units.capacity(), f.units.len());
    assert!(room <= 2 * held, "room for {room} units, {held} held");
}

/// Seeded with no hour between its edges, the fold merges its middle whole; an hour coalesced later then holds minutes
/// from either side of that merge's end.
#[test]
fn an_hour_dirtied_past_the_end_of_a_merge_inside_it_is_read_where_unanswered() {
    let (p, width) = (gauge(), HOUR + 58 * MINUTE);
    let hour = (hm(1, 0), hm(2, 0));
    // Alone, and after a touch that already dropped the merge past the hour.
    for touches in [vec![hm(1, 59)], vec![hm(2, 14), hm(1, 59)]] {
        let mut src = Noded::new(&p, Mask::Never);
        every(MINUTE, hm(-1, 0), hm(2, 17), &mut src.store);
        let mut f = Fold::new(1, p, width).bounded();
        f.node(hm(1, 59) + 30 * SECOND, &mut src);
        let now = hm(2, 16) + 30 * SECOND;
        f.node(now, &mut src);
        assert!(f.spans().contains(&hour), "{:?}", f.spans());

        for t in touches {
            src.put(&mut f, t + SECOND, g(1000.0));
        }
        // Of the hour, only the first quarter is answered.
        src.mask = Mask::Gap(hm(1, 15), hour.1);
        src.asked();
        let e = f.node(now + 1, &mut src);
        assert_eq!(e.node, oracle(&p, &src.store.all(), width, now + 1));
        let asked = src.asked();
        for m in [15, 30, 45] {
            assert!(asked.contains(&Ask::Read(hm(1, m), hm(1, m) + QUARTER)));
        }
    }
}
