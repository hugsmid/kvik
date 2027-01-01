//! The search for the times of the facts left, given what a store looks like for a moment only (Q-13850): a log or a
//! listing behind the fold.

use super::*;
use crate::durable::derived::lost::LostSeries;
use crate::durable::derived::lost::left::Left;
use crate::durable::read::chunks::Chunks;
use kvik_files::record::Body;

/// Series one has 13 in a file, or in a segment to be one, and older facts in the log.
const IN_A_FILE: [[(usize, i64); 3]; 3] = [
    [(0, 2 * WEEK), (0, 11), (0, 12)],
    [(0, 13), (0, 2 * WEEK + 1), (0, 1)],
    [(0, 2), (0, 3), (0, 4)],
];

fn listed(w: &Writer) -> Chunks {
    let s = slot(w);
    let d = s.wait().unwrap();
    let c = d.appender().catalogue();
    Chunks::of(c, c.last_epoch()).unwrap()
}

/// The latest `t` of `id` once the fold is judged without `f` and the store of `on` as `chunks` lists it is searched.
fn latest_left(w: &Writer, on: &Rig, id: SeriesId, f: &FileDescription, chunks: Chunks) -> i64 {
    let Body::LostRange(record) = ({
        let s = slot(w);
        let d = s.wait().unwrap();
        let [_, w2] = w1_w2(d.appender().catalogue(), f);
        w2
    }) else {
        panic!("a loss");
    };
    let fold = &w.made.fold;
    let mut judged = fold
        .hold()
        .judge(&LostSeries::These([id.0].into()), &record);
    judged.times_left(&Left {
        env: &on.config.env,
        dir: &on.dir,
        store_id: w.store_id,
        latch: &w.latch,
        chunks,
        names: [(id.0, ONE.to_string())].into(),
    });
    drop(judged);
    let wall = on.clock.wall().0;
    let all = fold.entries(synced_at(w), wall).unwrap();
    let e = all.entries.iter().find(|e| e.series_id == id.0);
    e.unwrap().latest_t.unwrap()
}

fn synced_at(w: &Writer) -> kvik_log::writer::Position {
    w.log().as_ref().unwrap().sync_mark().unwrap()
}

/// The facts of the released segments are in files the listing does not have.
#[test]
fn a_listing_from_before_the_log_was_released_keeps_the_bound() {
    let (r, w, ids) = sealed_of("unread-released", &[ONE], &IN_A_FILE);
    let before = listed(&w);
    let segments = compact_and_release(&r, &w, 2, true);
    unlink(&r, &segments);
    directory_written(&r, &w);
    let f = &widest_first(&w)[0];
    let now = listed(&w);
    // Of the same epoch, but with no compacted prefix.
    let without = Chunks::origin(now.epoch());
    // From between the release of the first segment and that of the second, which held 13.
    let ((g, _), (_, end)) = segments[0].range.unwrap();
    let between = Chunks::of_ranges(&[(g, end)], &[], &[]);
    let bound = 2 * WEEK + 1;
    for (what, chunks) in [
        ("before", before),
        ("without", without),
        ("between", between),
    ] {
        assert_eq!(latest_left(&w, &r, ids[0], f, chunks), bound, "{what}");
    }
    // The file is not recorded lost, so the listing of now still has it.
    let left: Vec<_> = now
        .files()
        .iter()
        .filter(|l| l.file_id != f.file_id)
        .cloned()
        .collect();
    let left = now.with_files(left);
    assert_eq!(latest_left(&w, &r, ids[0], f, left), 13);
    w.shutdown().unwrap();
}

/// The last fact is above the mark of the log searched.
#[test]
fn a_log_whose_mark_is_behind_the_fold_keeps_the_bound() {
    let (r, w, ids, _) = files_of("unread-mark", true, &[ONE], &IN_A_FILE);
    directory_written(&r, &w);
    let behind = on(&r, r.fs.snapshot());
    r.clock.advance(Duration::from_secs(1));
    put(&w, ids[0], 20);
    directory_written(&r, &w);
    let f = &widest_first(&w)[0];
    let now = listed(&w);
    let left = now.files().iter().filter(|l| l.file_id != f.file_id);
    let left = now.with_files(left.cloned().collect());
    assert_eq!(
        latest_left(&w, &behind, ids[0], f, left.clone()),
        2 * WEEK + 1
    );
    assert_eq!(latest_left(&w, &r, ids[0], f, left), 20);
    w.shutdown().unwrap();
}

/// The names of a file's layout are those of its first and its last series: held by the file, both of them, so one that
/// cannot be read keeps their bound.
#[test]
fn a_file_that_cannot_be_read_keeps_the_bound_of_the_series_at_either_end_of_its_names() {
    let bound = 2 * WEEK + 1;
    for (k, names, latest) in [
        (0, (ONE, "a/b/z"), bound),
        (1, ("a/b/a", ONE), bound),
        (2, ("a/b/p", "a/b/z"), 4),
        (3, ("a/b/a", "a/b/b"), 4),
    ] {
        let (r, w, ids) = sealed_of(&format!("unread-names-{k}"), &[ONE], &IN_A_FILE);
        let segments = compact_and_release_with(&r, &w, 2, true, |l| {
            l.name_range = Some((names.0.into(), names.1.into()));
        });
        unlink(&r, &segments);
        directory_written(&r, &w);
        let files = widest_first(&w);
        damage(&r, &files[1]);
        lose(&r, &w, &files[0]);
        directory_written(&r, &w);
        let d = taken(&r, &w.store_id).unwrap();
        let e = d.entries.iter().find(|e| e.series_id == ids[0].0).unwrap();
        assert_eq!(e.latest_t, Some(latest), "{names:?}");
        w.shutdown().unwrap();
    }
}

/// A file whose period starts at the bound holds the fact there.
#[test]
fn a_last_fact_at_the_start_of_its_files_period_is_found() {
    let facts = [
        [(0, 2 * WEEK), (0, 11), (0, 12)],
        [(0, 13), (0, 14), (0, 1)],
        [(0, 2), (0, 3), (0, 4)],
    ];
    let (r, w, ids) = sealed_of("unread-start", &[ONE], &facts);
    let segments = compact_and_release(&r, &w, 2, true);
    unlink(&r, &segments);
    directory_written(&r, &w);
    let now = listed(&w);
    let starts = |id| {
        let mut files = now.files().iter();
        files.find(|l| l.file_id == id).unwrap().layout.period_start
    };
    let files = widest_first(&w);
    assert!(files.iter().any(|f| starts(f.file_id) == 2 * WEEK));
    let f = files.iter().find(|f| starts(f.file_id) == 0).unwrap();
    let left = now.files().iter().filter(|l| l.file_id != f.file_id);
    let left = now.with_files(left.cloned().collect());
    assert_eq!(latest_left(&w, &r, ids[0], f, left), 2 * WEEK);
    w.shutdown().unwrap();
}
