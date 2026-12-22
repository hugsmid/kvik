//! A tree checkpointed before a start recorded a loss at or below its K (`spec.md` §5.6, Q-12906): its nodes may hold
//! facts the loss took, so no read is answered from it and the job discards it.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use kvik_log::directory::Family;
use kvik_log::fs::Fs;
use kvik_log::reader::{LogReader, ReadEvent, ReaderConfig};
use kvik_tree::root::Root;

use super::job::HAND_STEPPED_AT_OPEN;
use super::rebuild_tests::{covers_everything, newest_root};
use super::tests::{Store, later};
use crate::config::{CompactionConfig, LogConfig, StoreConfig};
use crate::durable::reader::DurableReader;
use crate::durable::windows::nodes::NODES_USED;
use crate::durable::{Writer, buckets_of, windows};
use crate::env::{Env, FixedBootId};
use crate::read::{Aggregate, CalendarPeriod, CalendarWindow, Resolution, Window};
use crate::time::{LocalDate, Span, TimeRange};
use crate::types::Intent;

const HOUR: Duration = Duration::from_secs(3_600);

/// The start that meets the damage: after a reboot it also resets the mark, so the root is served only once it is
/// republished under the new stamp (Q-12457); on the same boot the stamp stays and the root fits as it is.
#[derive(Clone, Copy, Debug)]
enum Start {
    Rebooted,
    SameBoot,
}

const STARTS: [Start; 2] = [Start::Rebooted, Start::SameBoot];

fn env(st: &Store, boot: u8) -> Env {
    let mut env = Env::test(st.clock.clone());
    env.fs = Arc::new(st.fs.clone());
    env.background_timers = false;
    env.boot = Arc::new(FixedBootId::new(Some([boot; 16])));
    env
}

/// Opens the store over the damage, its tree job not stepped. The series directories go, as a start or a reader
/// seeded above the damage would not meet it (Q-1002).
fn meet(st: &mut Store, how: Start) {
    let store = kvik_log::directory::generations(&st.fs, &st.dir, Family::Series);
    for (_, p) in store {
        st.fs.remove_file(&p).unwrap();
    }
    let boot = match how {
        Start::Rebooted => {
            st.fs.power_loss();
            2
        }
        Start::SameBoot => 1,
    };
    st.w = open(st, boot);
    assert_eq!(recorded(&st.w), 1, "{how:?}: the start records the loss");
}

/// Compaction is off, as a compacted copy would outlive the damaged batch (Q-10445).
fn open(st: &Store, boot: u8) -> Arc<Writer> {
    let config = StoreConfig::new(&st.dir, "Etc/UTC")
        .compaction(CompactionConfig::default().enabled(false))
        .log(LogConfig {
            segment_size: 16 << 20,
            ..LogConfig::default()
        })
        .env(env(st, boot));
    HAND_STEPPED_AT_OPEN.set(true);
    let w = Writer::open(&config);
    HAND_STEPPED_AT_OPEN.set(false);
    w.unwrap()
}

fn recorded(w: &Writer) -> usize {
    let r = w.reader().unwrap();
    let v = r.snapshot().unwrap();
    let n = v.lost_ranges().len();
    r.end(v).unwrap();
    n
}

fn step(st: &Store, by: Duration) {
    let job = st.w.tree.clone().unwrap();
    job.step(st.synced(), later(by), false);
    assert_eq!(job.behind(), None);
}

fn reader(st: &Store) -> Arc<DurableReader> {
    Arc::new(DurableReader::open(&st.dir, &env(st, 1), HOUR, HOUR).unwrap())
}

/// Damages the last batch of facts but one in the log.
fn damage(st: &Store) {
    let mut log = LogReader::open(ReaderConfig::new(
        &st.dir,
        Arc::new(st.fs.clone()),
        Arc::new(kvik_log::writer::SystemClock::default()),
        Some([1; 16]),
        [0xac; 16],
    ))
    .unwrap();
    let events = log.refresh().unwrap().events;
    let _ = log.close();
    let (file_id, offset) = events
        .iter()
        .filter_map(|e| match e {
            ReadEvent::Batch(b) => Some(b),
            _ => None,
        })
        .filter(|b| {
            let items = &b.content.items;
            items
                .iter()
                .any(|i| matches!(i, kvik_log::content::Item::Fact(_)))
        })
        .nth_back(1)
        .map(|b| (b.file_id, b.offset))
        .expect("a batch of facts");
    let segment = st
        .fs
        .paths()
        .into_iter()
        .find(|p| {
            p.starts_with(st.dir.join("log"))
                && p.to_string_lossy().contains(&format!("{file_id:016x}"))
        })
        .unwrap();
    st.fs.poke(&segment, offset as usize + 40, b"XXXXXXXX");
}

/// Each read of the day, first from `r` as it stands, then with the tree out of its way; and the nodes the first used.
fn day(st: &Store, r: &Arc<DurableReader>) -> (Vec<String>, Vec<String>, u64) {
    let now = st.clock.wall();
    let range = TimeRange::new(now + Span::from_secs(-10 * 3_600), now);
    let today = Window::calendar(CalendarWindow::Period(CalendarPeriod::Day(LocalDate::new(
        2026, 1, 5,
    ))));
    let all = || {
        let mut out: Vec<String> = [Aggregate::Count, Aggregate::Last, Aggregate::Max]
            .iter()
            .map(|a| format!("{:?}", windows::window_of(r, &[st.id], &today, a)))
            .collect();
        for step in [900, 3_600] {
            let step = Resolution::Step(Duration::from_secs(step));
            out.push(format!("{:?}", buckets_of(r, &[st.id], range, step)));
        }
        out
    };
    let before = NODES_USED.get();
    let got = all();
    let used = NODES_USED.get() - before;
    r.no_tree.store(true, Ordering::Relaxed);
    let want = all();
    r.no_tree.store(false, Ordering::Relaxed);
    (got, want, used)
}

fn root(st: &Store) -> Root {
    newest_root(&st.fs, &st.dir)
}

/// A shut store whose tree holds every fact and is served, a batch with the day's greatest values then damaged in the
/// log. Gives the root and the day's reads before the damage.
fn damaged(name: &str) -> (Store, Root, Vec<String>) {
    let mut st = Store::new_hand(name);
    let readings: Vec<(u64, Option<f64>)> = (1..=100)
        .map(|k| (7 * 3_600 + k * 60, Some(k as f64)))
        .collect();
    st.emit(Intent::Normal, &readings);
    st.emit(
        Intent::Normal,
        &[(4 * 3_600, Some(900.0)), (3 * 3_600, Some(1_000.0))],
    );
    st.emit(Intent::Normal, &[(2 * 3_600, Some(5.0))]);
    st.stop();
    let tree = root(&st);
    assert!(covers_everything(&tree));
    let (got, want, used) = day(&st, &reader(&st));
    assert!(used > 0, "the tree serves the day before the damage");
    assert_eq!(got, want);
    damage(&st);
    (st, tree, got)
}

/// The reads of `r` equal the facts', which are no longer `before`.
fn assert_facts(st: &Store, r: &Arc<DurableReader>, before: &[String], at: &str) {
    let (got, want, _) = day(st, r);
    assert_ne!(want, before, "{at}: the facts no longer hold the batch");
    assert_eq!(got, want, "{at}");
}

#[test]
fn a_window_after_a_start_that_records_a_loss_gives_what_the_facts_give() {
    for how in STARTS {
        let (mut st, _, before) = damaged(&format!("loss-window-{how:?}"));
        meet(&mut st, how);
        let held = reader(&st);
        let check = |r: &Arc<DurableReader>, at: &str| {
            assert_facts(&st, r, &before, &format!("{how:?}, {at}"));
        };
        check(&held, "before the job's first step");
        step(&st, Duration::ZERO);
        check(&held, "after it");
        check(&reader(&st), "a reader opened after it");
        check(&st.w.reader().unwrap(), "the store's own reader");
        st.w.shutdown().unwrap();
    }
}

#[test]
fn a_reader_holding_the_root_from_before_the_loss_takes_facts_once_the_start_records_it() {
    let (mut st, tree, before) = damaged("loss-held");
    meet(&mut st, Start::SameBoot);
    let r = reader(&st);
    r.set_tree_list_every(HOUR);
    r.hold_tree_root(tree);
    assert_facts(&st, &r, &before, "within the listing interval");
    st.w.shutdown().unwrap();
}

#[test]
fn the_tree_is_discarded_at_the_start_that_records_a_loss_below_its_checkpoint() {
    for how in STARTS {
        let (mut st, tree, _) = damaged(&format!("loss-discard-{how:?}"));
        meet(&mut st, how);
        step(&st, Duration::ZERO);
        let now = root(&st);
        assert!(now.floor > tree.seq, "{how:?}: the floor is {}", now.floor);
        assert!(now.parts.is_empty() && now.covered.is_empty(), "{how:?}");
        assert_eq!((tree.lost, now.lost), (0, 1), "{how:?}");
        st.w.shutdown().unwrap();
    }
}

/// Not after a reboot: the second start would refuse the root for its stamp (Q-12526).
#[test]
fn a_loss_recorded_by_a_start_that_stopped_before_the_tree_began_discards_it_at_the_next_start() {
    let (mut st, tree, before) = damaged("loss-late");
    meet(&mut st, Start::SameBoot);
    assert!(!st.w.tree.as_ref().unwrap().started());
    st.w.shutdown().unwrap();
    assert_eq!(root(&st), tree, "no tree began");
    st.w = open(&st, 1);
    assert_facts(&st, &reader(&st), &before, "the second start");
    step(&st, Duration::ZERO);
    let now = root(&st);
    assert!(now.floor > tree.seq && now.covered.is_empty(), "{now:?}");
    assert_facts(&st, &reader(&st), &before, "after the discard");
    st.w.shutdown().unwrap();
}

#[test]
fn a_tree_rebuilt_after_a_recorded_loss_is_kept_by_the_next_start() {
    for how in STARTS {
        let (mut st, _, before) = damaged(&format!("loss-rebuilt-{how:?}"));
        meet(&mut st, how);
        st.w.reader().unwrap();
        st.w.settle_store().unwrap();
        let rebuilt = root(&st);
        assert!(covers_everything(&rebuilt), "{how:?}: {rebuilt:?}");
        st.stop();
        for boot in [1, 2] {
            st.w = open(&st, boot);
            step(&st, Duration::ZERO);
            let at = format!("{how:?}, boot {boot}");
            assert_eq!(root(&st).floor, rebuilt.floor, "{at}: kept");
            let (got, want, used) = day(&st, &reader(&st));
            assert!(used > 0, "{at}: the rebuilt tree serves");
            assert_eq!(got, want, "{at}");
            assert_ne!(got, before, "{at}");
            st.w.shutdown().unwrap();
        }
    }
}
