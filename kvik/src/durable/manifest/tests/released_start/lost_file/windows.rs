//! Windows from the summary tree over compacted files recorded lost, or serving a recorded loss (`spec.md` §5.6,
//! Q-13286).

use super::super::copy_repair::{Answer, Fake, n_path, step, swap};
use super::super::executor_loss::{log_loss, log_loss_over};
use super::*;
use crate::QueryError;
use crate::SeriesKey;
use crate::durable::read::latest;
use crate::durable::reader::DurableReader;
use crate::durable::repair_copy::{COPY_WAIT, CopyStep};
use crate::durable::tree::job::HAND_STEPPED_AT_OPEN;
use crate::durable::tree::job::latest_t;
use crate::durable::windows::{nodes::NODES_USED, window_of};
use crate::read::{Aggregate, Window};
use crate::series::ValueType;
use crate::time::TimeRange;
use kvik_files::catalogue::Tier;
use kvik_files::tier::{CopyVerified, DeepCopy};
use kvik_tree::root::Root;
use std::sync::atomic::Ordering;

type Counts = Result<Vec<u64>, String>;

const WEEK: i64 = 7 * 86_400 * 1_000_000_000;

fn open(r: &Rig) -> Arc<Writer> {
    HAND_STEPPED_AT_OPEN.set(true);
    let w = Writer::open(&r.config);
    HAND_STEPPED_AT_OPEN.set(false);
    w.unwrap()
}

/// A compacted run whose facts lie two weeks apart, the positions of one file inside the range of the other's, under
/// a tree only the test steps; its segments, released and unlinked or kept.
fn two_files(name: &str, released: bool) -> (Rig, Arc<Writer>, SeriesId, Vec<FileDescription>) {
    crate::durable::LOG_ON_ENV_CLOCK.set(true);
    listing::LISTS.set(false);
    let r = rig(name, true);
    let w = open(&r);
    let spec = SeriesSpec::new(
        "a/b/c",
        Kind::Gauge {
            value: ValueType::F64,
        },
        "W",
    )
    .expected_interval(Duration::from_secs(5));
    let id = w.define(&spec).unwrap();
    let put = |t: i64| put(&w, id, t);
    for (k, ts) in [[2 * WEEK, 1, 2], [3, 2 * WEEK + 1, 4]]
        .into_iter()
        .enumerate()
    {
        put(ts[0]);
        put(ts[1]);
        r.clock.advance(SEAL + Duration::from_secs(1));
        put(ts[2]);
        until("a segment sealed", || {
            r.clock.advance(Duration::from_millis(100));
            w.log().as_ref().unwrap().stats().sealed_segments > k as u64
        });
    }
    let segments = compact_and_release(&r, &w, 2, released);
    if released {
        // The delivery thread's lease would keep them until it has read them.
        w.log().as_ref().unwrap().sync_mark().unwrap();
        w.hub.as_ref().unwrap().run(|d, c| d.pump(c));
        unlink(&r, &segments);
    }
    (r, w, id, segments)
}

/// Damages the first batch of facts of log segment `d`; gives its loss as a start records it. One recorded over a
/// batch that reads whole is no loss to the tree (Q-13773).
fn damage_segment(r: &Rig, d: &FileDescription) -> LostRange {
    use crate::durable::tree::loss_tests::found::{damage_at, fact_batches};
    let batches = fact_batches(&r.fs, &r.dir);
    let b = batches.iter().find(|b| b.file_id == d.file_id).unwrap();
    damage_at(&r.fs, &r.dir, b);
    let first = (b.first.generation, b.first.sequence);
    LostRange {
        identity: first,
        first,
        last: (b.last.generation, b.last.sequence),
        ..log_loss(d)
    }
}

fn put(w: &Arc<Writer>, id: SeriesId, t: i64) {
    let x = Reading::new(id, Timestamp(t), Value::F64(1.0));
    wait(w.emit(&[x], Intent::Normal, true).unwrap());
}

fn width(f: &FileDescription) -> u64 {
    f.range.map_or(0, |(a, b)| b.1 - a.1)
}

fn reader(r: &Rig) -> Arc<DurableReader> {
    Arc::new(DurableReader::open(&r.dir, &r.config.env, SEAL, SEAL).unwrap())
}

/// The counts of each week from `r` as it stands, then with the tree out of its way; and the nodes the first used.
fn counts(r: &Arc<DurableReader>, id: SeriesId) -> (Counts, Counts, u64) {
    let all = || {
        (0..3)
            .map(|k| {
                let week = TimeRange::new(Timestamp(k * WEEK), Timestamp((k + 1) * WEEK));
                window_of(r, &[id], &Window::Absolute(week), &Aggregate::Count)
                    .map(|v| v[0].count)
                    .map_err(|e| e.to_string())
            })
            .collect()
    };
    let before = NODES_USED.get();
    let got = all();
    let used = NODES_USED.get() - before;
    r.no_tree.store(true, Ordering::Relaxed);
    let want = all();
    r.no_tree.store(false, Ordering::Relaxed);
    (got, want, used)
}

fn root(r: &Rig) -> Root {
    kvik_tree::read::newest_root(&r.fs, &r.dir, |_| true).expect("a root")
}

/// Settles the tree, whose root then leaves out every loss the manifest records and gives a new reader the counts.
fn settled(r: &Rig, w: &Writer, id: SeriesId) -> Vec<u64> {
    w.reader().unwrap();
    w.settle_store().unwrap();
    let lost = lost_count(r, &w.store_id);
    assert_eq!(root(r).lost as usize, lost);
    let (got, want, used) = counts(&reader(r), id);
    let got = got.unwrap();
    assert_eq!(got, want.unwrap(), "with {lost} losses");
    assert!(used > 0, "the tree serves with {lost} losses");
    got
}

/// Records the live file of the widest range lost: the next counts of every reader are the facts', fewer than
/// `before`, while the root on disk is still the one from before the loss. Gives them and the file's range.
fn lose_one(
    r: &Rig,
    w: &Writer,
    id: SeriesId,
    before: &[u64],
) -> (Vec<u64>, (RecordPosition, RecordPosition)) {
    let old = root(r);
    let own = w.reader().unwrap();
    let (held, _, used) = counts(&own, id);
    assert!(used > 0 && held.unwrap() == before);
    let f = live_compacted(w).into_iter().max_by_key(width).unwrap();
    damage(r, &f);
    // Inside a range a start recorded, the call finds no report of its own to return (Q-13290).
    let _ = w.record_file_lost(call(&f));
    assert_eq!(lost_and_retired(w, &f), (true, true));
    let (got, want, _) = counts(&own, id);
    // Q-13289: a running reader then knows no series of a released prefix.
    let refused = Err(QueryError::UnknownSeries.to_string());
    assert_eq!(
        (&got, &want),
        (&refused, &refused),
        "the reader that held the root"
    );
    let (got, want, _) = counts(&reader(r), id);
    let want = want.unwrap();
    assert_ne!(want, before, "the file's facts are gone");
    assert_eq!(got.unwrap(), want, "a new reader");
    assert_eq!(root(r), old, "no checkpoint ran");
    (want, f.range.unwrap())
}

#[test]
fn a_window_after_a_recorded_file_loss_equals_the_fact_path_before_any_checkpoint() {
    let (r, w, id, _) = two_files("lost-window", true);
    let before = settled(&r, &w, id);
    lose_one(&r, &w, id, &before);
    w.shutdown().unwrap();
}

#[test]
fn a_second_lost_file_over_the_same_positions_makes_the_tree_stale_again() {
    let (r, w, id, _) = two_files("lost-window-twice", true);
    let whole = settled(&r, &w, id);
    let (one, outer) = lose_one(&r, &w, id, &whole);
    let floor = root(&r).floor;
    w.shutdown().unwrap();
    drop(w);
    let w = open(&r);
    let rebuilt = settled(&r, &w, id);
    assert_eq!(rebuilt, one);
    let again = root(&r).floor;
    assert!(again > floor, "the start discarded the tree");
    let (two, inner) = lose_one(&r, &w, id, &rebuilt);
    assert!(
        outer.0 < inner.0 && inner.1 < outer.1,
        "the second inside the first: {outer:?}, {inner:?}"
    );
    w.shutdown().unwrap();
    drop(w);
    let w = open(&r);
    let rebuilt = settled(&r, &w, id);
    assert_eq!(rebuilt, two);
    assert!(root(&r).floor > again, "and again");
    w.shutdown().unwrap();
}

/// Q-10445: the log's range is recorded lost while live compacted files serve its facts. The record is written by
/// hand, as a start leaves damage in a sealed segment unrecorded (Q-1002).
#[test]
fn a_loss_a_compacted_copy_serves_discards_the_tree_once_and_loses_no_answer() {
    let (r, w, id, segments) = two_files("lost-window-served", false);
    let whole = settled(&r, &w, id);
    w.shutdown().unwrap();
    drop(w);
    let old = root(&r);
    let loss = Body::LostRange(damage_segment(&r, &segments[0]));
    appender(&r).append(loss, 13).unwrap();
    let w = open(&r);
    for r in [w.reader().unwrap(), reader(&r)] {
        let (got, want, _) = counts(&r, id);
        assert_eq!(got.as_ref(), Ok(&whole), "before the job's first step");
        assert_eq!(want.as_ref(), Ok(&whole));
    }
    assert_eq!(root(&r), old);
    let rebuilt = settled(&r, &w, id);
    assert_eq!(rebuilt, whole);
    let floor = root(&r).floor;
    assert!(floor > old.floor, "discarded");
    w.shutdown().unwrap();
    drop(w);
    let w = open(&r);
    let again = settled(&r, &w, id);
    assert_eq!(again, whole);
    assert_eq!(root(&r).floor, floor, "once");
    w.shutdown().unwrap();
}

#[test]
fn a_checkpoint_that_meets_a_loss_recorded_while_the_store_runs_discards_the_tree() {
    let (r, w, id, segments) = two_files("lost-window-running", false);
    let whole = settled(&r, &w, id);
    let old = root(&r);
    let loss = Body::LostRange(damage_segment(&r, &segments[0]));
    slot(&w).wait().unwrap().append(loss, 13).unwrap();
    put(&w, id, WEEK);
    let rebuilt = settled(&r, &w, id);
    assert_eq!(rebuilt, [whole[0], whole[1] + 1, whole[2]]);
    let now = root(&r);
    assert_eq!((old.lost, now.lost), (0, 1));
    assert!(now.floor > old.floor, "discarded");
    w.shutdown().unwrap();
}

/// The `DataLost` reasons the status file and `Store::health` give (`format.md` A.18).
fn lost_reasons(w: &Writer) -> [usize; 2] {
    [w.sources.kept().unwrap(), w.sources.now()].map(|all| {
        let lost = |r: &&crate::health::Reason| matches!(r, crate::health::Reason::DataLost(_));
        all.iter().filter(lost).count()
    })
}

/// The record of a loss stays once the file is back from its copy, so the root's count and the manifest's agree before
/// and after the loss is closed as restored (Q-13286; a tree built between the two is Q-12881).
#[test]
fn a_lost_file_back_from_its_copy_leaves_one_count_and_a_tree_with_its_rows() {
    let (r, w, id, _) = two_files("lost-window-back", true);
    let whole = settled(&r, &w, id);
    let old = root(&r);
    let f = live_compacted(&w).into_iter().max_by_key(width).unwrap();
    let plain = r.fs.read(&n_path(&r, &f)).unwrap();
    let copy = CopyVerified {
        file: f.clone(),
        tier: Tier::Deep,
        copy: DeepCopy {
            restatement: 0,
            size: plain.len() as u64 + 40,
            sha256: [7; 32],
        },
    };
    let found = Quarantine {
        file: f.clone(),
        reason: Reason::DamagedOnHot,
        copy_tried: CopyTried::None,
    };
    for (body, at) in [(copy.to_body(), 11), (found.to_body(), 12)] {
        slot(&w).wait().unwrap().append(body, at).unwrap();
    }
    damage(&r, &f);
    let source = Fake::new(plain);
    source.set(Answer::Unreachable);
    w.set_copy_source(source.clone(), COPY_WAIT);
    assert!(matches!(step(&w), CopyStep::Waiting { .. }));
    r.clock.advance(COPY_WAIT);
    assert!(w.record_file_lost(call(&f)).unwrap().report.recorded);
    assert_eq!(lost_reasons(&w), [1, 1]);
    let (got, want, _) = counts(&reader(&r), id);
    assert_ne!(want.as_ref(), Ok(&whole), "the file's facts are gone");
    assert_eq!(got, want);

    source.set(Answer::Copy);
    assert!(matches!(swap(&w), CopyStep::Swapped { .. }));
    assert_eq!(lost_reasons(&w), [0, 0], "restored and closed");
    let (got, want, used) = counts(&reader(&r), id);
    assert_eq!((got.as_ref(), want.as_ref()), (Ok(&whole), Ok(&whole)));
    assert_eq!((used, root(&r)), (0, old.clone()), "the root is of before");
    // With nothing new to write, a settle leaves the root as it is (Q-13291); the next start discards it.
    w.shutdown().unwrap();
    drop(w);
    let w = open(&r);
    assert_eq!(settled(&r, &w, id), whole);
    let built = root(&r);
    assert_eq!((old.lost, built.lost), (0, 1));
    assert!(built.floor > old.floor, "discarded");
    w.shutdown().unwrap();
    drop(w);
    let w = open(&r);
    assert_eq!(settled(&r, &w, id), whole);
    let again = root(&r);
    assert_eq!((again.lost, again.floor), (1, built.floor), "kept");
    w.shutdown().unwrap();
    // Q-13299: a reader that continues the directory this start wrote has the same latest state.
    let after = reader(&r);
    let _ = counts(&after, id);
    assert!(after.seeded());
    let (state, newest) = after
        .with_latest(|v| {
            let state = latest::series(v, &SeriesKey::Id(id))?.latest_t;
            Ok((state, latest_t(&after, v, u64::from(id.0)).unwrap()))
        })
        .unwrap();
    assert!(state.map(|t| t.0) < Some(2 * WEEK), "of the kept log alone");
    assert!(newest >= Some(2 * WEEK));
}

/// Q-11597: the start after a recorded loss folds the kept log alone, whose facts end two weeks before the newest
/// released ones; the tree it rebuilds covers those weeks only with their rows.
#[test]
fn a_tree_rebuilt_after_a_loss_holds_released_rows_newer_than_the_kept_log() {
    let (r, w, id, _) = two_files("lost-window-newer", true);
    let whole = settled(&r, &w, id);
    let f = live_compacted(&w)
        .into_iter()
        .filter(|f| width(f) > 0)
        .min_by_key(width)
        .unwrap();
    damage(&r, &f);
    assert!(w.record_file_lost(call(&f)).unwrap().report.recorded);
    w.shutdown().unwrap();
    drop(w);
    let w = open(&r);
    let rebuilt = settled(&r, &w, id);
    assert!(rebuilt[0] < whole[0], "the file's facts are gone");
    assert_eq!(rebuilt[2], whole[2], "the others are not");
    w.shutdown().unwrap();
}

/// Q-13581: the kept log ends two weeks before the newest facts, which only the copies of a released prefix recorded
/// lost serve.
#[test]
fn a_tree_settled_twice_across_a_restart_over_a_released_prefix_recorded_lost_counts_what_its_copies_serve()
 {
    let (r, w, id, segments) = two_files("lost-window-prefix", true);
    let whole = settled(&r, &w, id);
    assert!(whole[2] > 0);
    w.shutdown().unwrap();
    drop(w);
    let mut a = appender(&r);
    for d in &segments {
        log_loss_over(&mut a, d);
    }
    drop(a);
    let w = open(&r);
    assert_eq!(settled(&r, &w, id), whole);
    // And the one by which the start joins them up to the kept log.
    let lost = root(&r).lost;
    assert_eq!(lost as usize, segments.len() + 1);
    put(&w, id, WEEK);
    w.shutdown().unwrap();
    drop(w);
    let w = open(&r);
    let more = [whole[0], whole[1] + 1, whole[2]];
    assert_eq!(settled(&r, &w, id), more);
    assert_eq!(root(&r).lost, lost);
    w.shutdown().unwrap();
}

/// The count of every fact, as a funnel's fold gives it from stored nodes; `None` when it is deferred. The facts are
/// days old, so none is in the window's edges, which are read.
fn folded(w: &Writer, id: SeriesId) -> Option<u64> {
    const DAY: i64 = WEEK / 7;
    let (now, width) = (2 * WEEK + 3 * DAY, 18 * DAY);
    w.log().as_ref().unwrap().sync_mark().unwrap();
    w.hub.as_ref().unwrap().run(|d, c| {
        d.pump(c);
        let (ev, _) = d.window_node(id.0, width, now);
        (!ev.deferred).then_some(ev.node.count)
    })
}

#[test]
fn a_funnel_after_a_file_recorded_lost_while_running_takes_no_node_until_the_tree_is_written_again()
{
    let (r, w, id, _) = two_files("lost-file-funnel", true);
    let whole: u64 = settled(&r, &w, id).iter().sum();
    assert_eq!(folded(&w, id), Some(whole));
    let f = live_compacted(&w).into_iter().max_by_key(width).unwrap();
    damage(&r, &f);
    w.record_file_lost(call(&f)).unwrap();
    let old = root(&r);
    assert_eq!(folded(&w, id), None, "neither the held fold nor the root");
    // The reader that ran knows no series of the released prefix (Q-13289); one opened now does.
    *crate::durable::lock(&w.reader) = None;
    put(&w, id, WEEK);
    let left: u64 = settled(&r, &w, id).iter().sum();
    assert!(root(&r).floor > old.floor);
    assert!(left < whole + 1, "{left} of {whole} and one");
    assert_eq!(folded(&w, id), Some(left));
    w.shutdown().unwrap();
}

/// Q-10445: the damage loses no fact, so it takes no tree from a reader for the life of its process.
#[test]
fn a_loss_a_live_compacted_file_serves_keeps_a_reader_on_the_tree() {
    use crate::durable::tree::loss_tests::found::{damage_batch, read_all};
    let (r, w, id, _) = two_files("lost-found-served", false);
    let whole = settled(&r, &w, id);
    w.shutdown().unwrap();
    let reader = reader(&r);
    damage_batch(&r.fs, &r.dir, 5);
    assert_eq!(read_all(&r.fs, &r.dir, reader.latch()), 1);
    let k = root(&r).checkpoint;
    assert!(reader.latch().unanswered_below(&[], k, u64::MAX));
    for _ in 0..2 {
        let (got, want, used) = counts(&reader, id);
        assert_eq!(
            (got.unwrap(), want.unwrap()),
            (whole.clone(), whole.clone())
        );
        assert!(used > 0);
    }
    // The file that serves it is then found damaged itself, and the kept answer with it.
    for f in live_compacted_files(&reader) {
        reader.latch().mark_damaged(f, "bad".into());
    }
    assert_eq!(counts(&reader, id).2, 0);
}

#[test]
fn an_answer_kept_for_one_root_over_a_found_loss_is_not_taken_for_a_root_of_another_k() {
    use crate::durable::tree::loss_tests::found::{damage_at, fact_batches, read_all};
    let (r, w, id, _) = two_files("lost-found-two-roots", false);
    put(&w, id, 5);
    settled(&r, &w, id);
    w.shutdown().unwrap();
    let reader = reader(&r);
    let batches = fact_batches(&r.fs, &r.dir);
    // The first is in a compacted file; the last but one is in the log alone.
    let alone = &batches[batches.len() - 2];
    for b in [&batches[0], alone] {
        damage_at(&r.fs, &r.dir, b);
    }
    assert_eq!(read_all(&r.fs, &r.dir, reader.latch()), 2);
    let new = root(&r);
    let mut old = new.clone();
    old.checkpoint.sequence = alone.first.sequence - 1;
    let latch = reader.latch();
    assert!(new.checkpoint >= alone.first);
    assert!(latch.unanswered_below(&[], old.checkpoint, old.floor));
    for (root, serves) in [(&old, true), (&new, false), (&old, true)] {
        reader.hold_tree_root(root.clone());
        assert_eq!(counts(&reader, id).2 > 0, serves, "{:?}", root.checkpoint);
    }
}

fn live_compacted_files(r: &DurableReader) -> Vec<(u32, u64)> {
    let v = r.snapshot().unwrap();
    let files = v.chunks().files().iter();
    let out = files.map(|f| (f.generation, f.file_id)).collect();
    r.end(v).unwrap();
    out
}
