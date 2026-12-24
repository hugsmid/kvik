//! Funnels over stored nodes that may hold facts found or recorded lost (spec §5.6, Q-13287): no evaluation after the
//! one the loss is found in is given one.

use super::*;
use crate::durable::Writer;
use crate::durable::tree::loss_tests::found::{Region, damage_batch, read_all};
use crate::durable::tree::tests::found_loss_in;
use kvik_log::fs::Fs;

/// Steps the tree until its first checkpoint after a discard and the backfill after it have ended.
pub(super) fn rebuild(r: &Side) {
    for _ in 0..4 {
        r.checkpoint();
    }
}

#[test]
fn a_funnel_takes_no_node_over_a_loss_found_while_running_from_the_evaluation_after_it() {
    let (mut r, _) = three_funnels("loss-found");
    r.checkpoint();
    let last = r.synced().sequence;
    found_loss_in(r.store().writer().unwrap(), 1, last);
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

fn w(r: &Side) -> Arc<Writer> {
    r.store().writer().unwrap().clone()
}

/// A reading that would fire every one of [`three_funnels`]' conditions, and what was then sent.
fn rise(r: &mut Side, code: u8) -> Vec<(Option<f64>, bool)> {
    r.advance(S);
    r.emit(GAUGE, Intent::Normal, &[(S / 2, code)]);
    r.tick();
    let got = triggers(&r.drain());
    got.into_iter().map(|(t, u)| (t.value, u)).collect()
}

#[test]
fn a_held_fold_drops_the_nodes_it_took_before_a_loss_was_found() {
    let (mut r, _) = three_funnels("loss-held");
    assert_eq!(r.stats().window_folds, 1);
    let asked = r.asked();
    assert_eq!(rise(&mut r, 160), [(Some(40.0), false)]);
    assert_eq!(r.asked(), asked, "from the nodes held");
    found_loss_in(&w(&r), 1, 1);
    assert_eq!(rise(&mut r, 200), []);
    assert!(r.stats().window_deferred >= 3);
    rebuild(&r);
    let after = [(Some(50.0), false), (Some(55.0), false)];
    assert_eq!(rise(&mut r, 220), after, "the first by the fold's new seed");
}

#[test]
fn a_shed_fold_takes_no_node_over_a_found_loss() {
    let (mut r, _) = three_funnels("loss-shed");
    assert!(r.on(|d| d.shed_largest()));
    assert_eq!(rise(&mut r, 160), [(Some(40.0), false)]);
    assert_eq!(r.stats().window_folds, 0);
    found_loss_in(&w(&r), 1, 1);
    assert_eq!(rise(&mut r, 200), []);
    rebuild(&r);
    let after = [(Some(50.0), false), (Some(55.0), false)];
    assert_eq!(rise(&mut r, 220), after, "the first by the fold's new seed");
    assert_eq!(r.stats().window_folds, 0);
}

/// A day of readings of which one batch, damaged later, holds the greatest, five hours old; a funnel of `width` over
/// it; and that funnel's first value.
fn a_peak(name: &str, width: i64) -> Side {
    let mut r = Side::new(name);
    r.late(GAUGE, 4, 1, 64);
    r.emit(GAUGE, Intent::Normal, &[(5 * HOUR, 200)]);
    r.emit(GAUGE, Intent::Normal, &[(4 * HOUR, 70)]);
    r.checkpoint();
    r.route(GAUGE, Aggregate::Max, width, Condition::on_change(0.0));
    r.tick();
    let got = triggers(&r.drain());
    assert_eq!((got[0].0.value, got[0].1), (Some(50.0), false));
    r
}

/// A read that passes over a range its process has found lost is complete (`OnLog`), so the value is not flagged:
/// health names the loss.
#[test]
fn a_day_wide_funnel_over_a_found_loss_gives_what_the_facts_give() {
    let mut r = a_peak("loss-day", DAY);
    damage_batch(&r.fs, &r.config.dir, 1);
    assert_eq!(read_all(&r.fs, &r.config.dir, &w(&r).latch), 1);
    let before = r.asked();
    assert_eq!(rise(&mut r, 71), [(Some(19.75), false)]);
    assert!(r.asked() > before, "refused, not left out");
    let (id, now) = (r.ids[GAUGE].0, r.now());
    let (ev, facts) = r.on(|d| {
        let (ev, _) = d.window_node(id, DAY, now);
        (ev, d.window_from_facts(id, DAY, now))
    });
    assert_eq!(Some(ev.node), facts);
    assert_eq!(r.stats().window_deferred, 0);
    let Health::Degraded { reasons } = r.store().health() else {
        panic!("a loss was found");
    };
    assert!(reasons.iter().any(|r| matches!(r, Reason::DataLost { .. })));
}

#[test]
fn a_funnel_takes_no_node_over_a_loss_a_start_recorded() {
    let mut r = a_peak("loss-recorded", 3 * DAY);
    r.close();
    damage_batch(&r.fs, &r.config.dir, 1);
    // A start seeded above the damage would not meet it (Q-1002).
    let series = kvik_log::directory::Family::Series;
    for (_, p) in kvik_log::directory::generations(&r.fs, &r.config.dir, series) {
        r.fs.remove_file(&p).unwrap();
    }
    r.restart(true);
    assert_eq!(w(&r).latch.recorded().len(), 1);
    assert!(resync(&r.drain()).1);
    r.tick();
    assert_eq!(triggers(&r.drain()), []);
    assert!(r.stats().window_deferred > 0);
    rebuild(&r);
    r.tick();
    let got = triggers(&r.drain());
    assert_eq!(got.len(), 1, "{got:?}");
    assert_eq!((got[0].0.value, got[0].1), (Some(19.75), false));
}

/// Q-13773.
#[test]
fn a_funnel_takes_no_node_over_a_region_lost_again_after_it_read_whole() {
    let mut r = a_peak("loss-again", 3 * DAY);
    let region = Region::batch(&r.fs, &r.config.dir, 1);
    r.close();
    region.lost(&r.fs, &r.config.dir);
    // A start seeded above the damage would not meet it (Q-1002).
    let series = kvik_log::directory::Family::Series;
    for (_, p) in kvik_log::directory::generations(&r.fs, &r.config.dir, series) {
        r.fs.remove_file(&p).unwrap();
    }
    let run = |r: &mut Side, value: f64| {
        r.restart(true);
        assert_eq!(w(r).latch.recorded().len(), 1);
        assert!(resync(&r.drain()).1, "no node to give {value} from");
        r.tick();
        assert_eq!(triggers(&r.drain()), []);
        assert!(r.stats().window_deferred > 0);
        rebuild(r);
        r.tick();
        let got = triggers(&r.drain());
        assert_eq!(got.len(), 1, "{got:?}");
        assert_eq!((got[0].0.value, got[0].1), (Some(value), false));
    };
    run(&mut r, 19.75);
    r.close();
    region.reads_whole(&r.fs, &r.config.dir);
    run(&mut r, 50.0);
    r.close();
    region.lost(&r.fs, &r.config.dir);
    run(&mut r, 19.75);
}

/// Q-13582.
#[test]
fn a_funnel_takes_no_node_over_a_found_loss_withdrawn_after_it_was_answered() {
    let mut r = a_peak("loss-withdrawn", 3 * DAY);
    let region = Region::batch(&r.fs, &r.config.dir, 1);
    let latch = w(&r).latch.clone();
    region.lost(&r.fs, &r.config.dir);
    assert_eq!(read_all(&r.fs, &r.config.dir, &latch), 1);
    rebuild(&r);
    r.on(|d| d.drop_folds());
    assert_eq!(rise(&mut r, 70), [(Some(19.75), false)]);
    region.reads_whole(&r.fs, &r.config.dir);
    region.withdrawn(&latch);
    let deferred = r.stats().window_deferred;
    assert_eq!(rise(&mut r, 70), [], "no node to give 50 from");
    assert!(r.stats().window_deferred > deferred);
    rebuild(&r);
    assert_eq!(rise(&mut r, 70), [(Some(50.0), false)]);
}

#[test]
fn a_resync_and_a_reattach_over_a_found_loss_are_flagged_or_from_facts() {
    // Wider than a day there is no value to give; within it the facts give one.
    for (width, flagged) in [(3 * DAY, true), (DAY, false)] {
        let mut r = a_peak(&format!("loss-resync-{flagged}"), width);
        r.close();
        r.open_store();
        r.scan();
        damage_batch(&r.fs, &r.config.dir, 1);
        assert_eq!(read_all(&r.fs, &r.config.dir, &w(&r).latch), 1);
        r.take();
        let (part, unchecked) = resync(&r.drain());
        assert_eq!(unchecked, flagged);
        let latched = if flagged { 50.0 } else { 19.75 };
        assert_eq!(
            part.funnels[0].condition,
            Some(ConditionState::Value(Some(latched)))
        );
    }
    for (width, value) in [(3 * DAY, None), (DAY, Some(50.0))] {
        let mut r = Side::new(&format!("loss-reattach-{width}"));
        r.config.limits.consumer_queue = 4;
        r.restart(true);
        r.late(GAUGE, 4, 1, 64);
        r.checkpoint();
        let facts = Funnel::facts(Select::Ids(vec![r.ids[SWITCH]]));
        block_on(r.c.as_ref().unwrap().route(facts)).unwrap();
        r.route(GAUGE, Aggregate::Max, width, Condition::above(30.0));
        r.drain();
        // The queue is full when the condition fires, so its trigger waits for the re-attach.
        for i in 0..4 {
            r.advance(S);
            r.emit(SWITCH, Intent::Normal, &[(0, i)]);
        }
        r.advance(S);
        r.emit(GAUGE, Intent::Normal, &[(1, 200)]);
        found_loss_in(&w(&r), 1, 1);
        let got = triggers(&r.drain());
        assert_eq!(got.len(), 1, "{got:?}");
        let (t, unchecked) = &got[0];
        assert_eq!(
            (t.cause, t.value, *unchecked),
            (TriggerCause::Reattach, value, value.is_none())
        );
    }
}
