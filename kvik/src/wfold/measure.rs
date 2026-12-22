//! What a window fold holds and costs by width (`docs/measurements/window-fold-nodes.md`).

use super::tests::T0;
use super::units::minute_floor;
use super::{Fold, Source, Sourced};
use crate::fold::{self, Reading};
use kvik_model::summary::Params;
use kvik_model::types::{DAY, HOUR, Kind, MINUTE, Nanos, QUARTER, SECOND};
use kvik_tree as kt;
use std::collections::{BTreeMap, HashMap};
use std::time::{Duration, Instant};

const EVERY: Nanos = 5 * SECOND;
/// Evaluations a second apart: every kind of crossing happens, up to an hour's.
const EVALUATIONS: i64 = 3_900;

/// One reading every 5 s below `end`, generated on demand, and `late` ones; nodes are folded beforehand, an hour at a
/// time, so that a run times the fold and not its source.
struct Generated {
    end: Nanos,
    late: BTreeMap<Nanos, kt::Value>,
    nodes: Option<HashMap<(Nanos, Nanos), kt::Node>>,
}

fn at(t: Nanos) -> Reading {
    let k = t.div_euclid(EVERY);
    (t, kt::Value::F64((k * 7919 % 1000) as f64 / 10.0))
}

impl Generated {
    fn within(&self, from: Nanos, to: Nanos) -> Vec<Reading> {
        let mut t = from + (EVERY - from.rem_euclid(EVERY)) % EVERY;
        let mut out = Vec::new();
        while t < to.min(self.end) {
            out.push(at(t));
            t += EVERY;
        }
        if self.late.range(from..to).next().is_some() {
            out.extend(self.late.range(from..to).map(|(t, v)| (*t, v.clone())));
            out.sort_by_key(|r| r.0);
        }
        out
    }

    fn fold_unit(&mut self, np: &kt::Params, from: Nanos, len: Nanos) {
        let n = kt::fold(np, from, from + len, &self.within(from, from + len));
        self.nodes
            .get_or_insert_default()
            .insert((from, from + len), n);
    }
}

impl Source for Generated {
    fn readings(&mut self, _: u32, from: Nanos, to: Nanos) -> Sourced {
        Sourced {
            before: self.within(from - EVERY, from).pop(),
            within: self.within(from, to),
            complete: true,
        }
    }

    fn node(&mut self, _: u32, from: Nanos, to: Nanos) -> Option<kt::Node> {
        self.nodes.as_ref()?.get(&(from, to)).cloned()
    }
}

fn us(d: Duration) -> f64 {
    d.as_secs_f64() * 1e6
}

fn timed<T>(f: impl FnOnce() -> T) -> (T, Duration) {
    let t = Instant::now();
    let out = f();
    (out, t.elapsed())
}

/// A seeded fold; prints the seed's time, and the heap it kept and peaked at above what was held before.
fn seed(name: &str, p: Params, width: Nanos, src: &mut Generated) -> Fold {
    let heap = crate::heap();
    let held = heap.current_usage();
    heap.reset_peak_usage();
    let mut f = Fold::new(1, p, width);
    let (e, took) = timed(|| f.node(T0, src));
    println!(
        "{name}: seed {:.1} ms, {} readings calls, {} nodes taken; bytes() {}, units {}, heap kept {}, heap peak {}",
        us(took) / 1e3,
        e.reopened,
        e.nodes,
        f.bytes(),
        f.units_held(),
        heap.current_usage().saturating_sub(held),
        heap.peak_usage().saturating_sub(held),
    );
    f
}

fn evaluations(name: &str, f: &mut Fold, src: &mut Generated) -> Nanos {
    let (mut all, mut crossing) = (Vec::new(), Vec::new());
    let mut now = T0;
    let mut most = f.bytes();
    for _ in 0..EVALUATIONS {
        now += SECOND;
        let r = at(now - now.rem_euclid(EVERY));
        if src.end <= r.0 {
            src.end = r.0 + 1;
            f.touched(r.0, Some(&r));
        }
        let (_, took) = timed(|| f.node(now, src));
        all.push(took);
        if minute_floor(now) != minute_floor(now - SECOND) {
            crossing.push(took);
        }
        most = most.max(f.bytes());
    }
    all.sort();
    crossing.sort();
    println!(
        "{name}: per evaluation median {:.1} us, p99 {:.1} us, max {:.1} us; at a minute's crossing median {:.1} us; most bytes() {most}",
        us(all[all.len() / 2]),
        us(all[all.len() * 99 / 100]),
        us(all[all.len() - 1]),
        us(crossing[crossing.len() / 2]),
    );
    now
}

/// The evaluation after a late fact in an hour of the middle, the hour's node answered and declined in turn: the
/// median of 21.
fn late_facts(name: &str, f: &mut Fold, src: &mut Generated, mut now: Nanos, width: Nanos) {
    let np = fold::node_params(&Params::new(Kind::Gauge, None));
    let hour = now - now.rem_euclid(HOUR) - (width / 2).div_euclid(HOUR) * HOUR;
    for answered in [true, false] {
        let mut took = Vec::new();
        for _ in 0..21 {
            now += 1;
            let t = hour + 7 * MINUTE + now.rem_euclid(1_000);
            let r = (t, kt::Value::F64(0.5));
            src.late.insert(t, r.1.clone());
            src.fold_unit(&np, hour, HOUR);
            if !answered {
                src.nodes.as_mut().unwrap().remove(&(hour, hour + HOUR));
            }
            f.touched(t, Some(&r));
            let (e, d) = timed(|| f.node(now, src));
            assert_eq!(
                (e.nodes, e.reopened),
                (u32::from(answered), u32::from(!answered))
            );
            took.push(d);
        }
        took.sort();
        println!(
            "{name}: after a late fact, node answered {answered}: {:.1} us",
            us(took[10])
        );
    }
}

#[test]
#[ignore = "a measurement: run in release with --ignored --nocapture"]
fn window_fold_bytes_and_cost_by_width() {
    let p = Params::new(Kind::Gauge, None);
    let np = fold::node_params(&p);
    for (name, width) in [("24 h", DAY), ("30 d", 30 * DAY), ("400 d", 400 * DAY)] {
        let mut src = Generated {
            end: T0,
            late: BTreeMap::new(),
            nodes: None,
        };
        if width <= 30 * DAY {
            seed(&format!("{name} without nodes"), p, width, &mut src);
        }
        let first = T0 - T0.rem_euclid(HOUR) - width - HOUR;
        for (len, to) in [(HOUR, T0), (QUARTER, T0)] {
            let mut t = first;
            while t < to {
                src.fold_unit(&np, t, len);
                t += len;
            }
        }
        let mut f = seed(name, p, width, &mut src);
        let now = evaluations(name, &mut f, &mut src);
        late_facts(name, &mut f, &mut src, now, width);
    }
    for (name, width) in [("interval 24 h", DAY), ("interval 30 d", 30 * DAY)] {
        let mut src = Generated {
            end: T0,
            late: BTreeMap::new(),
            nodes: None,
        };
        seed(name, Params::interval(EVERY, 0), width, &mut src);
    }
}
