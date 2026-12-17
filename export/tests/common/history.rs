//! Generated histories for the compacted-data differential (roadmap 6.4b): every series kind, late and corrected
//! facts, on a durable store with compaction on.

use std::time::Duration;

use kvik::env::{Env, ManualClock};
use kvik::{
    Backend, ChangedAtKind, CompactionConfig, IntervalLength, Kind, LogConfig, Quality, Reading,
    SeriesId, SeriesSpec, StateValues, Store, StoreConfig, Value, ValueType,
};
use proptest::prelude::*;

use super::{at, block_on, start};

/// The series kinds a history covers, in definition order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shape {
    Gauge,
    Counter,
    Bool,
    Named,
    Text,
    Interval,
    Versioned,
}

pub const SHAPES: [Shape; 7] = [
    Shape::Gauge,
    Shape::Counter,
    Shape::Bool,
    Shape::Named,
    Shape::Text,
    Shape::Interval,
    Shape::Versioned,
];

const QUARTER: i64 = 900;

/// One generated reading: the shape it goes to, a slot that becomes `t`, and seeds for value, quality and version.
#[derive(Clone, Debug)]
pub struct Gen {
    pub shape: usize,
    pub slot: i64,
    pub value: i64,
    pub quality: u8,
    pub version: u64,
}

/// A history: batches before the first compaction, then batches landing late or correcting compacted facts.
#[derive(Clone, Debug)]
pub struct History {
    pub early: Vec<Vec<Gen>>,
    pub late: Vec<Vec<Gen>>,
}

fn value() -> impl Strategy<Value = i64> {
    prop_oneof![1 => -3i64..0, 4 => 0i64..1_000]
}

fn gen_reading() -> impl Strategy<Value = Gen> {
    (0..SHAPES.len(), 0i64..24, value(), 0u8..4, 1u64..6).prop_map(
        |(shape, slot, value, quality, version)| Gen {
            shape,
            slot,
            value,
            quality,
            version,
        },
    )
}

fn batches() -> impl Strategy<Value = Vec<Vec<Gen>>> {
    prop::collection::vec(prop::collection::vec(gen_reading(), 1..12), 1..5)
}

/// Histories small enough for 1,024 cases.
pub fn history() -> impl Strategy<Value = History> {
    (batches(), batches()).prop_map(|(early, late)| History { early, late })
}

/// The spec of each shape.
pub fn spec(shape: Shape) -> SeriesSpec {
    let f64_ = ValueType::F64;
    match shape {
        Shape::Gauge => SeriesSpec::new("site/meter/power", Kind::Gauge { value: f64_ }, "W"),
        Shape::Counter => SeriesSpec::new("site/meter/energy", Kind::Counter { value: f64_ }, "Wh"),
        Shape::Bool => SeriesSpec::new(
            "site/door/open",
            Kind::State {
                values: StateValues::Bool,
            },
            "",
        ),
        Shape::Named => SeriesSpec::new(
            "site/pump/mode",
            Kind::State {
                values: StateValues::Named(vec!["off".into(), "heat".into(), "cool".into()]),
            },
            "",
        ),
        Shape::Text => SeriesSpec::new("site/pump/note", Kind::Text, ""),
        Shape::Interval => SeriesSpec::new(
            "site/meter/import",
            Kind::Interval {
                value: f64_,
                length: IntervalLength::Fixed {
                    d: Duration::from_secs(QUARTER as u64),
                    phase: Duration::ZERO,
                },
            },
            "kWh",
        ),
        Shape::Versioned => SeriesSpec::new("site/meter/revised", Kind::Gauge { value: f64_ }, "W")
            .versioned(ChangedAtKind::Version),
    }
}

/// The reading a generated entry stands for; slots repeat, so a later entry at the same `t` corrects an earlier one.
pub fn reading(ids: &[SeriesId], g: &Gen) -> Reading {
    let shape = SHAPES[g.shape];
    let step = if shape == Shape::Interval {
        QUARTER
    } else {
        60
    };
    let t = at(g.slot * step);
    let v = g.value;
    let value = match shape {
        _ if v == -1 => Value::Absent,
        Shape::Gauge | Shape::Interval | Shape::Versioned => match v {
            -3 => Value::F64(-0.0),
            -2 => Value::F64(f64::NAN),
            _ => Value::F64(v as f64 / 8.0),
        },
        Shape::Counter => Value::F64(v.max(0) as f64),
        Shape::Bool => Value::Bool(v % 2 == 0),
        Shape::Named => Value::State(v.rem_euclid(3) as u16),
        Shape::Text => Value::Text(format!("note {v}")),
    };
    let quality = [
        Quality::Good,
        Quality::Estimated,
        Quality::Suspect,
        Quality::Bad,
    ][g.quality as usize];
    let r = Reading::new(ids[g.shape], t, value).with_quality(quality);
    if shape == Shape::Versioned {
        r.changed_at(g.version)
    } else {
        r
    }
}

/// A durable store on an in-memory file system with compaction on and a short seal interval.
pub fn open(env: &Env, create: bool) -> Store {
    let mut log = LogConfig::default();
    log.segment_size = 16 << 20;
    log.seal_interval = Duration::from_millis(20);
    let mut comp = CompactionConfig::default();
    comp.enabled = true;
    comp.run_bytes = 1;
    let config = StoreConfig::new("kvik-export-test/compacted", "UTC")
        .create_if_missing(create)
        .backend(Backend::Durable)
        .env(env.clone())
        .log(log)
        .compaction(comp);
    block_on(Store::open(config)).unwrap()
}

/// A test environment on a manual clock at [`start`].
pub fn env() -> (Env, ManualClock) {
    let clock = ManualClock::new(start());
    (Env::test(clock.clone()), clock)
}
