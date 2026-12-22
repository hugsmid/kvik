//! Funnels over stored nodes that may hold facts found or recorded lost (spec §5.6, Q-13287): no evaluation after the
//! one the loss is found in is given one.

use super::*;
use crate::durable::tree::tests::found_loss_in;

/// Steps the tree until its first checkpoint after a discard and the backfill after it have ended.
fn rebuild(r: &Side) {
    for _ in 0..4 {
        r.checkpoint();
    }
}

#[test]
fn a_funnel_takes_no_node_over_a_loss_found_while_running_from_the_evaluation_after_it() {
    let (mut r, _) = three_funnels("loss-found");
    r.checkpoint();
    let last = r.synced().sequence;
    found_loss_in(&r.store().writer().unwrap(), 1, last);
    let s0 = r.stats();
    r.on(|d| d.drop_folds());
    r.advance(S);
    r.emit(GAUGE, Intent::Normal, &[(S / 2, 200)]);
    r.tick();
    assert_eq!(triggers(&r.drain()), []);
    let s = r.stats();
    assert!(s.window_deferred - s0.window_deferred >= 3, "each funnel");
    assert_eq!(s.window_deferred, s.evaluations_unchecked);
    assert_eq!(r.unreadable(), None, "the tree will end the deferral");

    rebuild(&r);
    r.tick();
    let got = triggers(&r.drain());
    let values: Vec<_> = got.iter().map(|(t, u)| (t.value, *u)).collect();
    assert_eq!(values, [(Some(50.0), false)], "from the tree written again");
    let deferred = r.stats().window_deferred;
    r.advance(S);
    r.tick();
    assert_eq!(r.stats().window_deferred, deferred);
}
