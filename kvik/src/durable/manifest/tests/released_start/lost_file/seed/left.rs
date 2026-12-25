//! The latest `t` and the lateness reference of the series of a lost file, and what a reader meets beside a damaged file
//! that is not recorded lost (Q-13850, Q-13114).

use super::*;
use crate::durable::derived::lost::JUDGED;
use crate::durable::derived::lost::left::{LIMITED, LOOKED};
use crate::error::QueryError;
use crate::series::ValueType;

/// Far enough ahead of the rig's clock to be flagged `future`, in a week and so in a file of its own.
const AHEAD: i64 = 1_800_000_000 * 1_000_000_000;

/// The latest `t` and the lateness reference of `id` in the directory a reader would take.
fn times(r: &Rig, w: &Writer, id: SeriesId) -> (Option<i64>, Option<i64>) {
    let d = taken(r, &w.store_id).unwrap();
    let e = d.entries.iter().find(|e| e.series_id == id.0).unwrap();
    (e.latest_t, e.lateness_reference)
}

#[test]
fn latest_t_and_the_reference_of_a_series_of_a_lost_file_are_those_of_the_facts_left() {
    // Of the first five facts, those of the third week are in the lost file; the last four stay in the log.
    let cases = [
        (
            "log",
            [
                [(0, 2 * WEEK), (0, 1), (0, 2)],
                [(0, 3), (0, 2 * WEEK + 1), (0, 4)],
                [(0, 9), (0, 6), (0, 7)],
            ],
            (Some(9), Some(9)),
        ),
        (
            "file",
            [
                [(0, 2 * WEEK), (0, 11), (0, 12)],
                [(0, 13), (0, 2 * WEEK + 1), (0, 1)],
                [(0, 2), (0, 3), (0, 4)],
            ],
            (Some(13), Some(13)),
        ),
        (
            "file-ahead",
            [
                [(0, 2 * WEEK), (0, 11), (0, AHEAD)],
                [(0, 13), (0, 2 * WEEK + 1), (0, 1)],
                [(0, 2), (0, 3), (0, 4)],
            ],
            (Some(AHEAD), Some(13)),
        ),
        (
            "log-ahead",
            [
                [(0, 2 * WEEK), (0, 11), (0, 12)],
                [(0, 13), (0, 2 * WEEK + 1), (0, AHEAD)],
                [(0, 2), (0, 3), (0, 4)],
            ],
            (Some(AHEAD), Some(13)),
        ),
        ("none", NESTED, (None, None)),
    ];
    for (what, facts, left) in cases {
        let (r, w, ids, _) = files_of(&format!("left-{what}"), true, &[ONE, TWO], &facts);
        directory_written(&r, &w);
        let (latest, reference) = times(&r, &w, ids[0]);
        assert!(latest >= reference && reference == Some(2 * WEEK + 1));
        lose(&r, &w, &widest_first(&w)[0]);
        directory_written(&r, &w);
        assert_eq!(times(&r, &w, ids[0]), left, "{what}");
        w.shutdown().unwrap();
    }
}

#[test]
fn a_series_whose_other_file_cannot_be_read_keeps_its_bound_and_the_directory_is_written() {
    let (r, w, ids, _) = files_of("left-unread", true, &[ONE, TWO], &NESTED);
    directory_written(&r, &w);
    let files = widest_first(&w);
    damage(&r, &files[1]);
    let bounds = (Some(2 * WEEK + 1), Some(2 * WEEK + 1));
    lose(&r, &w, &files[0]);
    directory_written(&r, &w);
    assert_eq!(times(&r, &w, ids[0]), bounds);
    assert_eq!(candidate(&taken(&r, &w.store_id).unwrap(), ids[0]), None);
    // Recorded lost too, it stands in the way no more; its own index names no series, so every one is judged.
    w.record_file_lost(call(&files[1])).unwrap();
    directory_written(&r, &w);
    assert_eq!(times(&r, &w, ids[0]), (None, None));
    assert_eq!(times(&r, &w, ids[1]), (Some(4), Some(4)));
    w.shutdown().unwrap();
}

#[test]
fn a_span_of_more_facts_than_a_read_may_keep_is_searched_in_parts_and_a_search_cut_short_keeps_the_bound()
 {
    let (rounds, bytes) = LIMITED.get();
    let found = (Some(13), Some(13));
    let bound = (Some(2 * WEEK + 1), Some(2 * WEEK + 1));
    let in_a_file = [
        [(0, 2 * WEEK), (0, 11), (0, 12)],
        [(0, 13), (0, 2 * WEEK + 1), (0, 1)],
        [(0, 2), (0, 3), (0, 4)],
    ];
    // Room for two facts of the seven left.
    let two = 2 * std::mem::size_of::<kvik_log::reader::FoundFact>() as u64;
    for (what, limits, times_left) in [
        ("parts", (rounds, two), found),
        ("short", (3, bytes), bound),
    ] {
        let name = format!("left-limits-{what}");
        let (r, w, ids, _) = files_of(&name, true, &[ONE], &in_a_file);
        directory_written(&r, &w);
        LIMITED.set(limits);
        lose(&r, &w, &widest_first(&w)[0]);
        LIMITED.set((rounds, bytes));
        directory_written(&r, &w);
        assert_eq!(times(&r, &w, ids[0]), times_left, "{what}");
        w.shutdown().unwrap();
    }
}

/// The search ends at the newest fact left, above all the damaged file may hold.
#[test]
fn a_damaged_file_below_the_facts_left_keeps_no_bound() {
    let facts = [
        [(0, 2 * WEEK), (0, 1), (0, 2)],
        [(0, 3), (0, 2 * WEEK + 1), (0, 4)],
        [(0, WEEK + 9), (0, 6), (0, 7)],
    ];
    let (r, w, ids, _) = files_of("left-below", true, &[ONE], &facts);
    directory_written(&r, &w);
    let files = widest_first(&w);
    damage(&r, &files[1]);
    lose(&r, &w, &files[0]);
    directory_written(&r, &w);
    let left = Some(WEEK + 9);
    assert_eq!(times(&r, &w, ids[0]), (left, left));
    w.shutdown().unwrap();
}

/// Of a store of `more` further series, how many states a loss judges, how many series it looks for and in how many
/// rounds.
fn work(more: usize) -> (usize, usize, usize) {
    let (r, w, _, _) = files_of(&format!("left-work-{more}"), true, &[ONE, TWO], &NESTED);
    let further = |k: usize| {
        // The log on this clock commits again after a while only.
        r.clock.advance(Duration::from_secs(1));
        let spec = SeriesSpec::new(format!("c/d/n{k:03}"), Kind::Text, "");
        let id = w.define(&spec).unwrap();
        Reading::new(id, Timestamp(k as i64), Value::Text("MORE".into()))
    };
    let all: Vec<Reading> = (0..more).map(further).collect();
    if let Emitted::Queued(mut q) = w.emit(&all, Intent::Normal, true).unwrap() {
        until("the further facts on disk", || {
            r.clock.advance(Duration::from_millis(1));
            let mut cx = Context::from_waker(Waker::noop());
            q.poll(&mut cx).is_ready()
        });
    }
    directory_written(&r, &w);
    let count = || (JUDGED.get(), LOOKED.get());
    let before = count();
    lose(&r, &w, &widest_first(&w)[0]);
    let after = count();
    w.shutdown().unwrap();
    (
        after.0 - before.0,
        after.1.0 - before.1.0,
        after.1.1 - before.1.1,
    )
}

#[test]
fn the_work_of_a_recorded_loss_follows_the_series_of_the_file() {
    let (judged, looked, rounds) = work(0);
    // The rounds double from a quarter of an hour to all of time, for a series with nothing left.
    assert!((judged, looked) == (1, 1) && (1..40).contains(&rounds));
    assert_eq!(work(100), (judged, looked, rounds));
}

/// The error of a read of the live value of `id`.
fn error(r: &Arc<DurableReader>, id: SeriesId, now: i64) -> QueryError {
    let live = r.with_latest(|v| latest::live(r, v, id, now));
    live.unwrap_err()
}

#[test]
fn live_of_a_series_in_a_damaged_file_not_recorded_lost_names_the_file() {
    for header in [false, true] {
        let name = format!("left-damaged-{header}");
        let (r, w, ids, _) = files_of(&name, true, &[ONE, TWO], &NESTED);
        directory_written(&r, &w);
        let files = widest_first(&w);
        if header {
            damage(&r, &files[1]);
        } else {
            damage_rows(&r, &w, &files[1]);
        }
        lose(&r, &w, &files[0]);
        directory_written(&r, &w);
        let next = reader(&r);
        let now = r.clock.wall().0;
        let path = final_path(&r.dir, files[1].generation, files[1].file_id);
        let names = |e: &QueryError| matches!(e, QueryError::Corrupt { file } if *file == path);
        let e = error(&next, ids[1], now);
        assert!(names(&e), "{e:?}");
        assert!(next.seeded());
        // The first series has nothing left. A search for it passes the damaged file, whose index still says so or not.
        if header {
            let e = error(&next, ids[0], now);
            assert!(names(&e), "{e:?}");
        }
        w.shutdown().unwrap();
    }
}

/// Q-13848: an open reader's state counts on the lost file, so the loss sends it to its fact index, of the kept log, which
/// knows the series defined there and no other (Q-13289). It gives no older value: a series' facts follow its definition.
#[test]
fn a_reader_open_at_the_loss_refuses_the_series_defined_below_the_kept_log_and_answers_the_others()
{
    let (r, w, ids, _) = files_of("left-open", true, &[ONE, TWO], &NESTED);
    r.clock.advance(Duration::from_secs(1));
    let value = ValueType::F64;
    let kept = SeriesSpec::new("a/b/kept", Kind::Gauge { value }, "W");
    let kept = w.define(&kept).unwrap();
    r.clock.advance(Duration::from_secs(1));
    put(&w, kept, 21);
    directory_written(&r, &w);
    let now = r.clock.wall().0;
    let ids = [ids[0], ids[1], kept];
    let open = [reader(&r), w.reader().unwrap()];
    for o in &open {
        let all = ids.map(|id| live(o, id, now));
        assert_eq!(all, [Some(2 * WEEK + 1), Some(13), Some(21)]);
    }
    lose(&r, &w, &widest_first(&w)[0]);
    directory_written(&r, &w);
    let now = r.clock.wall().0;
    for o in open.iter().chain([&w.reader().unwrap()]) {
        for id in &ids[..2] {
            let e = error(o, *id, now);
            assert!(matches!(e, QueryError::UnknownSeries), "{e:?}");
        }
        assert_eq!(live(o, kept, now), Some(21));
    }
    assert_eq!(new_reader(&r, &ids).0, [None, Some(13), Some(21)]);
    w.shutdown().unwrap();
}
