//! Reads through a held `Snapshot` across a release (the query design's QE-1a, I1's release case).

use super::executor::{compacted, later, present, releaser, step};
use super::*;
use crate::config::ReaderConfig;
use crate::durable::release_executor::Did;
use crate::error::QueryError;
use crate::read::{Snapshot, View};
use crate::store::Reader;
use crate::time::TimeRange;

const MINUTE_NS: i64 = 60 * 1_000_000_000;

fn everything_in_time() -> TimeRange {
    TimeRange {
        from: Timestamp(i64::MIN),
        to: Timestamp(i64::MAX),
    }
}

fn as_of(snap: &Snapshot, id: SeriesId, times: &[i64]) -> Vec<Vec<String>> {
    times
        .iter()
        .map(|t| {
            snap.facts(id, everything_in_time(), View::AsOfTime(Timestamp(*t)))
                .unwrap()
                .map(|f| format!("{:?}", f.unwrap()))
                .collect()
        })
        .collect()
}

fn reader(r: &Rig) -> Reader {
    Reader::open(ReaderConfig::new(&r.dir).env(r.config.env.clone())).unwrap()
}

fn release_all(r: &Rig) {
    let (mut a, mut rel, at) = (super::executor::appender(r), releaser(), later(r));
    for _ in 0..10_000 {
        match step(&mut rel, &mut a, r, &at, &BTreeSet::new()).unwrap() {
            Did::Nothing | Did::Held(_) => return,
            _ => {}
        }
    }
    panic!("the executor did not rest");
}

#[test]
fn a_snapshot_as_of_time_read_answers_the_same_before_and_after_a_release() {
    let start: i64 = "2026-01-05T12:00:00Z".parse::<Timestamp>().unwrap().0;
    let (r, id, descs, _) = compacted("snapshot-as-of-time-released");
    let times: Vec<i64> = (0..=40).map(|k| start + 10 * k * MINUTE_NS).collect();
    let typed = reader(&r);
    let before = as_of(&typed.snapshot().unwrap(), id, &times);
    let at_typed: Vec<Vec<String>> = times
        .iter()
        .map(|t| {
            typed
                .facts(id, everything_in_time(), View::AsOfTime(Timestamp(*t)))
                .unwrap()
                .map(|f| format!("{:?}", f.unwrap()))
                .collect()
        })
        .collect();
    assert_eq!(before, at_typed);
    assert!(before.iter().any(|f| !f.is_empty()));
    drop(typed);
    release_all(&r);
    assert!(!present(&r, &descs[0]) && !present(&r, &descs[1]));
    assert_eq!(as_of(&reader(&r).snapshot().unwrap(), id, &times), before);
}

/// The rows come from the compacted files, which the release leaves: the stream either reads every one of them or
/// ends with `CutExpired`, never a short answer (reader cuts 3.3).
#[test]
fn a_snapshot_stream_across_a_release_under_it_reads_every_row_or_ends_with_cut_expired() {
    let (r, id, descs, _) = compacted("snapshot-released-under");
    let held = reader(&r);
    let want: Vec<String> = held
        .facts(id, everything_in_time(), View::History)
        .unwrap()
        .map(|f| format!("{:?}", f.unwrap()))
        .collect();
    assert!(!want.is_empty());
    let snap = held.snapshot().unwrap();
    let stream = snap.facts(id, everything_in_time(), View::History).unwrap();
    // Stopped past its lease's hour: the lease no longer holds the unlink.
    let leases = r.dir.join(kvik_log::store::LEASES_DIR);
    for e in r.fs.read_dir(&leases).unwrap() {
        r.fs.remove_file(&leases.join(&e.name)).unwrap();
    }
    release_all(&r);
    assert!(!present(&r, &descs[0]));
    let got: Vec<_> = stream.collect();
    let rows: Vec<String> = got
        .iter()
        .filter_map(|f| f.as_ref().ok().map(|f| format!("{f:?}")))
        .collect();
    match got.last() {
        Some(Err(QueryError::CutExpired)) => assert!(want.starts_with(&rows)),
        _ => assert_eq!(rows, want, "{got:?}"),
    }
}
