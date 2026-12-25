//! Losses the reading process has found and no start has recorded (Q-13287).

use std::path::Path;
use std::sync::atomic::AtomicUsize;

use kvik_log::reader::{LogReader, ReadBatch, ReadEvent};
use kvik_log::writer::Position as LogPos;
use kvik_tree::left_out::{LeftOut, Spans};

use super::*;
use crate::durable::loss::{Finder, Latch};
use crate::durable::pause::{Point, Run};
use crate::durable::tree::job::INTERVAL;
use crate::durable::tree::tests::found_loss_in;
use crate::env::MemFs;
use crate::health::LossKind;

pub(in crate::durable) fn log(fs: &MemFs, dir: &Path) -> LogReader {
    LogReader::open(kvik_log::reader::ReaderConfig::new(
        dir,
        Arc::new(fs.clone()),
        Arc::new(kvik_log::writer::SystemClock::default()),
        Some([1; 16]),
        [0xac; 16],
    ))
    .unwrap()
}

/// Every batch of facts a reader of the log takes, in order.
pub(in crate::durable) fn fact_batches(fs: &MemFs, dir: &Path) -> Vec<ReadBatch> {
    let mut log = log(fs, dir);
    let events = log.refresh().unwrap().events;
    let _ = log.close();
    let facts = |b: &ReadBatch| {
        let items = &b.content.items;
        items
            .iter()
            .any(|i| matches!(i, kvik_log::content::Item::Fact(_)))
    };
    let batches = events.into_iter().filter_map(|e| match e {
        ReadEvent::Batch(b) => Some(b),
        _ => None,
    });
    batches.filter(facts).collect()
}

const BAD: &[u8] = b"XXXXXXXX";

/// Bytes of one batch on disk, damaged and made whole again as a test goes.
#[derive(Clone, Debug)]
pub(in crate::durable) struct Region {
    file_id: u64,
    at: usize,
    good: Vec<u8>,
    /// The positions of its batch.
    pub(super) of_batch: (LogPos, LogPos),
}

impl Region {
    /// A device read finds its segment whole (Q-10420).
    pub(in crate::durable) fn withdrawn(&self, latch: &Latch) {
        latch.withdraw(self.file_id);
    }

    /// Within `b`, which reads whole.
    pub(in crate::durable) fn of(fs: &MemFs, dir: &Path, b: &ReadBatch) -> Region {
        let at = b.offset as usize + 40;
        let bytes = fs.read(&segment(fs, dir, b.file_id)).unwrap();
        Region {
            file_id: b.file_id,
            at,
            good: bytes[at..at + BAD.len()].to_vec(),
            of_batch: (b.first, b.last),
        }
    }

    /// Within the batch of facts with `after` batches of facts after it.
    pub(in crate::durable) fn batch(fs: &MemFs, dir: &Path, after: usize) -> Region {
        let batches = fact_batches(fs, dir);
        let b = batches.iter().nth_back(after).expect("a batch of facts");
        Region::of(fs, dir, b)
    }

    pub(in crate::durable) fn lost(&self, fs: &MemFs, dir: &Path) {
        fs.poke(&segment(fs, dir, self.file_id), self.at, BAD);
    }

    pub(in crate::durable) fn reads_whole(&self, fs: &MemFs, dir: &Path) {
        fs.poke(&segment(fs, dir, self.file_id), self.at, &self.good);
    }
}

/// The path of segment `file_id`, whose name changes once it is sealed.
fn segment(fs: &MemFs, dir: &Path, file_id: u64) -> std::path::PathBuf {
    let id = format!("{file_id:016x}");
    let named = |p: &std::path::PathBuf| {
        p.starts_with(dir.join("log")) && p.to_string_lossy().contains(&id)
    };
    fs.paths().into_iter().find(named).unwrap()
}

/// The `lost` of a root at `k` whose nodes leave out every loss the manifest in `dir` records.
pub(in crate::durable) fn records_hash(fs: &MemFs, dir: &Path, k: LogPos) -> u32 {
    left_out_hash(fs, dir, [], k)
}

/// [`records_hash`], the ranges `found` left out too.
pub(in crate::durable) fn left_out_hash(
    fs: &MemFs,
    dir: &Path,
    found: impl IntoIterator<Item = (LogPos, LogPos)>,
    k: LogPos,
) -> u32 {
    let id = kvik_log::store::read_descriptor(fs, dir).unwrap().store_id;
    let bytes = fs.read(&dir.join(kvik_log::store::MANIFEST)).unwrap();
    let manifest = kvik_log::manifest::read_manifest(&bytes, &id).unwrap();
    let recorded: Vec<_> = manifest.lost_ranges().cloned().collect();
    LeftOut::new(&recorded, found, &Spans::default()).hash_at(k)
}

/// The `lost` of a root whose nodes leave out `spans` of the log, all at or below its K.
pub(super) fn spans_hash(spans: &[(LogPos, LogPos)]) -> u32 {
    let k = spans.iter().map(|s| s.1).max().unwrap_or_default();
    LeftOut::new(&[], spans.iter().copied(), &Spans::default()).hash_at(k)
}

/// Damages `b` on disk.
pub(in crate::durable) fn damage_at(fs: &MemFs, dir: &Path, b: &ReadBatch) {
    Region::of(fs, dir, b).lost(fs, dir);
}

/// Damages the batch of facts with `after` batches of facts after it.
pub(in crate::durable) fn damage_batch(fs: &MemFs, dir: &Path, after: usize) {
    Region::batch(fs, dir, after).lost(fs, dir);
}

/// Reads the whole log and notes in `latch` the damage it finds, as any scanning reader of a process does; gives the
/// count of what it found.
pub(in crate::durable) fn read_all(fs: &MemFs, dir: &Path, latch: &Latch) -> usize {
    let mut log = log(fs, dir);
    let u = log.refresh().unwrap();
    let _ = log.close();
    let found = Finder::default().apply(&u.events, u.state.durable);
    latch.note(&found);
    found.len()
}

#[test]
fn a_reader_that_found_a_loss_no_start_has_recorded_answers_a_day_from_the_facts() {
    let (st, _, before) = damaged("loss-unrecorded");
    let r = reader(&st);
    let (got, want, used) = day(&st, &r);
    assert!(!r.seeded(), "it read the whole log, the damage with it");
    let v = r.snapshot().unwrap();
    assert!(v.lost_ranges().is_empty());
    r.end(v).unwrap();
    assert_eq!(used, 0);
    assert_eq!(got, want);
    assert!(before[0].contains("count: 103") && got[0].contains("count: 101"));
    let lost = r.losses().unwrap();
    assert_eq!(lost.len(), 1, "{lost:?}");
    assert_eq!(
        (lost[0].kind, lost[0].recorded),
        (LossKind::DataLost, false)
    );
}

/// Today's count, and the nodes it used.
fn count(st: &Store, r: &Arc<DurableReader>) -> (u64, u64) {
    let today = Window::calendar(CalendarWindow::Period(TODAY));
    let used = NODES_USED.get();
    let n = windows::window_of(r, &[st.id], &today, &Aggregate::Count).unwrap()[0].count;
    (n, NODES_USED.get() - used)
}

/// It cannot know: its answer holds the lost facts until it reads the damage or a start records it.
#[test]
fn a_reader_that_has_not_read_the_damage_answers_from_the_tree() {
    let st = whole("loss-unread");
    let r = reader(&st);
    assert_eq!(count(&st, &r).0, 103);
    damage(&st);
    let (n, used) = count(&st, &r);
    assert!(n == 103 && used > 0);
    assert!(r.losses().unwrap().is_empty());

    assert_eq!(read_all(&st.fs, &st.dir, r.latch()), 1);
    assert_eq!(count(&st, &r), (101, 0));
}

/// A running store whose tree serves the day, its last batch but one then damaged and found by its process. Gives the
/// day's reads before that.
pub(super) fn found_running(name: &str) -> (Store, Region, Vec<String>) {
    let mut st = whole(name);
    st.w = open(&st, 1);
    step(&st, Duration::ZERO);
    let r = st.w.reader().unwrap();
    let (before, want, used) = day(&st, &r);
    assert!(used > 0);
    assert_eq!(before, want);
    let region = Region::batch(&st.fs, &st.dir, 1);
    region.lost(&st.fs, &st.dir);
    assert_eq!(read_all(&st.fs, &st.dir, &st.w.latch), 1);
    (st, region, before)
}

/// Steps through a checkpoint and the backfill after it.
pub(super) fn checkpoints(st: &Store) {
    for _ in 0..3 {
        step(st, 2 * INTERVAL);
    }
}

#[test]
fn the_writers_reader_takes_the_tree_again_once_a_checkpoint_has_answered_the_loss() {
    let (st, _, before) = found_running("loss-answered");
    let r = st.w.reader().unwrap();
    let (got, want, used) = day(&st, &r);
    assert_eq!((used, &got), (0, &want));
    assert_ne!(got, before);
    let old = root(&st);
    checkpoints(&st);
    assert!(root(&st).floor > old.floor);
    let (got, want, used) = day(&st, &r);
    assert!(used > 0, "the tree written again");
    assert_eq!(got, want);
    assert_ne!(got, before);
    // It has read the damage and cannot see that the tree was written after it (Q-13579).
    let (got, want, used) = day(&st, &reader(&st));
    assert_eq!((used, got), (0, want), "a reader process");
    st.w.shutdown().unwrap();
}

/// The cut may hold facts the loss took, so the nodes folded from it are not taken for clean.
#[test]
fn a_checkpoint_whose_cut_is_before_a_loss_found_begins_again_and_answers_it_at_the_next_cut() {
    let (st, region, _) = found_running("loss-between");
    let r = st.w.reader().unwrap();
    let old = root(&st);
    let (w, cuts) = (st.w.clone(), Arc::new(AtomicUsize::new(0)));
    let counted = cuts.clone();
    let late = Run::new(&st.dir, Point::TreeCut, move || {
        counted.fetch_add(1, Ordering::Relaxed);
        found_loss_in(&w, 1, 1);
    });
    step(&st, 2 * INTERVAL);
    drop(late);
    assert_eq!(cuts.load(Ordering::Relaxed), 2);
    let first = root(&st);
    assert!(!first.covered.is_empty() && first.floor > old.floor);
    let at = |sequence| LogPos {
        generation: 0,
        sequence,
    };
    let left_out = [(at(1), at(1)), region.of_batch];
    assert_eq!(first.lost, spans_hash(&left_out), "both");
    let (got, want, used) = day(&st, &r);
    assert!(used > 0);
    assert_eq!(got, want);
    checkpoints(&st);
    assert_eq!(root(&st).floor, first.floor, "one discard");
    st.w.shutdown().unwrap();
}

#[test]
fn a_loss_found_above_the_trees_k_costs_no_discard_and_no_refusal() {
    let mut st = whole("loss-above");
    st.w = open(&st, 1);
    step(&st, Duration::ZERO);
    let r = st.w.reader().unwrap();
    let old = root(&st);
    for (ago, v) in [(1_800, 7_000.0), (1_200, 6.0)] {
        st.emit(Intent::Normal, &[(ago, Some(v))]);
    }
    damage(&st);
    assert_eq!(read_all(&st.fs, &st.dir, &st.w.latch), 1);
    step(&st, 2 * INTERVAL);
    let new = root(&st);
    assert!(new.checkpoint > old.checkpoint);
    assert_eq!(new.floor, old.floor, "not discarded");
    let (got, want, used) = day(&st, &r);
    assert!(used > 0);
    assert_eq!(got, want);
    assert!(got[0].contains("count: 104"), "{}", got[0]);
    st.emit(Intent::Normal, &[(1_100, Some(6.0))]);
    step(&st, 2 * INTERVAL);
    assert_eq!(root(&st).floor, old.floor, "nor at the next one");
    st.w.shutdown().unwrap();
}

#[test]
fn a_loss_found_under_an_empty_tree_is_answered_by_the_first_checkpoint() {
    let mut st = whole("loss-empty");
    damage_batch(&st.fs, &st.dir, 0);
    // The start records one loss and discards the tree.
    meet(&mut st, Start::SameBoot);
    step(&st, Duration::ZERO);
    let empty = root(&st);
    assert!(empty.parts.is_empty() && empty.checkpoint.sequence > 0);
    damage(&st);
    assert_eq!(read_all(&st.fs, &st.dir, &st.w.latch), 2);
    step(&st, 2 * INTERVAL);
    let r = st.w.reader().unwrap();
    let (got, want, used) = day(&st, &r);
    assert!(used > 0, "one checkpoint");
    assert_eq!(got, want);
    assert_eq!(root(&st).floor, empty.floor, "with no discard");
    st.w.shutdown().unwrap();
}

#[test]
fn a_live_chart_after_a_found_loss_gives_what_a_new_chart_gives_from_facts() {
    let st = whole("loss-found-live");
    let range = last_hours(&st, 10);
    let step = Resolution::Step(Duration::from_secs(900));
    let r = Reader::open(ReaderConfig::new(&st.dir).env(env(&st, 1))).unwrap();
    let open = || {
        let mut s = r.session();
        let chart = Query::Buckets {
            series: st.id,
            range,
            resolution: step,
        };
        let day = Query::Calendar {
            series: st.id,
            period: TODAY,
            zone: None,
            aggregate: Aggregate::Max,
        };
        for q in [chart, day] {
            s.open(q, LiveOptions::default()).unwrap();
        }
        s
    };
    let mut kept = open();
    let mut held = Live::default();
    let used = NODES_USED.get();
    drain(&st, &mut kept, &mut held);
    assert!(NODES_USED.get() > used, "opened from the tree");
    let before = held.clone();
    damage(&st);
    assert_eq!(
        read_all(&st.fs, &st.dir, r.durable().unwrap().unwrap().latch()),
        1
    );

    let facts = reader(&st);
    facts.no_tree.store(true, Ordering::Relaxed);
    let chart = buckets_of(&facts, &[st.id], range, step).unwrap().remove(0);
    let today = Window::calendar(CalendarWindow::Period(TODAY));
    let day = windows::window_of(&facts, &[st.id], &today, &Aggregate::Max)
        .unwrap()
        .remove(0);
    let want: Live = (Some(chart), Some((day.value, day.count)));
    assert!(want.0 != before.0 && want.1 != before.1);
    let used = NODES_USED.get();
    drain(&st, &mut kept, &mut held);
    assert_eq!(held, want, "the chart open since before the loss");
    let mut new = Live::default();
    drain(&st, &mut open(), &mut new);
    assert_eq!(new, want, "a new chart");
    assert_eq!(NODES_USED.get(), used);
}
