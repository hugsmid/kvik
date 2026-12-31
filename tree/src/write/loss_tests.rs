//! A root is continued only while it was folded without the losses the manifest records at or below its K (T.12).

use std::sync::Arc;
use std::time::Duration;

use kvik_log::fs::FaultOp;
use kvik_log::manifest::{LossCause, LostRange};
use kvik_log::mark::ResetStamp;

use super::reset_tests::{TORN, after, roots, settled, start_with};
use super::tests::{S, World, pos};
use super::*;
use crate::left_out::Spans;

const SAME: ResetStamp = ResetStamp {
    sequence: 0,
    nonce: 0,
};

fn lost(first: u64) -> LostRange {
    LostRange {
        identity: (1, first),
        first: (1, first),
        last: (1, first),
        file_id: 1,
        offset: 0,
        length: 1,
        cause: LossCause::Corruption,
        boot_id: [0; 16],
        id_floor: 0,
        time_before: None,
        time_after: None,
        extends: false,
        stamp: None,
        positions: None,
    }
}

fn out(lost: &[LostRange]) -> LeftOut {
    LeftOut::new(lost, [], &Spans::default())
}

/// A root's `lost` where its nodes leave out `lost`, all at or below its K.
fn hash(lost: &[LostRange]) -> u32 {
    out(lost).hash_at(pos(u64::MAX))
}

fn empty(r: &Root) -> bool {
    r.parts.is_empty() && r.covered.is_empty()
}

fn newest(w: &World) -> Root {
    roots(&w.fs, &w.dir).pop().unwrap()
}

fn meet(w: &mut World, lost: &[LostRange], also: bool) -> Result<bool, WriteError> {
    let (wall, now) = (w.wall, w.now);
    w.files
        .as_mut()
        .unwrap()
        .meet_losses(&out(lost), also, wall, now)
}

/// A started tree with a part, folded without `lost`.
fn started(lost: &[LostRange]) -> World {
    let mut w = World::new();
    assert!(!meet(&mut w, lost, false).unwrap());
    w.append(&[(0, 0, Some(1.0)), (1, 0, Some(2.0))]);
    w.sync();
    w.checkpoint().unwrap();
    assert!(!empty(w.files.as_ref().unwrap().root()));
    w
}

#[test]
fn a_start_that_leaves_out_other_losses_than_the_roots_nodes_discards_it() {
    let two = [lost(1), lost(2)];
    for (had, has, kept) in [
        (&two[..0], &two[..1], false),
        (&two[..1], &two[..2], false),
        (&two[..1], &two[..0], false),
        (&two[..2], &two[..1], false),
        (&two[..0], &two[..0], true),
        (&two[..2], &two[..2], true),
        // A swap.
        (&two[..1], &two[1..], false),
    ] {
        let firsts = |l: &[LostRange]| l.iter().map(|r| r.first.1).collect::<Vec<_>>();
        let at = format!("{:?} to {:?}", firsts(had), firsts(has));
        let mut w = started(had);
        let before = newest(&w);
        assert_eq!(before.lost, hash(had), "{at}");
        w.stop();
        let (f, r) = start_with(&w.fs, &w.dir, SAME, None, &out(has)).unwrap();
        assert_eq!(
            (r.continued, r.discarded),
            (Some(before.seq), !kept),
            "{at}"
        );
        assert_eq!(empty(f.root()), !kept, "{at}");
        assert_eq!(f.root().lost, hash(has), "{at}");
        assert_eq!(f.root().floor > before.seq, !kept, "{at}");
        assert_eq!(&newest(&w), f.root(), "{at}: on disk");
        let (_, again) = start_with(&w.fs, &w.dir, SAME, None, &out(has)).unwrap();
        assert!(!again.discarded, "{at}: one discard answers the loss");
    }
}

#[test]
fn a_loss_above_the_roots_k_keeps_it_and_is_in_the_root_of_the_checkpoint_past_it() {
    let mut w = started(&[]);
    let before = newest(&w);
    assert_eq!(before.checkpoint, pos(2));
    let above = [lost(3)];
    assert!(!meet(&mut w, &above, false).unwrap());
    assert_eq!(newest(&w), before);
    w.append(&[(0, 60 * S, Some(3.0))]);
    w.sync();
    w.checkpoint().unwrap();
    let past = newest(&w);
    assert_eq!((past.checkpoint, past.lost), (pos(3), hash(&above)));
    assert!(past.parts.len() > before.parts.len(), "nothing discarded");
}

#[test]
fn a_republish_under_a_new_stamp_over_a_loss_at_or_below_k_discards() {
    let w = settled();
    let before = newest(&w);
    assert_eq!(before.checkpoint, pos(4));
    for (first, kept) in [(3, false), (4, false), (5, true)] {
        let fs = Arc::new(w.fs.snapshot());
        let reset = after(ResetStamp::default(), pos(4));
        let (f, r) = start_with(&fs, &w.dir, TORN, reset, &out(&[lost(first)])).unwrap();
        assert_eq!(r.discarded, !kept, "a loss at {first}");
        assert_eq!(empty(f.root()), !kept, "a loss at {first}");
        let want = if kept { 0 } else { hash(&[lost(first)]) };
        assert_eq!(f.root().lost, want, "a loss at {first}");
        assert_eq!(f.root().reset, TORN);
        assert_eq!(roots(&fs, &w.dir), vec![f.root().clone()]);
    }
}

#[test]
fn a_failed_discard_keeps_the_old_hash_so_the_next_try_discards() {
    let mut w = started(&[]);
    let before = newest(&w);
    let one = [lost(1)];
    w.fs.fail_nth(FaultOp::Rename, "tree", 0, io::ErrorKind::Other);
    assert!(meet(&mut w, &one, false).is_err());
    assert_eq!(w.files.as_ref().unwrap().root(), &before);
    // A checkpoint in between must not stamp the new hash on the old nodes.
    w.append(&[(0, 60 * S, Some(3.0))]);
    w.sync();
    w.checkpoint().unwrap();
    assert_eq!(newest(&w).lost, 0);
    assert!(meet(&mut w, &one, false).unwrap());
    let root = newest(&w);
    assert!(empty(&root));
    assert_eq!(root.lost, hash(&[lost(1)]));
    assert!(!meet(&mut w, &one, false).unwrap(), "once");
}

#[test]
fn an_unrecorded_loss_discards_a_tree_that_holds_nodes_and_leaves_the_hash() {
    let mut w = started(&[]);
    assert!(meet(&mut w, &[], true).unwrap());
    let root = newest(&w);
    assert!(empty(&root));
    assert_eq!(root.lost, 0);
    assert!(!meet(&mut w, &[], true).unwrap(), "nothing left to discard");
    assert_eq!(newest(&w), root);
}

#[test]
fn an_empty_tree_takes_a_new_hash_without_a_root_and_its_next_root_has_it() {
    let mut w = started(&[]);
    assert!(meet(&mut w, &[], true).unwrap());
    let seq = newest(&w).seq;
    let one = [lost(1)];
    assert!(meet(&mut w, &one, false).unwrap(), "what was read is stale");
    assert_eq!(newest(&w).seq, seq, "no root is written for it");
    w.checkpoint().unwrap();
    let root = newest(&w);
    assert_eq!((root.seq, root.lost), (seq + 1, hash(&one)));
}

#[test]
fn roots_at_an_unchanged_k_keep_the_hash() {
    let mut w = started(&[lost(1)]);
    let k = newest(&w).checkpoint;
    let (wall, now) = (w.wall, w.now);
    let files = w.files.as_mut().unwrap();
    files.rebuild(k, Rebuild::default(), wall, now).unwrap();
    assert_eq!(newest(&w).lost, hash(&[lost(1)]));
    w.now += Duration::from_secs(1);
    let (wall, now) = (w.wall, w.now);
    w.files.as_mut().unwrap().discard(wall, now).unwrap();
    assert_eq!(newest(&w).lost, hash(&[lost(1)]));
}

#[test]
fn a_loss_below_k_discards_a_tree_that_covers_everything_and_has_no_part() {
    let mut w = World::new();
    w.synced = pos(2);
    w.checkpoint().unwrap();
    let before = newest(&w);
    assert!(before.parts.is_empty() && !before.covered.is_empty());
    assert!(meet(&mut w, &[lost(1)], false).unwrap());
    let root = newest(&w);
    assert!(empty(&root) && root.floor > before.seq, "{root:?}");
    assert_eq!(root.lost, hash(&[lost(1)]));
}

#[test]
fn a_loss_below_k_discards_the_parts_of_a_tree_that_covers_nothing_yet() {
    let mut w = started(&[]);
    assert!(meet(&mut w, &[], true).unwrap());
    w.append(&[(0, 60 * S, Some(3.0))]);
    w.sync();
    w.checkpoint().unwrap();
    let before = newest(&w);
    assert!(!before.parts.is_empty() && before.covered.is_empty());
    assert!(meet(&mut w, &[lost(1)], false).unwrap());
    let root = newest(&w);
    assert!(empty(&root) && root.floor > before.seq, "{root:?}");
    assert_eq!(root.lost, hash(&[lost(1)]));
}
