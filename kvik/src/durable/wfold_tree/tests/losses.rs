//! What the seat makes of losses below its root's K (spec §5.6).

use super::*;
use crate::durable::loss::Latch;
use kvik_log::manifest::{LossCause, LostRange};

fn one_position(generation: u32, sequence: u64) -> LostRange {
    LostRange {
        positions: None,
        identity: (generation, sequence),
        first: (generation, sequence),
        last: (generation, sequence),
        file_id: 1,
        offset: 0,
        length: 0,
        cause: LossCause::Corruption,
        boot_id: [0; 16],
        id_floor: 0,
        time_before: None,
        time_after: None,
        extends: false,
        stamp: None,
    }
}

/// Four days in the tree, and a quarter-hour of them.
fn stored(name: &str) -> (Rig, i64) {
    let mut r = Rig::new(name);
    r.late(GAUGE, 1..=4, 1, 3);
    r.checkpoint();
    let q = r.now() - r.now().rem_euclid(DAY) - 2 * DAY;
    assert!(r.node(GAUGE, q, q + QUARTER).is_some());
    (r, q)
}

fn latch(r: &Rig) -> &Latch {
    &r.st.w.latch
}

#[test]
fn a_seat_refuses_a_root_whose_count_of_losses_is_not_the_manifests() {
    let (r, q) = stored("seat-count");
    let k = r.st.synced();
    latch(&r).push_recorded(one_position(k.generation, k.sequence + 1));
    assert!(r.node(GAUGE, q, q + QUARTER).is_some(), "above K");
    latch(&r).push_recorded(one_position(k.generation, 1));
    assert!(r.node(GAUGE, q, q + QUARTER).is_none());
    assert!(r.fresh(GAUGE, 3 * DAY).deferred);
    latch(&r).set_recorded(&[]);
    assert!(r.node(GAUGE, q, q + QUARTER).is_some());
}

#[test]
fn a_seat_serves_a_root_whose_floor_answered_the_found_loss() {
    let (mut r, q) = stored("seat-floor");
    found_loss(&r.st, 1, 1);
    assert!(r.node(GAUGE, q, q + QUARTER).is_none());
    r.emit(GAUGE, Intent::Normal, &[(5 * S, 9)]);
    r.checkpoint();
    r.checkpoint();
    let root = r.st.w.dirty.dirty_in(1, 0, 1).unwrap().root.clone();
    let stands = |floor| latch(&r).unanswered_below(&[], root.checkpoint, floor);
    assert_eq!([root.floor - 1, root.floor].map(stands), [true, false]);
    assert!(r.node(GAUGE, q, q + QUARTER).is_some());
    assert!(!r.fresh(GAUGE, 3 * DAY).deferred);
}
