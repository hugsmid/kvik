//! Windows from the summary tree over compacted files recorded lost, or serving a recorded loss (`spec.md` §5.6,
//! Q-13286).

use super::super::copy_repair::{n_path, step, swap};
use super::super::executor_loss::{log_loss_over, log_lost};
use super::*;
use crate::SeriesKey;
use crate::durable::read::chunks::{Chunks, LiveFile};
use crate::durable::read::latest;
use crate::durable::reader::DurableReader;
use crate::durable::repair_copy::fake::{Answer, Fake};
use crate::durable::repair_copy::{COPY_WAIT, CopyStep};
use crate::durable::tree::job::HAND_STEPPED_AT_OPEN;
use crate::durable::tree::job::latest_t;
use crate::durable::tree::loss_tests::found::records_hash;
use crate::durable::windows::{nodes::NODES_USED, window_of};
use crate::read::{Aggregate, Window};
use crate::series::ValueType;
use crate::time::TimeRange;
use kvik_files::catalogue::Tier;
use kvik_files::tier::{CopyVerified, DeepCopy};
use kvik_log::directory::cadence::SERIES_INTERVAL;
use kvik_tree::root::Root;
use std::sync::atomic::Ordering;

type Counts = Result<Vec<u64>, String>;

pub(super) const WEEK: i64 = 7 * 86_400 * 1_000_000_000;

pub(super) fn open(r: &Rig) -> Arc<Writer> {
    HAND_STEPPED_AT_OPEN.set(true);
    let w = Writer::open(&r.config);
    HAND_STEPPED_AT_OPEN.set(false);
    w.unwrap()
}

/// A compacted run whose facts lie two weeks apart, the positions of one file inside the range of the other's, under
/// a tree only the test steps; its segments, released and unlinked or kept.
pub(super) fn two_files(
    name: &str,
    released: bool,
) -> (Rig, Arc<Writer>, SeriesId, Vec<FileDescription>) {
    let facts = [
        [(0, 2 * WEEK), (0, 1), (0, 2)],
        [(0, 3), (0, 2 * WEEK + 1), (0, 4)],
    ];
    let (r, w, ids, segments) = files_of(name, released, &["a/b/c"], &facts);
    (r, w, ids[0], segments)
}

/// [`two_files`] of `facts`. The first two segments are compacted, by week.
pub(super) fn files_of(
    name: &str,
    released: bool,
    series: &[&str],
    facts: &[[(usize, i64); 3]],
) -> (Rig, Arc<Writer>, Vec<SeriesId>, Vec<FileDescription>) {
    let (r, w, ids) = sealed_of(name, series, facts);
    let segments = compact_and_release(&r, &w, 2, released);
    if released {
        // The delivery thread's lease would keep them until it has read them.
        w.log().as_ref().unwrap().sync_mark().unwrap();
        w.hub.as_ref().unwrap().run(|d, c| d.pump(c));
        unlink(&r, &segments);
    }
    (r, w, ids, segments)
}

/// A store with a sealed segment for each of `facts`: of its three, the series and `t`, the last put once it seals and
/// so in the next.
pub(super) fn sealed_of(
    name: &str,
    series: &[&str],
    facts: &[[(usize, i64); 3]],
) -> (Rig, Arc<Writer>, Vec<SeriesId>) {
    crate::durable::LOG_ON_ENV_CLOCK.set(true);
    listing::LISTS.set(false);
    let r = rig(name, true);
    let w = open(&r);
    let define = |name: &&str| {
        let value = ValueType::F64;
        let spec = SeriesSpec::new(*name, Kind::Gauge { value }, "W");
        w.define(&spec.expected_interval(Duration::from_secs(5)))
            .unwrap()
    };
    let ids: Vec<SeriesId> = series.iter().map(define).collect();
    let put = |(series, t): (usize, i64)| put(&w, ids[series], t);
    for (k, ts) in facts.iter().copied().enumerate() {
        put(ts[0]);
        put(ts[1]);
        r.clock.advance(SEAL + Duration::from_secs(1));
        put(ts[2]);
        until("a segment sealed", || {
            r.clock.advance(Duration::from_millis(100));
            w.log().as_ref().unwrap().stats().sealed_segments > k as u64
        });
    }
    all_taken(&r, &w);
    (r, w, ids)
}

/// Waits until the run's own reader has taken every batch, the last in a segment that stays: a segment unlinked by hand
/// under its position, as no release does, would stop it, and the series directories with it.
pub(super) fn all_taken(r: &Rig, w: &Writer) {
    until("every batch taken", || {
        r.clock.advance(Duration::from_millis(1));
        let last = w.log().as_ref().unwrap().stats().durable;
        w.made.fold.taken() >= (last.generation, last.sequence)
    });
}

/// Damages the first batch of facts of log segment `d`; gives its loss as a start records it. One recorded over a
/// batch that reads whole is no loss to the tree (Q-13773).
fn damage_segment(r: &Rig, d: &FileDescription) -> LostRange {
    let (b, loss) = first_batch(r, d);
    crate::durable::tree::loss_tests::found::damage_at(&r.fs, &r.dir, &b);
    loss
}

/// The first batch of facts of log segment `d`, and a record of its loss.
fn first_batch(r: &Rig, d: &FileDescription) -> (kvik_log::reader::ReadBatch, LostRange) {
    let batches = crate::durable::tree::loss_tests::found::fact_batches(&r.fs, &r.dir);
    let b = batches.into_iter().find(|b| b.file_id == d.file_id);
    let b = b.unwrap();
    let first = (b.first.generation, b.first.sequence);
    let loss = LostRange {
        identity: first,
        first,
        last: (b.last.generation, b.last.sequence),
        ..log_lost(d.file_id, d.range.unwrap())
    };
    (b, loss)
}

pub(super) fn put(w: &Arc<Writer>, id: SeriesId, t: i64) {
    let x = Reading::new(id, Timestamp(t), Value::F64(1.0));
    wait(w.emit(&[x], Intent::Normal, true).unwrap());
}

pub(super) fn width(f: &FileDescription) -> u64 {
    f.range.map_or(0, |(a, b)| b.1 - a.1)
}

pub(super) fn reader(r: &Rig) -> Arc<DurableReader> {
    Arc::new(DurableReader::open(&r.dir, &r.config.env, SEAL, SEAL).unwrap())
}

/// Waits until this run's series directory is on disk, so that a reader opened next continues it: that of the seal
/// before may have been written so late that the next is due only [`SERIES_INTERVAL`] later.
fn directory_written(r: &Rig) {
    r.clock.advance(SERIES_INTERVAL);
    until("a series directory", || {
        r.clock.advance(Duration::from_secs(1));
        let next = reader(r);
        next.with_latest(|_| Ok(())).unwrap();
        next.seeded()
    });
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
    let k = root(r);
    assert_eq!(k.lost, records_hash(&r.fs, &r.dir, k.checkpoint));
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
    assert!(w.record_file_lost(call(&f)).unwrap().report.recorded);
    assert_eq!(lost_and_retired(w, &f), (true, true));
    let (got, want, _) = counts(&reader(r), id);
    let want = want.unwrap();
    assert_ne!(want, before, "the file's facts are gone");
    assert_eq!(got.unwrap(), want, "a new reader");
    let (got, facts, _) = counts(&own, id);
    assert_eq!(facts.unwrap(), want, "the facts of the running reader");
    assert_eq!(got.unwrap(), want, "the reader that held the root");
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
    assert_eq!(old.lost, 0);
    assert!(now.floor > old.floor, "discarded");
    w.shutdown().unwrap();
}

/// Q-10445: the log is still read below C(g) by a lookup of whole ranges (Q-4046).
#[test]
fn a_row_a_compacted_copy_serves_does_not_say_that_the_logs_range_reads_whole() {
    let (r, w, id, segments) = two_files("lost-window-served-rows", false);
    let own = w.reader().unwrap();
    own.end(own.snapshot().unwrap()).unwrap();
    let (b, loss) = first_batch(&r, &segments[0]);
    let body = Body::LostRange(loss);
    slot(&w).wait().unwrap().append(body, 13).unwrap();
    let v = own.snapshot().unwrap();
    assert_eq!(v.lost_ranges().len(), 1);
    assert!(v.chunks().compacted(b.first));
    // The rounds of a reader have read the log itself.
    let (first, last) = (b.first.sequence, b.last.sequence);
    let find = crate::durable::tree::tests::a_find(b.first.generation, first, last);
    w.latch.read_lost([&find]);
    assert!(!w.latch.holds_any());
    let wanted = [kvik_log::reader::Wanted {
        series_id: id.0,
        from: 0,
        to: 3 * WEEK,
    }];
    let facts = own.lookup(&v, &wanted).unwrap();
    assert!(
        facts
            .iter()
            .any(|f| b.first <= f.position && f.position <= b.last)
    );
    assert!(!w.latch.holds_any());
    own.end(v).unwrap();
    w.shutdown().unwrap();
}

/// The status file and `Store::health` give `n` `DataLost` reasons (`format.md` A.18). The status file may keep its
/// last answer, or none, while another thread reads the losses, so it is asked until it has this one.
#[track_caller]
fn lost_reasons_are(w: &Writer, n: usize) {
    let lost = |all: Vec<crate::health::Reason>| {
        let lost = |r: &&crate::health::Reason| matches!(r, crate::health::Reason::DataLost(_));
        all.iter().filter(lost).count()
    };
    let end = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while w.sources.kept().map(lost) != Some(n) {
        assert!(
            std::time::Instant::now() < end,
            "never {n} in the status file"
        );
        std::thread::yield_now();
    }
    assert_eq!(lost(w.sources.now()), n);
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
    lost_reasons_are(&w, 1);
    let (got, want, _) = counts(&reader(&r), id);
    assert_ne!(want.as_ref(), Ok(&whole), "the file's facts are gone");
    assert_eq!(got, want);

    source.set(Answer::Copy);
    assert!(matches!(swap(&w), CopyStep::Swapped { .. }));
    lost_reasons_are(&w, 0);
    let (got, want, used) = counts(&reader(&r), id);
    assert_eq!((got.as_ref(), want.as_ref()), (Ok(&whole), Ok(&whole)));
    assert_eq!((used, root(&r)), (0, old.clone()), "the root is of before");
    // With nothing new to write, a settle leaves the root as it is (Q-13291); the next start discards it.
    w.shutdown().unwrap();
    drop(w);
    let w = open(&r);
    assert_eq!(settled(&r, &w, id), whole);
    let built = root(&r);
    assert_eq!(old.lost, 0);
    assert!(built.floor > old.floor, "discarded");
    w.shutdown().unwrap();
    drop(w);
    let w = open(&r);
    assert_eq!(settled(&r, &w, id), whole);
    let again = root(&r);
    assert_eq!((again.lost, again.floor), (built.lost, built.floor), "kept");
    // A shutdown before the derived files' start work is done writes none.
    directory_written(&r);
    w.shutdown().unwrap();
    // Q-13299: a reader that continues the directory this start wrote counts the released rows too.
    let after = reader(&r);
    let _ = counts(&after, id);
    assert!(after.seeded());
    let (state, newest) = after
        .with_latest(|v| {
            let state = latest::series(v, &SeriesKey::Id(id))?.latest_t;
            Ok((state, latest_t(&after, v, u64::from(id.0)).unwrap()))
        })
        .unwrap();
    assert!(newest >= Some(2 * WEEK));
    assert_eq!(state.map(|t| t.0), newest);
}

/// Q-11597: the kept log's facts end two weeks before the newest released ones; the tree the start after a recorded loss
/// rebuilds covers those weeks only with their rows.
#[test]
fn a_tree_rebuilt_after_a_loss_holds_released_rows_newer_than_the_kept_log() {
    rebuilt_after_a_loss("lost-window-newer", false);
}

/// Q-13299: the job's reader continues the series directory that start wrote.
#[test]
fn a_tree_rebuilt_from_the_directory_of_a_start_after_a_loss_holds_the_released_rows() {
    rebuilt_after_a_loss("lost-window-directory", true);
}

fn rebuilt_after_a_loss(name: &str, from_directory: bool) {
    let (r, w, id, _) = two_files(name, true);
    let whole = settled(&r, &w, id);
    let f = live_compacted(&w)
        .into_iter()
        .filter(|f| width(f) > 0)
        .min_by_key(width)
        .unwrap();
    damage(&r, &f);
    assert!(w.record_file_lost(call(&f)).unwrap().report.recorded);
    if from_directory {
        // The next start writes a directory only over a sealed segment of the kept log.
        let sealed = || w.log().as_ref().unwrap().stats().sealed_segments;
        let before = sealed();
        put(&w, id, WEEK);
        r.clock.advance(SEAL + Duration::from_secs(1));
        put(&w, id, WEEK + 1);
        until("a segment sealed", || {
            r.clock.advance(Duration::from_millis(100));
            sealed() > before
        });
    }
    w.shutdown().unwrap();
    drop(w);
    let w = open(&r);
    if from_directory {
        directory_written(&r);
        let own = w.reader().unwrap();
        own.with_latest(|_| Ok(())).unwrap();
        assert!(own.seeded());
    }
    let rebuilt = settled(&r, &w, id);
    assert!(rebuilt[0] < whole[0], "the file's facts are gone");
    assert_eq!(rebuilt[2], whole[2], "the others are not");
    w.shutdown().unwrap();
}

/// The live file whose period holds `t`.
fn holding(r: &Rig, w: &Writer, t: i64) -> FileDescription {
    let all = Chunks::try_read(&r.fs, &r.dir, &w.store_id, u64::MAX).unwrap();
    let held = |f: &&LiveFile| {
        let l = &f.layout;
        f.class == FileClass::Current
            && (l.period_start..l.period_start + l.period_len).contains(&t)
    };
    let f = all.files().iter().find(held).unwrap();
    let mut live = live_compacted(w).into_iter();
    live.find(|d| d.file_id == f.file_id).unwrap()
}

fn index_offset(r: &Rig, w: &Writer, f: &FileDescription) -> usize {
    use kvik_chunk::file::{CompactedFile, Identity};
    let id = Identity {
        store_id: w.store_id,
        generation: f.generation,
        file_id: f.file_id,
    };
    let file = CompactedFile::open(r.fs.read(&n_path(r, f)).unwrap(), &id, None);
    usize::try_from(file.unwrap().trailer().index_offset).unwrap()
}

/// Q-12881: what a tree rebuilt without a file's rows would cover as empty is refused, and right again once the file
/// is whole; the periods above the file are covered meanwhile.
#[test]
fn a_tree_rebuilt_over_an_unrecorded_unreadable_file_covers_nothing_of_it() {
    for (name, damaged, newer) in [
        ("unread-damaged", true, false),
        ("unread-damaged-newer", true, true),
        ("unread-missing", false, false),
        ("unread-missing-newer", false, true),
    ] {
        let (r, w, id, _) = two_files(name, true);
        let whole = settled(&r, &w, id);
        let (a, b) = (holding(&r, &w, 1), holding(&r, &w, 2 * WEEK));
        assert_ne!(a.file_id, b.file_id);
        damage(&r, &a);
        assert!(w.record_file_lost(call(&a)).unwrap().report.recorded);
        w.shutdown().unwrap();
        drop(w);
        let w = open(&r);
        if newer {
            put(&w, id, r.config.env.clock.wall().0 - 1);
        }
        let path = n_path(&r, &b);
        let good = r.fs.read(&path).unwrap();
        // The state is built before the damage, which a build of it would refuse.
        let own = w.reader().unwrap();
        own.with_latest(|_| Ok(())).unwrap();
        if damaged {
            r.fs.poke(&path, index_offset(&r, &w, &b) + 20, b"XXXXXXXX");
        } else {
            r.fs.remove_file(&path).unwrap();
        }
        let tried = w.settle_store().map(|_| ()).map_err(|e| format!("{e:?}"));
        assert!(tried.is_err(), "{name}");
        let covered = root(&r).covered;
        assert!(!covered.is_empty(), "{name}: {tried:?}");
        assert!(
            covered.iter().all(|c| c.from >= 3 * WEEK),
            "{name}: {covered:?}"
        );
        let (got, want, _) = counts(&own, id);
        drop(own);
        assert!(want.is_err(), "{name}: {want:?}");
        assert_eq!(got, want, "{name}");
        if !damaged {
            r.fs.open(&path, kvik_log::fs::OpenMode::CreateNew).unwrap();
        }
        r.fs.poke(&path, 0, &good);
        let _ = w.shutdown();
        drop(w);
        let w = open(&r);
        let healed = settled(&r, &w, id);
        assert_eq!(healed[2], whole[2], "{name}");
        w.shutdown().unwrap();
    }
}

/// Q-13581: the kept log ends two weeks before the newest facts, which only the copies of a released prefix recorded
/// lost serve.
#[test]
fn a_tree_settled_twice_across_a_restart_over_a_released_prefix_recorded_lost_counts_what_its_copies_serve()
 {
    let (r, w, id, segments) = two_files("lost-window-prefix", true);
    let whole = settled(&r, &w, id);
    assert!(whole[2] > 0);
    let store_id = w.store_id;
    w.shutdown().unwrap();
    drop(w);
    let mut a = appender(&r);
    for d in &segments {
        log_loss_over(&mut a, d);
    }
    drop(a);
    let w = open(&r);
    assert_eq!(settled(&r, &w, id), whole);
    // The start names no loss of its own for a prefix released on record.
    let lost = root(&r).lost;
    assert_eq!(lost_count(&r, &store_id), segments.len());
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

/// Q-10445, Q-13776: the nodes hold what the file serves, so the root says nothing of the loss.
#[test]
fn a_found_loss_a_compacted_file_serves_keeps_no_reader_and_no_deliverer_from_the_root() {
    use crate::durable::tree::loss_tests::found::{damage_batch, read_all};
    let (r, w, id, _) = two_files("lost-found-served-root", false);
    let whole = settled(&r, &w, id);
    let old = root(&r);
    damage_batch(&r.fs, &r.dir, 5);
    assert_eq!(read_all(&r.fs, &r.dir, &w.latch), 1);
    assert_eq!(folded(&w, id), None, "the seat has no list of the files");
    put(&w, id, WEEK);
    w.settle_store().unwrap();
    let new = root(&r);
    assert!(new.floor > old.floor, "discarded for the seat (Q-13584)");
    assert_eq!(new.lost, 0);
    let more = [whole[0], whole[1] + 1, whole[2]];
    let has_met = reader(&r);
    read_all(&r.fs, &r.dir, has_met.latch());
    for (who, r) in [
        ("its own", w.reader().unwrap()),
        ("a reader that has met it", has_met),
        ("one that has not", reader(&r)),
    ] {
        let (got, want, used) = counts(&r, id);
        let (got, want) = (got.unwrap(), want.unwrap());
        assert_eq!((&got[..], &want[..]), (&more[..], &more[..]), "{who}");
        assert!(used > 0, "{who}");
    }
    assert_eq!(folded(&w, id), Some(more.iter().sum()));
    w.shutdown().unwrap();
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
