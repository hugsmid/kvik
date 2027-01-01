//! `live` and `latest_t` after a start that follows a recorded loss, over the released facts of the other files
//! (Q-13299).

use super::super::lost_file::call;
use super::super::replay::await_series_directory;
use super::*;
use crate::SeriesKey;
use crate::durable::read::chunks::{Chunks, LiveFile};

const WEEK: i64 = 7 * DAY;

fn of_week(k: i64) -> Option<(i64, Value)> {
    note(k * WEEK, &format!("WEEK-{k}"))
}

/// Weeks 0, 2 and 4 hold the only fact of a series each, all released, one compacted file a week; the file of week 2 is
/// damaged and recorded lost, which leaves no series directory of before it.
fn one_of_three_lost(name: &str) -> (Rig, Arc<Writer>, SeriesId, Vec<SeriesId>) {
    let (r, w, main) = sealed_store(name, 0);
    let specs: Vec<_> = (0..3)
        .map(|k| SeriesSpec::new(format!("q/s/{k}"), Kind::Text, ""))
        .collect();
    let (w, ids) = define_many(&r, w, &specs);
    ticking(&r, || {
        for (id, k) in ids.iter().zip([0, 2, 4]) {
            emit(&w, *id, k * WEEK, &format!("WEEK-{k}"));
        }
    });
    for k in 0..3 {
        seal_one(&r, &w, main, k);
    }
    release(&r, &w, main);
    let of = Chunks::try_read(&r.fs, &r.dir, &w.store_id, u64::MAX).unwrap();
    let of_week = |f: &&LiveFile| {
        let l = &f.layout;
        (l.period_start..l.period_start + l.period_len).contains(&(2 * WEEK))
    };
    let file = of.files().iter().find(of_week).unwrap();
    let mut live = live_compacted(&w).into_iter();
    let file = live.find(|d| d.file_id == file.file_id).unwrap();
    damage(&r, &file);
    assert!(w.record_file_lost(call(&file)).unwrap().report.recorded);
    (r, w, main, ids)
}

#[test]
fn a_start_after_a_recorded_loss_has_the_newest_released_facts_of_the_other_files() {
    let (r, w, main, ids) = one_of_three_lost("live-after-loss");
    let check = |w: &Arc<Writer>, what: &str| {
        let new = open_reader(&r);
        for _ in 0..2 {
            for (of, got) in [("own", own(w, &ids)), ("new", answers(&new, &ids))] {
                let got: Vec<_> = got.iter().map(value).collect();
                assert_eq!(got, [of_week(0), None, of_week(4)], "{what}, {of}");
            }
        }
        for (k, want) in [Some(0), None, Some(4 * WEEK)].into_iter().enumerate() {
            let key = format!("q/s/{k}");
            let info = new.series(SeriesKey::Id(ids[k])).unwrap();
            assert_eq!(info.latest_t.map(|t| t.0), want, "{what}, {key}");
            // While it runs, the writer's held state still counts the fact lost.
            if what != "running" {
                let own = w.series(&SeriesKey::Id(ids[k])).unwrap();
                assert_eq!(own.latest_t.map(|t| t.0), want, "{what}, own, {key}");
            }
        }
    };
    check(&w, "running");
    w.shutdown().unwrap();
    drop(w);
    let w = Writer::open(&r.config).unwrap();
    assert!(!w.stats().ingest.start_seeded, "no directory of before");
    check(&w, "the next start");

    // The directory that start writes carries the same to the one after it.
    ticking(&r, || emit(&w, main, 1_001, "RUN"));
    let durable = w.log().as_ref().unwrap().stats().durable;
    await_series_directory(&r, &w, durable);
    let w = restart(&r, w, true);
    check(&w, "the start on that directory");
    w.shutdown().unwrap();
}

/// Q-13599.
#[test]
fn a_new_reader_gives_an_alias_once_where_the_log_still_holds_its_compacted_segment() {
    let (r, w, main) = sealed_store("alias-once", 1);
    w.alias(main, "q/r/other").unwrap();
    seal_one(&r, &w, main, 1);
    seal_one(&r, &w, main, 2);
    let first = compact_and_release(&r, &w, 2, false).remove(0);
    let residence = Residence {
        segments: vec![first.clone()],
        residence: RELEASED_NO_COPY,
    };
    let appended = slot(&w).wait().unwrap().append(residence.to_body(), 13);
    appended.unwrap();
    unlink(&r, &[first]);
    assert_eq!(sealed_names(&r).len(), 2);
    void_while_it_runs(&r);
    let new = open_reader(&r);
    let names = new.series(SeriesKey::Id(main)).unwrap().names;
    assert!(!durable(&new).seeded(), "no directory");
    let mut once = names.clone();
    once.dedup();
    assert_eq!(names, once);
    assert_eq!(names.last().map(String::as_str), Some("q/r/other"));
    w.shutdown().unwrap();
}
