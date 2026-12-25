use std::collections::BTreeSet;
use std::io;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use kvik_log::fs::{DirEntry, Fs, FsFile, MemFs, OpenMode};
use proptest::prelude::*;

use super::rebuild_tests::merge;
use super::tests::{S, SERIES, World};
use super::{TreeFiles, WORK_MEMORY, part_name};
use crate::level::MINUTE;
use crate::set::DAY;

#[derive(Clone, Debug)]
enum Op {
    Facts(Vec<(u64, i64, Option<f64>)>),
    Sync,
    Checkpoint(BTreeSet<u64>),
    /// A checkpoint, then the merges due once the wall clock moves on this many days.
    Merge(i64),
}

fn fact() -> impl Strategy<Value = (u64, i64, Option<f64>)> {
    (
        0..SERIES,
        0..4i64,
        0..300i64,
        prop::option::weighted(0.8, -40..40i32),
    )
        .prop_map(|(s, d, k, v)| {
            (
                s,
                d * DAY - 3_600 * S + k * 300 * S,
                v.map(|v| f64::from(v) / 4.0),
            )
        })
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        4 => prop::collection::vec(fact(), 1..16).prop_map(Op::Facts),
        2 => Just(Op::Sync),
        3 => prop::collection::btree_set(0..SERIES, 0..2).prop_map(Op::Checkpoint),
        2 => prop_oneof![0..3i64, Just(20i64)].prop_map(Op::Merge),
    ]
}

fn files(w: &World) -> Vec<(std::path::PathBuf, Vec<u8>)> {
    w.tree_files()
}

/// The streamed checkpoint and the whole-part one leave the same files after every step.
fn same_files(ops: &[Op]) {
    let (mut a, mut b) = (World::new(), World::new());
    b.whole = true;
    for op in ops {
        for w in [&mut a, &mut b] {
            match op {
                Op::Facts(f) => w.append(f),
                Op::Sync => w.sync(),
                Op::Checkpoint(r) => w.checkpoint_with(r).expect("a checkpoint"),
                Op::Merge(d) => {
                    w.checkpoint().expect("a checkpoint");
                    merge(w, *d).expect("the merges");
                }
            }
        }
        assert_eq!(files(&a), files(&b), "after {op:?}");
    }
    a.check();
}

proptest! {
    #![proptest_config(ProptestConfig { cases: ProptestConfig::default().cases.min(1024), ..ProptestConfig::default() })]

    #[test]
    fn a_streamed_checkpoint_publishes_the_parts_and_root_of_the_whole_part_checkpoint(
        ops in prop::collection::vec(op(), 1..24)
    ) {
        same_files(&ops);
    }
}

#[test]
fn streamed_and_whole_checkpoints_agree_over_merged_roll_ups_and_a_rebuilding_floor() {
    let none = BTreeSet::new;
    same_files(&[
        Op::Facts(vec![
            (0, 0, Some(1.0)),
            (0, 3 * 3_600 * S, Some(2.0)),
            (1, DAY - 60 * S, Some(3.0)),
            (2, DAY + 60 * S, None),
        ]),
        Op::Sync,
        Op::Merge(20),
        Op::Facts(vec![
            (0, 5 * MINUTE, Some(4.0)),
            (1, DAY + 61 * MINUTE, Some(5.0)),
            (2, 2 * DAY + 7 * MINUTE, Some(6.0)),
        ]),
        Op::Sync,
        Op::Checkpoint(BTreeSet::from([2])),
        Op::Facts(vec![(0, 5 * MINUTE, None), (2, 7 * MINUTE, Some(7.0))]),
        Op::Sync,
        Op::Checkpoint(none()),
    ]);
}

fn backlog(days: i64) -> World {
    let mut w = World::new();
    for d in 0..days {
        let facts: Vec<_> = (0..SERIES)
            .flat_map(|s| (0..1_440).map(move |m| (s, d * DAY + m * MINUTE, Some((m % 17) as f64))))
            .collect();
        w.append(&facts);
    }
    w.sync();
    w.checkpoint().expect("a checkpoint");
    w
}

#[test]
fn a_checkpoints_work_memory_does_not_grow_with_its_backlog() {
    let (two, twelve) = (backlog(2).high_water, backlog(12).high_water);
    assert!(two > 0);
    assert!(twelve <= WORK_MEMORY);
    assert!(
        twelve < two + two / 2,
        "high water {twelve} B at 12 days against {two} B at 2"
    );
}

#[test]
fn a_roll_up_over_a_merged_day_counts_its_own_entries_in_the_high_water_mark() {
    let mut w = World::new();
    let facts: Vec<_> = (0..1_440)
        .map(|m| (0, m * MINUTE, Some((m % 17) as f64)))
        .collect();
    w.append(&facts);
    w.sync();
    w.checkpoint().expect("a checkpoint");
    merge(&mut w, 20).expect("the merges");
    w.append(&[(0, 0, Some(9.0))]);
    w.sync();
    w.checkpoint().expect("a checkpoint");
    // Q-2560: 7,782 B with the roll-up's own entries left out of `hold`.
    assert_eq!(w.high_water, 9_102);
}

fn damage(w: &World, f: &TreeFiles, cut: bool) -> u64 {
    damage_part(w, *f.root().parts.first().expect("a part"), cut)
}

fn damage_part(w: &World, r: crate::root::PartRef, cut: bool) -> u64 {
    let path = w.dir.join(super::DIR).join(part_name(1, r.file_id));
    let mut b = super::read_file(&*w.fs, &path, kvik_log::fs::NO_LIMIT).expect("the part");
    if cut {
        b.truncate(b.len() - 1);
    } else {
        let at = b.len() / 3;
        b[at] ^= 0x40;
    }
    w.fs.remove_file(&path).expect("remove");
    let h =
        w.fs.open(&path, kvik_log::fs::OpenMode::CreateNew)
            .expect("create");
    h.write_at(&b, 0).expect("write");
    r.file_id
}

fn stale_spans(w: &World) -> usize {
    let f = w.files.as_ref().expect("started");
    let newest = f.root().parts.iter().max_by_key(|r| r.seq).expect("a part");
    let p = f.load(newest).expect("the new part");
    p.runs
        .iter()
        .filter(|r| r.level > 2)
        .flat_map(|r| &r.entries)
        .filter(|e| e.stale)
        .count()
}

#[test]
fn a_part_that_will_not_open_makes_the_spans_over_it_stale_as_the_whole_part_checkpoint_does() {
    let (mut a, mut b) = (World::new(), World::new());
    b.whole = true;
    for w in [&mut a, &mut b] {
        w.append(&[(0, 0, Some(1.0)), (1, 3_600 * S, Some(2.0))]);
        w.sync();
        w.checkpoint().expect("a checkpoint");
        merge(w, 20).expect("the merges");
        damage(w, w.files.as_ref().unwrap(), true);
        w.append(&[(0, 60 * S, Some(3.0))]);
        w.sync();
        w.checkpoint().expect("a checkpoint over a damaged part");
    }
    assert_eq!(files(&a), files(&b));
    assert!(stale_spans(&a) > 0);
}

#[test]
fn a_block_that_fails_its_check_makes_the_span_stale_and_reports_the_part() {
    let mut w = World::new();
    let facts: Vec<_> = (0..1_440)
        .map(|m| (0, m * MINUTE, Some(f64::from(m as i32))))
        .collect();
    w.append(&facts);
    w.sync();
    w.checkpoint().expect("a checkpoint");
    merge(&mut w, 20).expect("the merges");
    let id = damage(&w, w.files.as_ref().unwrap(), false);
    w.append(&[(0, 60 * S, Some(3.0))]);
    w.sync();
    let k = w.synced;
    let files = w.files.as_mut().unwrap();
    let mut c = files
        .begin_checkpoint(k, k, &[(0, 0, true)], w.wall)
        .expect("begin");
    let levels = super::folded_levels(&crate::level::LEVELS);
    c.write_series::<super::WriteError>(
        files,
        0,
        &super::tests::params(),
        &levels,
        &[0],
        |a, b| Ok(World::facts_in(&w_current(&w.log, k), 0, a, b)),
    )
    .expect("the series");
    let damaged = files
        .finish_checkpoint(c, &BTreeSet::new(), w.now)
        .expect("a checkpoint over a damaged block");
    assert_eq!(damaged, vec![id]);
    assert!(stale_spans(&w) > 0);
}

fn w_current(
    log: &[(kvik_log::writer::Position, u64, i64, Option<f64>)],
    k: kvik_log::writer::Position,
) -> super::tests::Current {
    let mut m = super::tests::Current::new();
    for &(p, s, t, v) in log.iter().filter(|l| l.0 <= k) {
        m.insert((s, t), (p, v));
    }
    m
}

#[test]
fn a_part_writer_refuses_a_run_reopened_after_it_was_ended() {
    let head = crate::part::Part {
        header: kvik_log::header::FileHeader::new(crate::part::KIND, 1, 9, 0, [7; 16]),
        seq: 1,
        class: crate::part::Class::Delta,
        period_start: 0,
        period_len: DAY as u64,
        through: super::tests::pos(1),
        levels: crate::level::LEVELS.to_vec(),
        runs: Vec::new(),
    }
    .head();
    let e = |start| crate::part::Entry {
        start,
        stale: true,
        as_of: super::tests::pos(1),
        node: None,
    };
    let mut w = crate::part::PartWriter::new(head, Vec::new()).expect("a writer");
    w.push(1, 1, &e(0)).expect("a first run");
    w.end_run().expect("the run ends");
    assert!(w.push(1, 1, &e(MINUTE)).is_err(), "the same run again");
}

#[test]
fn an_empty_marker_of_this_checkpoint_hides_the_older_child_from_the_roll_up() {
    same_files(&[
        Op::Facts(vec![(0, 0, Some(1.0)), (0, 20 * MINUTE, Some(2.0))]),
        Op::Sync,
        Op::Merge(20),
        Op::Facts(vec![(0, 0, None)]),
        Op::Sync,
        Op::Checkpoint(BTreeSet::new()),
    ]);
}

#[test]
fn a_span_over_more_than_open_parts_live_parts_keeps_them_all_open_while_it_is_read() {
    let mut ops = vec![Op::Facts(vec![(0, 0, Some(1.0))]), Op::Sync, Op::Merge(20)];
    for k in 0..super::OPEN_PARTS as i64 + 2 {
        ops.extend([
            Op::Facts(vec![(0, k * MINUTE, Some(k as f64))]),
            Op::Sync,
            Op::Checkpoint(BTreeSet::new()),
        ]);
    }
    same_files(&ops);
}

#[test]
fn a_part_of_another_series_that_will_not_open_makes_the_spans_over_its_period_stale() {
    let (mut a, mut b) = (World::new(), World::new());
    b.whole = true;
    for w in [&mut a, &mut b] {
        w.append(&[(0, 0, Some(1.0)), (1, 3_600 * S, Some(2.0))]);
        w.sync();
        w.checkpoint().expect("a checkpoint");
        merge(w, 20).expect("the merges");
        w.append(&[(1, 3_600 * S, Some(4.0))]);
        w.sync();
        w.checkpoint().expect("a checkpoint of series 1");
        let f = w.files.as_ref().unwrap();
        let r = *f.root().parts.iter().max_by_key(|r| r.seq).unwrap();
        assert_eq!((r.least_series, r.greatest_series), (1, 1));
        damage_part(w, r, true);
        w.append(&[(0, 60 * S, Some(3.0))]);
        w.sync();
        w.checkpoint().expect("a checkpoint over a damaged part");
    }
    assert_eq!(files(&a), files(&b));
    assert!(stale_spans(&a) > 0);
}

#[test]
fn a_checkpoints_held_bytes_sum_the_day_parts_as_series_return_to_them() {
    let mut w = World::new();
    let facts: Vec<_> = (0..SERIES)
        .flat_map(|s| (0..3).map(move |d| (s, d * DAY + 7 * MINUTE, Some(1.0))))
        .collect();
    w.append(&facts);
    w.sync();
    w.checkpoint().expect("a checkpoint");
    merge(&mut w, 20).expect("the merges");
    w.append(
        &facts
            .iter()
            .map(|&(s, t, _)| (s, t, Some(2.0)))
            .collect::<Vec<_>>(),
    );
    w.sync();
    let k = w.synced;
    let cur = w.current(k);
    let planned: Vec<_> = facts
        .iter()
        .map(|&(s, t, _)| (s, t - 7 * MINUTE, true))
        .collect();
    let files = w.files.as_mut().unwrap();
    let mut c = files
        .begin_checkpoint(k, k, &planned, w.wall)
        .expect("begin");
    let levels = super::folded_levels(&crate::level::LEVELS);
    for s in 0..SERIES {
        let qs: Vec<i64> = (0..3).map(|d| d * DAY).collect();
        c.write_series::<super::WriteError>(
            files,
            s,
            &super::tests::params(),
            &levels,
            &qs,
            |a, b| Ok(World::facts_in(&cur, s, a, b)),
        )
        .expect("the series");
        assert_eq!(c.held(), c.held_by_scan(), "after series {s}");
    }
    files
        .finish_checkpoint(c, &BTreeSet::new(), w.now)
        .expect("the checkpoint");
}

type Gauge = Arc<(AtomicUsize, AtomicUsize)>;

/// A [`MemFs`] that counts its open handles: `(now, high water)`.
#[derive(Debug)]
struct Counting {
    inner: Arc<MemFs>,
    open: Gauge,
}

#[derive(Debug)]
struct Counted {
    f: Box<dyn FsFile>,
    open: Gauge,
}

impl Drop for Counted {
    fn drop(&mut self) {
        self.open.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Fs for Counting {
    fn open(&self, path: &Path, mode: OpenMode) -> io::Result<Box<dyn FsFile>> {
        let f = self.inner.open(path, mode)?;
        let n = self.open.0.fetch_add(1, Ordering::SeqCst) + 1;
        self.open.1.fetch_max(n, Ordering::SeqCst);
        Ok(Box::new(Counted {
            f,
            open: Arc::clone(&self.open),
        }))
    }
    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        self.inner.create_dir_all(path)
    }
    fn read_dir(&self, path: &Path) -> io::Result<Vec<DirEntry>> {
        self.inner.read_dir(path)
    }
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        self.inner.rename(from, to)
    }
    fn remove_file(&self, path: &Path) -> io::Result<()> {
        self.inner.remove_file(path)
    }
    fn sync_dir(&self, path: &Path) -> io::Result<()> {
        self.inner.sync_dir(path)
    }
    fn space(&self, path: &Path) -> io::Result<kvik_log::fs::Space> {
        self.inner.space(path)
    }
}

impl FsFile for Counted {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        self.f.read_at(buf, offset)
    }
    fn write_at(&self, buf: &[u8], offset: u64) -> io::Result<()> {
        self.f.write_at(buf, offset)
    }
    fn sync_data(&self) -> io::Result<()> {
        self.f.sync_data()
    }
    fn sync_all(&self) -> io::Result<()> {
        self.f.sync_all()
    }
    fn set_len(&self, len: u64) -> io::Result<()> {
        self.f.set_len(len)
    }
    fn len(&self) -> io::Result<u64> {
        self.f.len()
    }
    fn try_lock_exclusive(&self) -> io::Result<bool> {
        self.f.try_lock_exclusive()
    }
}

/// Restarts `w`'s tree over a [`Counting`] view of its file system.
fn counted(w: &mut World) -> Gauge {
    w.files = None;
    let open = Gauge::default();
    let fs = Arc::new(Counting {
        inner: Arc::clone(&w.fs),
        open: Arc::clone(&open),
    });
    w.tick();
    let (files, _) = TreeFiles::start(
        fs,
        &w.dir,
        super::tests::id(),
        super::Opening {
            mark: w.synced,
            fresh: w.log.is_empty(),
            wall: w.wall,
            now: w.now,
            reset_after: None,
            lost: &crate::left_out::LeftOut::default(),
            released: false,
        },
        |_| false,
    )
    .expect("a start");
    w.files = Some(files.with_grace(w.grace));
    open
}

#[test]
fn a_checkpoint_of_400_days_holds_at_most_64_files_open_writing_or_reading_parts() {
    let mut w = World::new();
    let open = counted(&mut w);
    for minute in [7, 22, 37] {
        let facts: Vec<_> = (0..400)
            .map(|d| (0, d * DAY + minute * MINUTE, Some(1.0)))
            .collect();
        w.append(&facts);
        w.sync();
        open.1
            .store(open.0.load(Ordering::SeqCst), Ordering::SeqCst);
        w.checkpoint().expect("a checkpoint");
        let high = open.1.load(Ordering::SeqCst);
        assert!(
            high <= 64,
            "{high} files open at once, facts at minute {minute}"
        );
        if minute == 7 {
            while merge(&mut w, 20).expect("the merges") > 0 {}
        }
    }
    assert!(w.files.as_ref().unwrap().root().parts.len() >= 800);
}
