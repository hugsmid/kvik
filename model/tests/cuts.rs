//! The model's lease rule (Q-4511) over interleaved cuts, renewals and publishes.

use kvik_model::engine::{Config, Cut, Model};
use kvik_model::registry::SeriesOptions;
use kvik_model::types::{HOUR, Kind, MINUTE, Reading, SECOND, SeriesId, ValueType};
use proptest::prelude::*;

const T0: i64 = 1_767_225_600_000_000_000;

fn model() -> (Model, SeriesId) {
    let mut m = Model::new(Config::default(), vec![], T0 + HOUR);
    let s = m
        .define_with(
            "vehicle/7/speed",
            Kind::Gauge,
            ValueType::Number,
            "km/h",
            10 * SECOND,
            SeriesOptions::expected(SECOND),
        )
        .unwrap();
    (m, s)
}

fn latest(m: &Model) -> u64 {
    m.disk.manifest.last().map_or(0, |x| x.epoch)
}

#[derive(Clone, Debug)]
enum Op {
    Take,
    End(usize),
    Renew,
    Publish,
    Advance(i64),
}

fn ops() -> impl Strategy<Value = Vec<Op>> {
    prop::collection::vec(
        prop_oneof![
            Just(Op::Take),
            (0..8usize).prop_map(Op::End),
            Just(Op::Renew),
            Just(Op::Publish),
            (0..40i64).prop_map(Op::Advance),
        ],
        1..30,
    )
}

#[test]
fn a_renewal_with_no_older_live_cut_names_the_latest_epoch() {
    let (mut m, s) = model();
    let reader = m.lease_reader();
    let c = m.take_cut(&reader).unwrap();
    m.ingest(vec![Reading::num(s, T0, 1.0)]).unwrap();
    m.seal_active();
    m.compact(None).unwrap();
    assert!(latest(&m) > c.epoch);
    assert_eq!(m.renew_lease(&reader).epoch, c.epoch, "held by the cut");
    m.end_cut(&c);
    assert_eq!(m.renew_lease(&reader).epoch, latest(&m));
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(
        std::env::var("PROPTEST_CASES").ok().and_then(|s| s.parse().ok()).unwrap_or(256)
    ))]

    /// At every renewal the lease is at or below every live cut, and a renewal with no older live cut names the latest epoch.
    #[test]
    fn a_renewed_lease_never_names_an_epoch_above_a_live_cut(ops in ops()) {
        let (mut m, s) = model();
        let reader = m.lease_reader();
        let mut held: Vec<Cut> = Vec::new();
        let mut t = 0;
        for op in ops {
            match op {
                Op::Take => held.extend(m.take_cut(&reader)),
                Op::End(i) if !held.is_empty() => {
                    let c = held.remove(i % held.len());
                    m.end_cut(&c);
                }
                Op::End(_) => {}
                Op::Publish => {
                    t += 1;
                    m.ingest(vec![Reading::num(s, T0 + t * SECOND, 1.0)]).unwrap();
                    m.seal_active();
                    m.compact(None).unwrap();
                }
                Op::Advance(n) => m.advance(n * MINUTE),
                Op::Renew => {
                    let lease = m.renew_lease(&reader).epoch;
                    let live: Vec<u64> =
                        held.iter().filter(|c| m.cut_live(c.id)).map(|c| c.epoch).collect();
                    prop_assert!(live.iter().all(|&e| lease <= e), "{lease} {live:?}");
                    let want = live.iter().copied().min().unwrap_or(latest(&m)).min(latest(&m));
                    prop_assert_eq!(lease, want);
                }
            }
        }
    }
}
