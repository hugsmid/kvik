//! Which roots a tree read holds and when it takes a newer one.

use super::super::tests::{open_hand_marked, open_hand_rebooted};
use super::*;
use crate::config::MarkSync;
use kvik_log::writer::Position;

#[test]
fn repeated_reads_with_no_new_root_decode_the_root_once() {
    let mut rig = Rig::new_in("root-once", false, QUARTERS_ONLY);
    let first: Vec<(i64, u8)> = (0..300i64).map(|k| (k * 83 * S, k as u8)).collect();
    history(&mut rig, &first, &[], false);
    let r = rig.reader();
    assert!(assert_t7_on(&r, &rig, &ranges(rig.now())) > 0);
    let after_first = r.tree_counts();
    assert!(after_first.served > 1);
    assert_eq!(after_first.decoded, 1);
    assert_t7_on(&r, &rig, &ranges(rig.now()));
    assert_eq!(r.tree_counts().decoded, 1);
}

#[test]
fn a_newly_published_root_is_read_at_the_next_cut() {
    let mut rig = Rig::new_in("root-new", false, QUARTERS_ONLY);
    let first: Vec<(i64, u8)> = (0..300i64).map(|k| (k * 83 * S, k as u8)).collect();
    history(&mut rig, &first, &[], false);
    let r = rig.reader();
    assert!(assert_t7_on(&r, &rig, &ranges(rig.now())) > 0);
    let old = rig.newest_root();
    assert_eq!(r.tree_counts().root_seq, Some(old.seq));
    rig.publish(old.clone());
    assert_t7_on(&r, &rig, &ranges(rig.now()));
    let c = r.tree_counts();
    assert_eq!(c.root_seq, Some(old.seq + 1));
    assert_eq!(c.decoded, 2);
}

#[test]
fn a_held_root_that_fits_is_served_without_listing_until_list_every_has_passed() {
    let mut rig = Rig::new_in("root-list-every", false, QUARTERS_ONLY);
    let first: Vec<(i64, u8)> = (0..300i64).map(|k| (k * 83 * S, k as u8)).collect();
    history(&mut rig, &first, &[], false);
    let r = rig.reader();
    r.set_tree_list_every(std::time::Duration::from_secs(3_600));
    assert!(assert_t7_on(&r, &rig, &ranges(rig.now())) > 0);
    let old = rig.newest_root();
    rig.publish(old.clone());
    assert_t7_on(&r, &rig, &ranges(rig.now()));
    let c = r.tree_counts();
    assert_eq!(c.root_seq, Some(old.seq));
    assert_eq!(c.decoded, 1);
    r.set_tree_list_every(std::time::Duration::ZERO);
    assert_t7_on(&r, &rig, &ranges(rig.now()));
    assert_eq!(r.tree_counts().root_seq, Some(old.seq + 1));
}

#[test]
fn a_held_root_that_does_not_fit_the_cut_is_replaced_by_the_one_that_does() {
    let mut rig = Rig::new_in("root-held-unfit", false, QUARTERS_ONLY);
    let first: Vec<(i64, u8)> = (0..300i64).map(|k| (k * 83 * S, k as u8)).collect();
    history(&mut rig, &first, &[], false);
    let r = rig.reader();
    r.set_tree_list_every(std::time::Duration::from_secs(3_600));
    assert!(assert_t7_on(&r, &rig, &ranges(rig.now())) > 0);
    let fit = rig.newest_root();
    let mut other_stamp = fit.clone();
    other_stamp.seq += 5;
    other_stamp.reset.nonce ^= 1;
    r.hold_tree_root(other_stamp);
    assert_t7_on(&r, &rig, &ranges(rig.now()));
    assert_eq!(r.tree_counts().root_seq, Some(fit.seq));
}

#[test]
fn the_writers_reader_serves_the_rebuilt_root_once_rebuild_returns_while_holding_its_root() {
    let mut rig = Rig::new_in("root-rebuild", false, QUARTERS_ONLY);
    let first: Vec<(i64, u8)> = (0..300i64).map(|k| (k * 83 * S, k as u8)).collect();
    history(&mut rig, &first, &[], false);
    let r = rig.reader();
    r.set_tree_list_every(std::time::Duration::from_secs(3_600));
    assert!(assert_t7_on(&r, &rig, &ranges(rig.now())) > 0);
    let before = rig.newest_root().seq;
    rig.w.rebuild_derived().unwrap();
    let rebuilt = rig.newest_root().seq;
    assert!(rebuilt > before);
    assert_t7_on(&r, &rig, &ranges(rig.now()));
    assert_eq!(r.tree_counts().root_seq, Some(rebuilt));
}

#[test]
fn a_read_during_the_rebuild_does_not_keep_the_old_root_once_rebuild_returns() {
    let mut rig = Rig::new_in("root-rebuild-mid", false, QUARTERS_ONLY);
    let first: Vec<(i64, u8)> = (0..300i64).map(|k| (k * 83 * S, k as u8)).collect();
    history(&mut rig, &first, &[], false);
    let r = rig.reader();
    r.set_tree_list_every(std::time::Duration::from_secs(3_600));
    assert!(assert_t7_on(&r, &rig, &ranges(rig.now())) > 0);
    let before = rig.newest_root().seq;
    let gate =
        crate::durable::pause::Gate::new(&rig.dir, crate::durable::pause::Point::SettleBatch);
    let w = rig.w.clone();
    let t = std::thread::spawn(move || w.rebuild_derived());
    gate.reached();
    assert_t7_on(&r, &rig, &ranges(rig.now()));
    gate.release();
    t.join().unwrap().unwrap();
    let rebuilt = rig.newest_root().seq;
    assert!(rebuilt > before);
    assert_t7_on(&r, &rig, &ranges(rig.now()));
    assert_eq!(r.tree_counts().root_seq, Some(rebuilt));
}

#[test]
fn the_writers_reader_serves_the_rebuilt_root_once_settle_ends_a_rebuild_owed_from_start() {
    let mut rig = Rig::new_in("root-settle-owed", true, QUARTERS_ONLY);
    let first: Vec<(i64, u8)> = (0..300i64).map(|k| (k * 83 * S, k as u8)).collect();
    history(&mut rig, &first, &[], false);
    rig.w.reader().unwrap().with_latest(|_| Ok(())).unwrap();
    rig.w.shutdown().unwrap();
    let f = rig
        .fs
        .open(&rig.dir.join("REBUILD"), OpenMode::CreateNew)
        .unwrap();
    f.write_at(b"0 0\n", 0).unwrap();
    drop(f);
    rig.w = open_hand(&rig.fs, &rig.clock, &rig.dir);
    let r = rig.reader();
    r.set_tree_list_every(std::time::Duration::from_secs(3_600));
    assert_t7_on(&r, &rig, &ranges(rig.now()));
    rig.w.settle_store().unwrap();
    let rebuilt = rig.newest_root().seq;
    assert_t7_on(&r, &rig, &ranges(rig.now()));
    assert_eq!(r.tree_counts().root_seq, Some(rebuilt));
}

/// Emits after a checkpoint, lets a reader take the facts, and loses the page cache with the mark below them. Returns
/// the rig opened again, the reader, the last position it had read, and the newest root before and after.
fn reset_under_a_reader(
    name: &str,
    reboot: bool,
) -> (Rig, Arc<DurableReader>, Position, [Root; 2]) {
    let mut rig = Rig::new_hand(name);
    let first: Vec<(i64, u8)> = (0..300i64).map(|k| (k * 83 * S, k as u8)).collect();
    rig.emit(Intent::Normal, &first);
    rig.checkpoint();
    rig.w.shutdown().unwrap();
    // The mark timer runs on real time: a mark synced before the crash leaves nothing to reset.
    let never = MarkSync::Interval(Duration::from_secs(3_600));
    rig.w = open_hand_marked(&rig.fs, &rig.clock, &rig.dir, never);
    let above: Vec<(i64, u8)> = (0..5).map(|k| (HOUR + k * 16 * MIN + S, 7)).collect();
    rig.emit(Intent::Normal, &above);
    let r = reader_of(&rig);
    assert!(assert_t7_on(&r, &rig, &ranges(rig.now())) > 0);
    let before = rig.newest_root();
    let seen = r.with_latest(|v| Ok(v.state().durable)).unwrap();
    let synced = rig.w.log().as_ref().unwrap().stats().mark_synced;
    assert!(synced < seen, "the readings lie above the synced mark");

    rig.fs.crash_after(0);
    let _ = rig.w.shutdown();
    rig.fs.power_loss();
    rig.w = if reboot {
        open_hand_rebooted(&rig.fs, &rig.clock, &rig.dir)
    } else {
        open_hand(&rig.fs, &rig.clock, &rig.dir)
    };
    let after = rig.newest_root();
    assert_ne!(after.reset, before.reset, "the log was reset");
    (rig, r, seen, [before, after])
}

/// Quarter-hours the readings above the mark were not in, from at most the position after the one the reader had read to.
fn takes_new_facts(rig: &mut Rig, r: &Arc<DurableReader>, seen: Position) {
    let new: Vec<(i64, u8)> = (0..20).map(|k| (3 * HOUR + k * 16 * MIN + S, 90)).collect();
    rig.emit(Intent::Normal, &new);
    assert!(rig.w.log().as_ref().unwrap().stats().durable > seen);
    assert!(assert_t7_on(r, rig, &ranges(rig.now())) > 0);
}

/// `spec.md` §3 Recovery rule 1: the remount takes the readings the reader had read, the last batch acknowledged.
#[test]
fn a_reader_past_a_reset_under_a_root_of_the_same_k_takes_the_new_facts_as_dirty() {
    let (mut rig, r, seen, [before, after]) = reset_under_a_reader("root-reset-stretch", false);
    assert_eq!(after.checkpoint, before.checkpoint);
    takes_new_facts(&mut rig, &r, seen);
}

/// Rule 3: a reboot keeps them, and the root published under the new stamp covers them and the recovery entry.
#[test]
fn a_reader_past_a_reboot_keeps_what_it_read_and_takes_the_new_facts() {
    let (mut rig, r, seen, [before, after]) = reset_under_a_reader("root-reset-reboot", true);
    assert!(before.checkpoint < seen);
    assert_eq!(after.checkpoint, next(seen));
    takes_new_facts(&mut rig, &r, seen);
}

fn next(p: Position) -> Position {
    Position {
        sequence: p.sequence + 1,
        ..p
    }
}

#[test]
fn a_root_given_the_number_of_a_held_one_of_another_stamp_is_read_from_disk() {
    let mut rig = Rig::new_hand("root-number-again");
    let first: Vec<(i64, u8)> = (0..300i64).map(|k| (k * 83 * S, k as u8)).collect();
    history(&mut rig, &first, &[], false);
    let r = rig.reader();
    let mut held = rig.newest_root();
    held.reset.nonce ^= 1;
    r.hold_tree_root(held);
    assert!(assert_t7_on(&r, &rig, &ranges(rig.now())) > 0);
}

#[test]
fn parts_opened_under_another_stamp_are_read_from_disk_again() {
    let mut rig = Rig::new_hand("root-parts-again");
    let first: Vec<(i64, u8)> = (0..300i64).map(|k| (k * 83 * S, k as u8)).collect();
    history(&mut rig, &first, &[], false);
    let r = rig.reader();
    assert!(assert_t7_on(&r, &rig, &ranges(rig.now())) > 0);
    for k in 0..rig.newest_root().parts.len() {
        rig.damage(k);
    }
    assert_t7_on(&r, &rig, &ranges(rig.now()));
    assert_eq!(r.tree_counts().damaged, 0, "read through the open parts");
    let mut held = rig.newest_root();
    held.reset.nonce ^= 1;
    r.hold_tree_root(held);
    assert_t7_on(&r, &rig, &ranges(rig.now()));
    assert!(r.tree_counts().damaged > 0);
}
