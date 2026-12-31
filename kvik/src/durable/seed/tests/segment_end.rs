//! Damage to the last batch of a sealed segment of the generation in use, which no batch follows in its segment
//! (Q-937).

use std::path::Path;

use super::world::*;
use crate::Store;
use crate::durable::scan::ScanOrder;
use crate::env::Env;
use crate::health::{LossKind, LossReport};

/// The readable batches of the log, in order: segment and last position.
fn batches(env: &Env, dir: &Path) -> Vec<(u64, u64)> {
    let mut log = reader(env, dir);
    let u = log.refresh().unwrap();
    let _ = log.close();
    u.events
        .iter()
        .filter_map(|e| match e {
            kvik_log::reader::ReadEvent::Batch(b) => Some((b.file_id, b.last.sequence)),
            _ => None,
        })
        .collect()
}

/// Damages the batch that ends at `last`, a batch of facts.
fn damage_at(w: &World, last: u64) {
    // The log holds the definitions first, a batch each, and then batches of facts only.
    let all = batches(&w.env, &w.dir);
    let k = all.iter().position(|b| b.1 == last).unwrap();
    let hit = damage(&w.fs, &w.env, &w.dir, k - SERIES as usize);
    assert!(!hit.is_empty());
    assert!(batches(&w.env, &w.dir).iter().all(|b| b.1 != last));
}

fn emit(w: &mut World, v: u8) {
    w.step(&Step::Emit(vec![(2, 2, v, v % 4, false)], false));
}

/// A store shut cleanly with a sealed segment, whose last batch ends at the position returned, and four batches of
/// facts at least after it.
fn with_a_sealed_segment() -> (World, u64) {
    let mut w = World::new();
    emit(&mut w, 1);
    w.step(&Step::Seal);
    for v in 2..7 {
        emit(&mut w, v);
    }
    w.shut();
    let all = batches(&w.env, &w.dir);
    let (first, _) = all[0];
    let end = all.iter().filter(|b| b.0 == first).map(|b| b.1).max();
    let end = end.unwrap();
    assert!(end > u64::from(SERIES) && all.last().unwrap().1 >= end + 4);
    (w, end)
}

/// [`with_a_sealed_segment`], that last batch then damaged.
fn damaged_at_a_segments_end() -> (World, u64) {
    let (w, end) = with_a_sealed_segment();
    damage_at(&w, end);
    (w, end)
}

fn data_lost(store: &Store) -> Vec<LossReport> {
    let all = store.losses().into_iter();
    all.filter(|l| l.kind == LossKind::DataLost).collect()
}

fn ranges(losses: &[LossReport]) -> Vec<(u64, u64)> {
    let at = |p: Option<crate::types::Position>| p.unwrap().sequence;
    losses.iter().map(|l| (at(l.first), at(l.last))).collect()
}

#[test]
fn damage_to_the_last_batch_of_a_sealed_segment_loses_only_that_batch() {
    let (mut w, end) = damaged_at_a_segments_end();
    w.reopen();
    w.store().writer().unwrap().wait_scan();
    assert_eq!(ranges(&data_lost(w.store())), [(end, end)]);
    w.shut();
}

/// The losses of the sealed segment's end and of a later batch, which a start records, stay two, wherever the seed
/// stands: from the whole log one report ran over both, and a seeded start then reported the recorded one alone.
#[test]
fn a_loss_at_a_sealed_segments_end_and_a_recorded_one_after_it_are_reported_by_every_start() {
    let (mut w, end) = damaged_at_a_segments_end();
    let last = batches(&w.env, &w.dir).last().unwrap().1;
    damage_at(&w, last - 1);
    w.reopen();
    w.kill();
    let start = |k: usize| {
        write_directory(&w.env, &w.dir, k);
        for order in [ScanOrder::Background, ScanOrder::BeforeOpen] {
            compare_on(&w, order, &[(1, 2, 5, 1, false)], 30)
                .unwrap_or_else(|e| panic!("seed {k}, {order:?}: {e}"));
        }
    };
    let kept = batches(&w.env, &w.dir)
        .iter()
        .filter(|b| b.1 < last - 1)
        .count();
    for k in 0..kept {
        start(k);
    }
    w.reopen();
    w.store().writer().unwrap().wait_scan();
    let lost = data_lost(w.store());
    assert_eq!(ranges(&lost), [(end, end), (last - 1, last - 1)]);
    assert_eq!(
        lost.iter().map(|l| l.recorded).collect::<Vec<_>>(),
        [false, true]
    );
    w.shut();
}

/// The scan below a seed stops at the seed's batch, so it meets no batch after that one when it is damaged.
#[test]
fn a_seed_on_the_damaged_last_batch_of_its_segment_loses_only_that_batch() {
    let (w, end) = with_a_sealed_segment();
    let all = batches(&w.env, &w.dir);
    let k = all.iter().position(|b| b.1 == end).unwrap();
    write_directory(&w.env, &w.dir, k);
    damage_at(&w, end);
    for order in [ScanOrder::Background, ScanOrder::BeforeOpen] {
        let r = compare_on(&w, order, &[(1, 2, 5, 1, false)], 30)
            .unwrap_or_else(|e| panic!("{order:?}: {e}"));
        assert!(!r.seeded, "{order:?}");
        assert_eq!(r.found_before, order == ScanOrder::BeforeOpen, "{order:?}");
    }
}
