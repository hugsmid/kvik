//! A gate's reseed over a released prefix: what the log gave before the release (Q-13612).

use kvik_model::types::SeriesId as CoreId;

use super::live_released::ticking;
use super::lost_file::{damage, live_compacted};
use super::*;
use crate::consume::{DeliveryKind, Select, Start};
use crate::gate::{Gate, GateState, Input};

const HOUR: i64 = 3_600_000_000_000;

fn gauge(name: &str) -> SeriesSpec {
    let kind = Kind::Gauge {
        value: crate::ValueType::F64,
    };
    SeriesSpec::new(name, kind, "%")
}

fn put(w: &Arc<Writer>, id: SeriesId, t: Timestamp, v: f64) {
    let r = Reading::new(id, t, Value::F64(v));
    wait(w.emit(&[r], Intent::Normal, true).unwrap());
}

/// The states the consumer's deliveries carry, each confirmed.
fn states(w: &Writer) -> Vec<GateState> {
    let mut out = Vec::new();
    while let Some(d) = w.poll_delivery("c", None).unwrap() {
        w.confirm("c", d.id).unwrap();
        match d.kind {
            DeliveryKind::Resync(r) => out.extend(r.gates.into_iter().map(|g| g.state)),
            DeliveryKind::Transition(t) => out.extend(t.to),
            _ => {}
        }
    }
    out
}

fn watch(w: &Writer, name: &str, id: SeriesId) {
    let gate = Gate::change(Input::value(id)).deadband(1.0);
    w.watch("c", name, &gate).unwrap();
}

fn take(w: &Writer) -> Vec<GateState> {
    w.take_consumer("c", Start::Now, &Select::None).unwrap();
    states(w)
}

/// A consumer of gates on the series `quiet` and `split`, `new` being one no gate reads, `idle` after their newest
/// facts: these lie in the first of three sealed segments, the lower two of them released if `release`, and `split` has
/// an older fact in the kept log.
struct Gated {
    r: Rig,
    w: Arc<Writer>,
    quiet: SeriesId,
    split: SeriesId,
    new: SeriesId,
}

fn gated(name: &str, release: bool, idle: Duration) -> Gated {
    let (r, w, main) = sealed_store(name, 0);
    let [quiet, split, new] = ticking(&r, || {
        let ids = ["a/b/quiet", "a/b/split", "a/b/new"].map(|n| w.define(&gauge(n)).unwrap());
        take(&w);
        watch(&w, "quiet", ids[0]);
        watch(&w, "split", ids[1]);
        let now = r.clock.wall();
        put(&w, ids[0], now, 72.0);
        put(&w, ids[2], now, 50.0);
        put(&w, ids[1], now, 35.0);
        assert_eq!(states(&w).last(), Some(&value(35.0)));
        for k in 0..3 {
            seal_one(&r, &w, main, k);
        }
        put(&w, ids[1], Timestamp(now.0 - HOUR), 10.0);
        states(&w);
        ids
    });
    if release {
        let gone = compact_and_release(&r, &w, 2, true);
        ticking(&r, || emit(&w, main, 1_000, "ABOVE"));
        unlink(&r, &gone);
    }
    r.clock.advance(idle);
    Gated {
        r,
        w,
        quiet,
        split,
        new,
    }
}

impl Gated {
    /// Stops the store and opens it with no cursor file, so that the next take reseeds.
    fn reopened(self, seeded: bool) -> Self {
        self.w.shutdown().unwrap();
        drop(self.w);
        self.r
            .fs
            .remove_file(&self.r.dir.join("cursors/c.cur"))
            .unwrap();
        if !seeded {
            kvik_log::directory::void_series(&self.r.fs, &self.r.dir).unwrap();
        }
        let w = Writer::open(&self.r.config).unwrap();
        assert_eq!(w.stats().ingest.start_seeded, seeded);
        Gated { w, ..self }
    }

    fn errors(&self) -> u64 {
        self.w.stats().delivery.gate_errors
    }
}

fn value(v: f64) -> GateState {
    GateState::Value(Value::F64(v))
}

/// Within the first window a history read tries, past it, and past the last.
const IDLE: [u64; 3] = [0, 5, 300];

fn days(n: u64) -> Duration {
    Duration::from_secs(n * 86_400)
}

#[test]
fn a_gate_reseeded_over_a_released_prefix_starts_from_the_released_fact() {
    for release in [false, true] {
        for (idle, seeded) in IDLE.into_iter().flat_map(|d| [(d, true), (d, false)]) {
            let what = format!("release {release}, {idle} days, seeded {seeded}");
            let name = format!("released-gates-{release}-{idle}-{seeded}");
            let g = gated(&name, release, days(idle)).reopened(seeded);
            let got = ticking(&g.r, || take(&g.w));
            assert_eq!(got, [value(72.0), value(35.0)], "{what}");
            assert_eq!(g.errors(), 0, "{what}");
            g.w.shutdown().unwrap();
        }
    }
}

#[test]
fn a_gate_watched_anew_on_a_quiet_series_starts_from_the_released_fact() {
    for release in [false, true] {
        for idle in IDLE {
            let name = format!("released-gates-new-{release}-{idle}");
            let g = gated(&name, release, days(idle));
            let got = ticking(&g.r, || {
                watch(&g.w, "new", g.new);
                states(&g.w)
            });
            let what = format!("release {release}, {idle} days");
            assert_eq!(got, [value(50.0)], "{what}");
            g.w.shutdown().unwrap();
        }
    }
}

#[test]
fn a_gate_reseed_over_a_file_that_cannot_be_read_is_an_error_not_an_absent_series() {
    for idle in IDLE {
        let g = gated(&format!("released-gates-damaged-{idle}"), true, days(idle));
        for f in live_compacted(&g.w) {
            damage(&g.r, &f);
        }
        let before = g.errors();
        let got = ticking(&g.r, || {
            watch(&g.w, "new", g.new);
            states(&g.w)
        });
        assert_eq!((got, g.errors() > before), (vec![], true), "{idle} days");
        g.w.shutdown().unwrap();
    }
}

#[test]
fn bounded_gate_history_over_a_released_prefix_answers_as_the_whole_series_does() {
    for idle in IDLE {
        let g = gated(&format!("released-gates-bounded-{idle}"), true, days(idle));
        let now = g.r.clock.wall().0;
        for id in [g.quiet, g.split] {
            for back in [0, 1, 2, 24, 30, 24 * 10, 24 * 400] {
                let from = now - back * HOUR;
                let hub = g.w.hub().unwrap();
                let differs = hub.run(move |d, _| d.gate_history_differs(CoreId(id.0), now, from));
                assert_eq!(differs, None, "{idle} days, {id:?}, {back} h back");
            }
        }
        g.w.shutdown().unwrap();
    }
}
