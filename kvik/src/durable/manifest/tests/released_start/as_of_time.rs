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
    let want: Vec<usize> = [(1, 7), (3, 6), (5, 6), (6, 22)]
        .iter()
        .flat_map(|&(n, k)| std::iter::repeat_n(n, k))
        .collect();
    assert_eq!(counts, want);
    let mut a = appender(&r);
    drive(&mut releaser(), &mut a, &r, &later(&r));
    assert!(!present(&r, &descs[0]) && !present(&r, &descs[1]));
    drop(a);
    assert_eq!(as_of(&r, id, &times), before);
}

/// Removes every compacted file of the store.
fn remove_compacted(r: &Rig) {
    let data = r.dir.join(crate::durable::compact::run::DATA_DIR);
    for e in r.fs.read_dir(&data).unwrap() {
        if e.name.ends_with(".kvc") {
            r.fs.remove_file(&data.join(&e.name)).unwrap();
        }
    }
}

#[test]
fn an_as_of_time_inside_a_released_prefix_whose_compacted_file_is_gone_is_not_available() {
    let start: i64 = "2026-01-05T12:00:00Z".parse::<Timestamp>().unwrap().0;
    let (r, id, _, _) = compacted("as-of-time-file-gone");
    let mut a = appender(&r);
    drive(&mut releaser(), &mut a, &r, &later(&r));
    drop(a);
    remove_compacted(&r);
    let reader = Reader::open(ReaderConfig::new(&r.dir).env(r.config.env.clone())).unwrap();
    let all = TimeRange {
        from: Timestamp(i64::MIN),
        to: Timestamp(i64::MAX),
    };
    let got = reader
        .facts(id, all, View::AsOfTime(Timestamp(start + 30 * MINUTE_NS)))
        .map(|s| s.count());
    assert!(
        matches!(got, Err(crate::error::QueryError::NotAvailable { .. })),
        "{got:?}"
    );
}

#[test]
fn an_as_of_time_at_a_released_batch_of_two_readings_keeps_both() {
    super::super::super::super::LOG_ON_ENV_CLOCK.set(true);
    listing::LISTS.set(false);
    let r = rig("as-of-time-two-readings", true);
    let w = Writer::open(&r.config).unwrap();
    let id = define(&w);
    let start = r.clock.wall().0;
    let two = [0, 1].map(|t| Reading::new(id, Timestamp(t), Value::Text(format!("TWO-{t}"))));
    wait(w.emit(&two, Intent::Normal, true).unwrap());
    for k in 1..3 {
        r.clock.advance(SEAL + Duration::from_secs(1));
        emit(&w, id, 10 * k, &format!("SEG-{k}"));
        until("a segment sealed", || {
            r.clock.advance(Duration::from_millis(100));
            w.log().as_ref().unwrap().stats().sealed_segments >= k as u64
        });
    }
    let descs = compact_and_release(&r, &w, 1, false);
    w.shutdown().unwrap();
    drop(w);
    let at = [start + MINUTE_NS];
    let before = as_of(&r, id, &at);
    assert_eq!(before[0].len(), 2, "{before:?}");
    let mut a = appender(&r);
    drive(&mut releaser(), &mut a, &r, &later(&r));
    drop(a);
    assert!(!present(&r, &descs[0]), "{descs:?}");
    assert_eq!(as_of(&r, id, &at), before);
}

#[test]
fn an_as_of_time_read_is_heavy_and_counts_the_compacted_files_it_reads_below_the_kept_log() {
    let start: i64 = "2026-01-05T12:00:00Z".parse::<Timestamp>().unwrap().0;
    let (r, id, descs, _) = compacted("as-of-time-counted");
    let mut a = appender(&r);
    drive(&mut releaser(), &mut a, &r, &later(&r));
    assert!(!present(&r, &descs[0]));
    drop(a);
    let reader = Reader::open(ReaderConfig::new(&r.dir).env(r.config.env.clone())).unwrap();
    let t = Timestamp(start + 30 * MINUTE_NS);
    reader.at(id, t, View::AsOfTime(t)).unwrap();
    let below = reader.last_query_stats().unwrap();
    assert!(below.as_of_files > 0, "{below:?}");
    reader.at(id, t, View::Current).unwrap();
    assert_eq!(
        reader.last_query_stats(),
        Some(below),
        "a light read was counted"
    );
    let all = TimeRange {
        from: Timestamp(i64::MIN),
        to: Timestamp(i64::MAX),
    };
    let _ = reader
        .facts(id, all, View::AsOfTime(Timestamp(i64::MAX)))
        .unwrap()
        .count();
    assert_eq!(reader.last_query_stats().unwrap().as_of_files, 0);
}
