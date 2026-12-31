//! A stretch by the sealed segments it reaches into (Q-13735, Q-13736): a reader passes over a tree more than
//! `SEGMENTS_MAX` behind, and answers the same.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use kvik_log::fs::Fs;
use kvik_log::store::LOG_DIR;
use kvik_log::writer::Position as LogPos;

use super::job::{HAND_STEPPED_AT_OPEN, INTERVAL};
use super::read::SEGMENTS_MAX;
use super::rebuild_tests::newest_root;
use super::tests::later;
use crate::durable::read::chunk_rig::{ChunkRig, T0};
use crate::durable::read::chunk_source::tail::Opens;
use crate::durable::reader::DurableReader;
use crate::durable::{buckets_of, windows};
use crate::read::{Aggregate, CalendarWindow, Resolution, Window};
use crate::time::{TimeRange, Timestamp};

const MIN: i64 = 60_000_000_000;
const DAY: i64 = 1_440 * MIN;

fn synced(rig: &ChunkRig) -> LogPos {
    rig.w.log().as_ref().unwrap().sync_mark().unwrap()
}

/// Steps the job a second at a time, at most `n` times, until a root's K passes `k`.
fn checkpoint_past(rig: &ChunkRig, k: LogPos, n: u32) -> bool {
    let j = rig.w.tree.clone().unwrap();
    (0..n).any(|_| {
        j.step(synced(rig), later(Duration::from_secs(1)), false);
        newest_root(&rig.fs, &rig.dir).checkpoint > k
    })
}

/// Four days of two series under a tree whose job only the test steps, its checkpoint in the segment in use, and
/// `sealed` segments sealed since, each with late facts above K, below one in use that holds some too.
fn behind(name: &str, sealed: u64) -> ChunkRig {
    HAND_STEPPED_AT_OPEN.set(true);
    let rig = ChunkRig::new(name, 2);
    HAND_STEPPED_AT_OPEN.set(false);
    let j = rig.w.tree.clone().unwrap();
    j.step(synced(&rig), later(Duration::ZERO), false);
    let rows: Vec<(usize, i64, f64)> = (0..4 * 288)
        .flat_map(|i| [0, 1].map(|s| (s, i * 5 * MIN - 4 * DAY, (i % 97) as f64)))
        .collect();
    rig.emit(&rows);
    // Past the quarter-hour's 20 s, so the interval checkpoint after this one is most of an interval away.
    rig.clock.advance(Duration::from_secs(30));
    rig.w.reader().unwrap();
    later(2 * INTERVAL);
    assert!(checkpoint_past(&rig, LogPos::default(), 10_000));
    for _ in 0..10_000 {
        if j.in_hand().is_none() && !j.merging() {
            break;
        }
        j.step(synced(&rig), later(Duration::from_secs(1)), false);
    }
    assert_eq!(newest_root(&rig.fs, &rig.dir).checkpoint, synced(&rig));
    rig.emit(&[(0, -7, 0.5)]);
    seal(&rig, 0, sealed);
    rig
}

/// Seals segments `from` to `to`, a late fact in each, and leaves a fact in the segment in use.
fn seal(rig: &ChunkRig, from: u64, to: u64) {
    for i in from as i64..to as i64 {
        rig.seal_then(&[(0, -(i * 61 + 3) * MIN, 1_000.0 + i as f64)]);
        // The batch that brings a seal is in either segment.
        rig.emit(&[(1, -(i * 59 + 4) * MIN, -(i as f64))]);
    }
}

fn reader_on(rig: &ChunkRig, fs: Arc<dyn Fs>) -> Arc<DurableReader> {
    let mut env = rig.config.env.clone();
    env.fs = fs;
    let hour = Duration::from_secs(3_600);
    Arc::new(DurableReader::open(&rig.dir, &env, hour, hour).unwrap())
}

/// Charts, windows and calendar results of `r`, one line each.
fn answers(r: &Arc<DurableReader>, rig: &ChunkRig) -> Vec<String> {
    let range = TimeRange::new(Timestamp(T0 - 5 * DAY), Timestamp(T0 + DAY));
    let odd = TimeRange::new(Timestamp(T0 - 3 * DAY + 7 * MIN), Timestamp(T0 - 11 * MIN));
    let charts = [15, 1_440].map(|m| {
        let step = Resolution::Step(Duration::from_secs(m * 60));
        format!("{:?}", buckets_of(r, &rig.ids, range, step).unwrap())
    });
    let calendar = |k| Window::Calendar {
        window: CalendarWindow::Day(k),
        zone: None,
    };
    let windows = [Window::Absolute(odd), calendar(-3), calendar(-4)];
    let mut out = Vec::from(charts);
    for w in &windows {
        for agg in [Aggregate::Avg, Aggregate::Max, Aggregate::Count] {
            let got = windows::window_of(r, &rig.ids, w, &agg).unwrap();
            out.push(format!("{w:?} {agg:?} {got:?}"));
        }
    }
    out
}

/// Whether the tree served `r`'s answers, which equal those from facts.
fn served(r: &Arc<DurableReader>, rig: &ChunkRig) -> bool {
    r.no_tree.store(true, Ordering::Relaxed);
    let want = answers(r, rig);
    r.no_tree.store(false, Ordering::Relaxed);
    let before = r.tree_counts().served;
    assert_eq!(answers(r, rig), want);
    r.tree_counts().served > before
}

#[test]
fn a_tree_64_sealed_segments_behind_is_read_and_one_65_behind_is_not() {
    let rig = behind("segments-64", SEGMENTS_MAX);
    let live = reader_on(&rig, Arc::new(rig.fs.clone()));
    assert!(served(&live, &rig));
    seal(&rig, SEGMENTS_MAX, SEGMENTS_MAX + 1);
    assert!(!served(&live, &rig), "a reader that held its stretch");
    let cold = reader_on(&rig, Arc::new(rig.fs.clone()));
    assert!(!served(&cold, &rig), "a new reader");
    rig.w.shutdown().unwrap();
}

/// The files of the log opened since the last call.
fn opened(fs: &Opens, rig: &ChunkRig) -> Vec<PathBuf> {
    let log = rig.dir.join(LOG_DIR);
    std::mem::take(&mut *fs.opened.lock().unwrap())
        .into_iter()
        .filter(|(p, _)| p.starts_with(&log))
        .flat_map(|(p, n)| vec![p; n as usize])
        .collect()
}

#[test]
fn a_stretch_held_for_the_same_cut_opens_no_file_of_the_log() {
    let rig = behind("segments-held", 2);
    let fs = Opens::new(rig.fs.clone());
    let r = reader_on(&rig, Arc::new(fs.clone()));
    let v = r.snapshot().unwrap();
    opened(&fs, &rig);
    assert!(r.tree_at(&v).is_some());
    assert!(!opened(&fs, &rig).is_empty(), "the stretch is read once");
    assert!(r.tree_at(&v).is_some());
    assert_eq!(opened(&fs, &rig), Vec::<PathBuf>::new());
    rig.w.shutdown().unwrap();
}

#[test]
fn a_passed_over_tree_opens_no_segment_above_its_checkpoint_but_one_header() {
    let rig = behind("segments-opens", SEGMENTS_MAX + 1);
    let fs = Opens::new(rig.fs.clone());
    let r = reader_on(&rig, Arc::new(fs.clone()));
    let v = r.snapshot().unwrap();
    opened(&fs, &rig);
    assert!(r.tree_at(&v).is_none());
    let first = opened(&fs, &rig);
    let segments = first.iter().filter(|p| p.extension().is_some()).count();
    assert_eq!((segments, first.len()), (1, 2), "and the mark: {first:?}");
    rig.emit(&[(0, -9, 0.25)]);
    let v = r.snapshot().unwrap();
    opened(&fs, &rig);
    assert!(r.tree_at(&v).is_none());
    assert_eq!(
        opened(&fs, &rig),
        Vec::<PathBuf>::new(),
        "K is known to be too far"
    );
    rig.w.shutdown().unwrap();
}

#[test]
fn a_new_root_ends_the_refusal_and_the_seals_alone_make_its_checkpoint_due() {
    let rig = behind("segments-again", SEGMENTS_MAX + 1);
    let r = reader_on(&rig, Arc::new(rig.fs.clone()));
    assert!(!served(&r, &rig));
    let k = newest_root(&rig.fs, &rig.dir).checkpoint;
    assert!(checkpoint_past(&rig, k, 180), "well before the interval");
    assert!(served(&r, &rig));
    rig.w.shutdown().unwrap();
}
