//! What reads through the tree show of a loss a start found.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use kvik_log::content::Item;
use kvik_log::reader::{LogReader, ReadEvent, ReaderConfig as LogReaderConfig};

use super::job::HAND_STEPPED_AT_OPEN;
use super::tests::{Store, later, open_with, tree_state};
use crate::durable::reader::DurableReader;
use crate::durable::window;
use crate::env::Env;
use crate::read::{Aggregate, CalendarWindow, Window};
use crate::types::Intent;

const DAY: Duration = Duration::from_secs(86_400);
const HOUR: Duration = Duration::from_secs(3_600);

/// Overwrites part of the `n`th batch that holds a fact.
fn damage_facts(st: &Store, n: usize) {
    let mut log = LogReader::open(LogReaderConfig::new(
        &st.dir,
        Arc::new(st.fs.clone()),
        Arc::new(kvik_log::writer::SystemClock::default()),
        None,
        [0xac; 16],
    ))
    .unwrap();
    let u = log.refresh().unwrap();
    let _ = log.close();
    let (file, at) = u
        .events
        .iter()
        .filter_map(|e| match e {
            ReadEvent::Batch(b) if b.content.items.iter().any(|i| matches!(i, Item::Fact(_))) => {
                Some((b.file_id, b.offset as usize))
            }
            _ => None,
        })
        .nth(n)
        .expect("a batch of facts");
    let segment = st
        .fs
        .paths()
        .into_iter()
        .find(|p| {
            p.starts_with(st.dir.join("log"))
                && p.to_string_lossy().contains(&format!("{file:016x}"))
        })
        .expect("the batch's segment");
    st.fs.poke(&segment, at + 40, b"XXXXXXXX");
}

#[test]
fn a_loss_a_start_records_leaves_no_root_holding_its_facts_once_the_open_returns() {
    let mut st = Store::new_hand("lost-before-step");
    st.emit(Intent::Normal, &[(3_600, Some(1.0)), (7_200, Some(2.0))]);
    st.clock.advance(2 * DAY);
    st.emit(Intent::Normal, &[(10, Some(3.0))]);
    st.stop();
    let (root, _) = tree_state(&st.fs, &st.dir);
    assert!(!root.parts.is_empty(), "the tree holds the readings");
    damage_facts(&st, 0);
    HAND_STEPPED_AT_OPEN.set(true);
    st.w = open_with(&st.fs, &st.clock, &st.dir, true);
    HAND_STEPPED_AT_OPEN.set(false);

    let mut env = Env::test(st.clock.clone());
    env.fs = Arc::new(st.fs.clone());
    let r = Arc::new(DurableReader::open(&st.dir, &env, HOUR, HOUR).unwrap());
    let w = Window::calendar(CalendarWindow::Day(-2));
    let count = |tree: bool| {
        r.no_tree.store(!tree, Ordering::Relaxed);
        format!("{:?}", window(&r, st.id, &w, &Aggregate::Count))
    };
    let facts = count(false);
    assert!(facts.contains("count: 0"), "the readings are lost: {facts}");
    assert_eq!(count(true), facts);
    st.w.shutdown().unwrap();
}

/// The loss is above the kept root's K, so the root never held it and later checkpoints keep the tree.
#[test]
fn a_loss_above_the_kept_roots_k_never_discards_the_tree() {
    let mut st = Store::new_hand("lost-above-k");
    st.emit(Intent::Normal, &[(3_600, Some(1.0)), (7_200, Some(2.0))]);
    st.stop();
    let (kept, _) = tree_state(&st.fs, &st.dir);
    assert!(!kept.parts.is_empty(), "the tree holds the readings");
    st.w = open_with(&st.fs, &st.clock, &st.dir, false);
    st.emit(Intent::Normal, &[(1_800, Some(3.0))]);
    st.w.shutdown().unwrap();
    damage_facts(&st, 1);
    st.reopen();
    assert!(!st.w.latch.found().is_empty(), "the start found the loss");
    st.read_now();
    for i in 0..3 {
        st.emit(Intent::Normal, &[(60 - i, Some(4.0))]);
        let job = st.w.tree.clone().unwrap();
        job.step(st.synced(), later(2 * HOUR), false);
        assert_eq!(job.behind(), None);
        st.read_now();
    }
    let (after, _) = tree_state(&st.fs, &st.dir);
    assert!(after.seq > kept.seq + 1, "checkpoints ran");
    assert_eq!(after.floor, kept.floor, "nothing was discarded");
    st.w.shutdown().unwrap();
}

#[test]
fn a_loss_an_earlier_start_recorded_keeps_the_tree_built_since() {
    let mut st = Store::new_hand("lost-recorded-before");
    st.emit(Intent::Normal, &[(3_600, Some(1.0)), (7_200, Some(2.0))]);
    st.stop();
    damage_facts(&st, 0);
    st.reopen();
    st.emit(Intent::Normal, &[(60, Some(3.0))]);
    st.stop();
    let (built, _) = tree_state(&st.fs, &st.dir);
    assert!(built.floor > 0, "the first start discarded the tree");
    st.reopen();
    assert!(
        !st.w.latch.found().is_empty(),
        "the start met the loss again"
    );
    st.stop();
    let (kept, _) = tree_state(&st.fs, &st.dir);
    assert_eq!(kept.floor, built.floor, "the next start keeps the tree");
}
