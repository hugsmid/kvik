//! One-series reads of sealed segments through their series batches (`format.md` A.8a, Q-1150).

use std::time::{Duration, Instant};

use super::{all, collect, reader_with, sealed_segments, seals};
use crate::ValueType;
use crate::durable::read::cache::{LEAST_MEMORY, Sizes};
use crate::durable::read::latest::tests::Rig;
use crate::durable::reader::facts::facts;
use crate::durable::tests::block_on;
use crate::read::View;
use crate::series::{Kind, SeriesSpec};
use crate::time::Timestamp;
use crate::types::{Intent, Reading, SeriesId, Value};

mod released;

/// Four series whose facts fill at least two sealed segments, the first holding under half of each: a one-series
/// read of the first plans a job per segment.
fn listed_store(name: &str) -> (Rig, Vec<SeriesId>) {
    listed_in(Rig::with_log(name, seals(Duration::from_millis(20))))
}

/// Waits until `n` segments are sealed: a segment in use for the interval is sealed once the writer has its turn.
fn sealed_at_least(rig: &Rig, n: u64) {
    let end = Instant::now() + Duration::from_secs(60);
    while sealed_segments(rig) < n {
        assert!(Instant::now() < end, "fewer than {n} sealed segments");
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// [`listed_store`] in `rig`.
fn listed_in(mut rig: Rig) -> (Rig, Vec<SeriesId>) {
    let mut ids = vec![rig.ids[0], rig.ids[1]];
    for name in ["h/g/two", "h/g/three"] {
        let spec = SeriesSpec::new(
            name,
            Kind::Gauge {
                value: ValueType::F64,
            },
            "W",
        );
        let store = rig.store.as_ref().expect("an open store");
        let id = block_on(store.define_series(spec.clone())).unwrap();
        assert_eq!(block_on(rig.model.define_series(spec)).unwrap(), id);
        ids.push(id);
    }
    let now = rig.clock.wall().0;
    for k in 0..80i64 {
        let id = ids[k as usize % ids.len()];
        let t = Timestamp(now - 10_000 + k);
        rig.emit_readings(&[Reading::new(id, t, Value::F64(k as f64))], Intent::Normal);
        if k % 20 == 19 {
            sealed_at_least(&rig, k as u64 / 20 + 1);
        }
    }
    let marker = Timestamp(now - 5_000);
    rig.emit_readings(
        &[Reading::new(ids[0], marker, Value::F64(-1.0))],
        Intent::Normal,
    );
    std::thread::sleep(Duration::from_millis(30));
    rig.emit_readings(
        &[Reading::new(ids[1], marker, Value::F64(-1.0))],
        Intent::Normal,
    );
    assert!(sealed_segments(&rig) >= 2);
    (rig, ids)
}

#[test]
fn a_one_series_read_of_sealed_segments_reads_them_through_their_series_batches() {
    // Facts that compacted files hold are not read from the log.
    let (mut rig, ids) = listed_in(Rig::log_only("listed", seals(Duration::from_millis(20))));
    let a = ids[0];
    let reader = reader_with(&rig.env, &rig.dir, Sizes::of(LEAST_MEMORY));
    let got = collect(facts(reader.clone(), a, all(), View::History).unwrap()).unwrap();
    let want = reader
        .with(|i, _| i.facts(a, all(), View::History))
        .unwrap();
    assert_eq!(got, want);
    assert!(
        reader.listed() > 0,
        "no sealed segment read through its series batches"
    );
    rig.shut();
}
