//! Release of compacted log segments (§7 Release; X-2 to X-5 of chunk track design 6.3).

mod common;

use common::*;
use kvik_model::engine::{
    Config, ConsumerDecl, ConsumerId, FileClass, FileId, Held, ManifestOp, ManifestRecord, Model,
    Selection,
};
use kvik_model::recovery::LossCause;
use kvik_model::registry::SeriesOptions;
use kvik_model::types::Reading;
use kvik_model::types::{HOUR, Kind, Nanos, SECOND, SeriesId, ValueType};

fn model_with(cfg: Config) -> (Model, SeriesId) {
    let consumer = ConsumerDecl {
        id: ConsumerId(1),
        selection: Selection::All,
        capacity: 100,
    };
    let mut m = Model::new(cfg, vec![consumer], T0 + HOUR);
    let s = m
        .define_with(
            "plant/line-1/temperature",
            Kind::Gauge,
            ValueType::Number,
            "degC",
            10 * SECOND,
            SeriesOptions::expected(SECOND),
        )
        .unwrap();
    (m, s)
}

fn num(s: SeriesId, t: Nanos, v: f64) -> Reading {
    Reading::num(s, t, v)
}

const DAY: i64 = 24 * HOUR;

/// Three sealed segments of generation 0, each compacted, the clock synchronised.
fn store() -> Model {
    let (mut m, s) = model_with(Config::default());
    m.clock_synchronised = true;
    for k in 0..3 {
        for i in 0..3 {
            m.ingest(vec![num(s, T0 + k * 10 + i, 1.0)]).unwrap();
        }
        m.seal_active();
    }
    m.compact(None).unwrap();
    m
}

fn segments(m: &Model) -> Vec<FileId> {
    m.disk
        .listed_at(m.disk.latest_epoch())
        .into_iter()
        .filter(|f| m.disk.files[f].class == FileClass::Segment && m.disk.files[f].sealed)
        .collect()
}

#[test]
fn release_removes_all_but_the_highest_sealed_segment_and_keeps_every_fact() {
    let mut m = store();
    let before = durable(&m);
    let segs = segments(&m);
    assert!(segs.len() >= 2);
    m.advance(8 * DAY);
    let released = m.release();
    assert_eq!(released, segs[..segs.len() - 1].to_vec());
    assert_eq!(
        m.released_segments().into_iter().collect::<Vec<_>>(),
        released
    );
    assert_eq!(durable(&m), before);
    m.crash();
    m.restart();
    assert_eq!(durable(&m), before);
    assert!(m.disk.lost_ranges().is_empty());
}

#[test]
fn release_check_holds_inside_the_seven_day_hold() {
    let mut m = store();
    let f = segments(&m)[0];
    m.advance(7 * DAY - HOUR);
    assert_eq!(m.release_check(f), Err(Held::Hold));
    m.advance(2 * HOUR);
    assert_eq!(m.release_check(f), Ok(()));
}

#[test]
fn release_check_holds_on_an_unsynchronised_clock() {
    let mut m = store();
    let f = segments(&m)[0];
    m.advance(8 * DAY);
    m.clock_synchronised = false;
    assert_eq!(m.release_check(f), Err(Held::Unsynchronised));
}

#[test]
fn release_check_holds_until_the_grace_hour_after_a_start() {
    let mut m = store();
    let f = segments(&m)[0];
    m.advance(8 * DAY);
    m.crash();
    m.restart();
    m.clock_synchronised = true;
    assert_eq!(m.release_check(f), Err(Held::Grace));
    m.advance(HOUR);
    assert_eq!(m.release_check(f), Ok(()));
}

#[test]
fn release_check_holds_a_segment_above_a_local_one_and_the_highest_sealed() {
    let mut m = store();
    let segs = segments(&m);
    m.advance(8 * DAY);
    assert_eq!(m.release_check(segs[1]), Err(Held::Order));
    assert_eq!(m.release_check(*segs.last().unwrap()), Err(Held::Order));
}

#[test]
fn release_check_holds_a_segment_no_run_names() {
    let (mut m, s) = model_with(Config::default());
    m.clock_synchronised = true;
    for _ in 0..2 {
        m.ingest(vec![num(s, T0, 1.0)]).unwrap();
        m.seal_active();
    }
    m.advance(8 * DAY);
    assert_eq!(m.release_check(segments(&m)[0]), Err(Held::NotCompacted));
}

#[test]
fn release_check_holds_when_a_holder_is_damaged() {
    let mut m = store();
    let f = segments(&m)[0];
    m.advance(8 * DAY);
    let holder = m
        .disk
        .listed_at(m.disk.latest_epoch())
        .into_iter()
        .find(|h| m.disk.files[h].class != FileClass::Segment)
        .unwrap();
    m.disk.corrupt.insert(holder);
    assert_eq!(m.release_check(f), Err(Held::Uncovered));
}

#[test]
fn release_check_counts_the_hold_from_a_later_holder_publish() {
    let (mut m, s) = model_with(Config::default());
    m.clock_synchronised = true;
    for k in 0..2 {
        m.ingest(vec![num(s, T0 + k, 1.0)]).unwrap();
        m.seal_active();
    }
    m.advance(30 * DAY);
    m.compact(None).unwrap();
    let f = segments(&m)[0];
    assert_eq!(m.release_check(f), Err(Held::Hold));
    m.advance(7 * DAY);
    assert_eq!(m.release_check(f), Ok(()));
}

#[test]
fn release_check_holds_a_segment_a_lost_range_names() {
    let mut m = store();
    let f = segments(&m)[0];
    m.advance(8 * DAY);
    let p = m.disk.files[&f].entries().next().unwrap().position;
    let epoch = m.disk.latest_epoch() + 1;
    m.disk.manifest.push(ManifestRecord {
        epoch,
        at: m.wall,
        op: ManifestOp::LostRange {
            from: p,
            to: p,
            identity: p,
            cause: LossCause::Corruption,
            stamp: None,
        },
    });
    assert_eq!(m.release_check(f), Err(Held::Lost));
}

#[test]
fn a_live_lease_from_before_the_holders_publish_holds_the_release() {
    let (mut m, s) = model_with(Config::default());
    m.clock_synchronised = true;
    for k in 0..3 {
        m.ingest(vec![num(s, T0 + k, 1.0)]).unwrap();
        m.seal_active();
    }
    let mut r = m.lease_reader();
    m.compact(None).unwrap();
    let f = segments(&m)[0];
    let before = m.read(&r).unwrap();
    for _ in 0..(8 * 24 * 3) {
        m.advance(HOUR / 3);
        r = m.refresh_reader(&r, false);
    }
    assert_eq!(m.release_check(f), Err(Held::Lease));
    assert!(m.release().is_empty());
    assert_eq!(m.read(&r).unwrap(), before);
}

#[test]
fn a_damaged_lower_segment_on_disk_holds_every_segment_above_it() {
    let (mut m, s) = model_with(Config::default());
    m.clock_synchronised = true;
    for k in 0..4 {
        m.ingest(vec![num(s, T0 + k, 1.0)]).unwrap();
        m.seal_active();
    }
    m.compact(None).unwrap();
    let segs = segments(&m);
    m.disk.corrupt.insert(segs[0]);
    m.advance(8 * DAY);
    assert_eq!(m.release_check(segs[1]), Err(Held::Order));
    assert!(m.release().is_empty());
}

#[test]
fn a_stopped_engine_releases_nothing() {
    let mut m = store();
    let f = segments(&m)[0];
    m.advance(8 * DAY);
    m.crash();
    assert_eq!(m.release_check(f), Err(Held::Down));
    assert!(m.release().is_empty());
}

#[test]
fn a_republished_holder_restarts_the_hold_from_its_latest_publish() {
    let mut m = store();
    let f = segments(&m)[0];
    m.advance(8 * DAY);
    let republish = m
        .disk
        .manifest
        .iter()
        .find_map(|r| match &r.op {
            ManifestOp::Publish { added, .. }
                if !added.is_empty() && added.iter().all(|a| a.from.contains(&f)) =>
            {
                Some(r.op.clone())
            }
            _ => None,
        })
        .unwrap();
    let epoch = m.disk.latest_epoch() + 1;
    m.disk.manifest.push(ManifestRecord {
        epoch,
        at: m.wall,
        op: republish,
    });
    assert_eq!(m.release_check(f), Err(Held::Hold));
}
