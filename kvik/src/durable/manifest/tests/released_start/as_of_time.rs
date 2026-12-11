//! As-of-time reads over a released prefix (`spec.md` §2.3 As-of time; Q-8044).

use super::executor::{appender, compacted, drive, later, present, releaser};
use super::*;
use crate::config::ReaderConfig;
use crate::read::View;
use crate::store::Reader;
use crate::time::TimeRange;

const MINUTE_NS: i64 = 60 * 1_000_000_000;

/// The facts of `id` as of each of `times`, through a fresh reader.
fn as_of(r: &Rig, id: SeriesId, times: &[i64]) -> Vec<Vec<String>> {
    let reader = Reader::open(ReaderConfig::new(&r.dir).env(r.config.env.clone())).unwrap();
    let all = TimeRange {
        from: Timestamp(i64::MIN),
        to: Timestamp(i64::MAX),
    };
    times
        .iter()
        .map(|t| {
            reader
                .facts(id, all, View::AsOfTime(Timestamp(*t)))
                .unwrap()
                .map(|f| format!("{:?}", f.unwrap()))
                .collect()
        })
        .collect()
}

#[test]
fn as_of_time_reads_inside_a_released_prefix_keep_the_facts_committed_by_then() {
    let start: i64 = "2026-01-05T12:00:00Z".parse::<Timestamp>().unwrap().0;
    let (r, id, descs, _) = compacted("as-of-time-released");
    let times: Vec<i64> = (0..=40).map(|k| start + 10 * k * MINUTE_NS).collect();
    let before = as_of(&r, id, &times);
    let counts: Vec<usize> = before.iter().map(Vec::len).collect();
    assert!(
        counts.iter().any(|n| *n > 0) && counts[0] < counts[40],
        "{counts:?}"
    );
    let mut a = appender(&r);
    drive(&mut releaser(), &mut a, &r, &later(&r));
    assert!(!present(&r, &descs[0]) && !present(&r, &descs[1]));
    drop(a);
    assert_eq!(as_of(&r, id, &times), before);
}
