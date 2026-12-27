//! The kept middle of a window fold (Q-13449), against the fold as it was before.

use super::*;

/// A node with its numbers by bit pattern: −0.0 is not 0.0 (Q-181).
fn bits(n: &kt::Node) -> (kt::Node, [Option<u64>; 2]) {
    let ends = match &n.body {
        kt::Body::Gauge { min, max, .. } | kt::Body::Interval { min, max, .. } => [*min, *max],
        _ => [None, None],
    };
    (n.clone(), ends.map(|x| x.map(f64::to_bits)))
}

/// `ops` with zeros of either sign among the numbers of a gauge, and with runs of steps after some evaluations: by the
/// second, by the minute, and past a day.
fn stepped(p: &Params, ops: Vec<Op>) -> Vec<Op> {
    let mut out = Vec::new();
    for (k, op) in ops.into_iter().enumerate() {
        match op {
            Put(t, kt::Value::F64(x)) if p.kind != Kind::Counter && x % 5.0 < 2.0 => {
                out.push(Put(t, g(if x % 5.0 < 1.0 { -0.0 } else { 0.0 })));
            }
            At(n) => {
                out.push(At(n));
                let (steps, by) = match k % 12 {
                    1 => (130, SECOND),
                    3 | 7 => (80, MINUTE),
                    5 => (130, 13 * MINUTE),
                    _ => (0, 0),
                };
                out.extend((1..=steps).map(|i| At(n + i * by)));
            }
            op => out.push(op),
        }
    }
    out
}

proptest! {
    /// Every complete evaluation is the fold's as it was before its middle was kept (Q-13449), the node bit for bit,
    /// from no more reads but one for the hour a seed starts in.
    #[test]
    fn a_fold_gives_the_present_folds_node_bit_for_bit(
        p in kinds(),
        width in prop_oneof![4 => widths(), 1 => 4 * CAP..8 * CAP],
        small in any::<bool>(),
        steps in steps(),
    ) {
        let c = if small {
            Coalesce { minutes: 2, quarters: 3 }
        } else {
            Coalesce::default()
        };
        let mut f = Fold::new(3, p, width).with_coalesce(c);
        let mut was = super::super::present::Fold::new(3, p, width).with_coalesce(c);
        let (mut s, mut t) = (Store::default(), Store::default());
        let (mut now, mut short) = (T0, false);
        for op in stepped(&p, ops_of(&p, width, &steps)) {
            match op {
                Put(at, v) => {
                    s.facts.insert(at, v.clone());
                    t.facts.insert(at, v.clone());
                    f.touched(at, Some(&(at, v.clone())));
                    was.touched(at, Some(&(at, v)));
                }
                Drop(at) => {
                    if s.facts.remove(&at).is_some() {
                        t.facts.remove(&at);
                        f.touched(at, None);
                        was.touched(at, None);
                    }
                }
                At(n) => {
                    now = now.max(n);
                    let (e, w) = (f.node(now, &mut s), was.node(now, &mut t));
                    // The two read a seed in other ranges, so a short answer may fail one and not the other.
                    if e.complete && w.complete {
                        prop_assert_eq!(bits(&e.node), bits(&w.node), "now {} width {}", now - T0, width);
                    }
                    short |= !e.complete || !w.complete;
                    prop_assert!(short || e.reopened <= w.reopened + 1, "{} {}", e.reopened, w.reopened);
                }
                Op::Short => {
                    s.short = true;
                    t.short = true;
                }
                Op::Reset => {
                    f.reset();
                    was.reset();
                }
            }
        }
    }
}

const YEAR: Nanos = 365 * CAP;

/// A fold over a year with a reading every 50 minutes, evaluated at the instant given.
fn a_year(p: Params) -> (Fold, Store, Nanos) {
    let now = T0 + 2 * YEAR;
    let mut s = Store::default();
    for i in 0..11_000 {
        let t = now - i * 50 * MINUTE;
        let t = t - t.rem_euclid(p.interval.map_or(1, |iv| iv.length));
        s.facts.insert(t, value(&p, (i % 250) as u8));
    }
    let mut f = Fold::new(1, p, YEAR);
    f.node(now, &mut s);
    (f, s, now)
}

/// Units merged for the fold's middle by an evaluation at `now`, whose node is checked.
fn merged(f: &mut Fold, s: &mut Store, now: Nanos) -> usize {
    let before = super::super::middle::merges();
    let e = f.node(now, s);
    let n = super::super::middle::merges() - before;
    assert_eq!(e.node, oracle(&f.params, &s.all(), f.width, now));
    n
}

#[test]
fn a_tick_inside_a_minute_merges_no_middle_unit() {
    for p in [gauge(), Params::interval(MINUTE, 0)] {
        let (mut f, mut s, now) = a_year(p);
        // `now` lies 17 s past a minute.
        for k in 1..40 {
            assert_eq!(merged(&mut f, &mut s, now + k * SECOND), 0, "{k}");
        }
    }
}

#[test]
fn a_minute_step_merges_a_bounded_number_of_units() {
    for p in [gauge(), Params::interval(MINUTE, 0)] {
        let (mut f, mut s, now) = a_year(p);
        let mut worst = Vec::new();
        for k in 1..=36 * 60 {
            let t = now + k * MINUTE;
            if k % 7 == 0 {
                let t = t - t.rem_euclid(MINUTE);
                s.facts.insert(t, g(k as f64));
                f.touched(t, Some(&(t, g(k as f64))));
            }
            let before = super::super::middle::merges();
            f.node(t, &mut s);
            worst.push(super::super::middle::merges() - before);
        }
        assert_eq!(merged(&mut f, &mut s, now + 36 * HOUR), 0);
        worst.sort_unstable();
        // The minutes of the hour the head enters; and the whole middle where those kept for the head run out.
        let whole = worst.iter().rev().take_while(|n| **n > 64).count();
        assert!(whole <= 3, "{:?}", &worst[worst.len() - 8..]);
    }
}

#[test]
fn a_late_fact_a_withdrawal_and_a_jump_each_rebuild_the_middle() {
    let (mut f, mut s, now) = a_year(gauge());
    let units = f.units_held();
    let late = now - 100 * CAP;
    s.facts.insert(late, g(-7.0));
    f.touched(late, Some(&(late, g(-7.0))));
    assert!(merged(&mut f, &mut s, now) > units / 2);
    s.facts.remove(&late);
    f.touched(late, None);
    assert!(merged(&mut f, &mut s, now) > units / 2);
    let now = now + 70 * CAP;
    assert!(merged(&mut f, &mut s, now) > units / 2);
    // One in the last hour, whole or not, leaves the rest merged.
    let late = now - 2 * MINUTE;
    s.facts.insert(late, g(99.0));
    f.touched(late, Some(&(late, g(99.0))));
    let n = merged(&mut f, &mut s, now);
    assert!(n <= 150, "{n}");
}

#[test]
fn the_middle_is_counted_in_the_folds_bytes() {
    let (mut f, _, _) = a_year(gauge());
    let (with, middle) = (f.bytes(), f.middle.bytes());
    f.middle.clear();
    assert_eq!(f.bytes(), with - middle);
    let node = std::mem::size_of::<kt::Node>();
    assert!(middle >= super::super::middle::FRONT * node, "{middle}");
    assert!(
        middle <= (super::super::middle::FRONT + 70) * 2 * node,
        "{middle}"
    );
}
