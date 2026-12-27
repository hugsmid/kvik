//! A deferral that lasts as a health reason of its own (Q-12928, Q-13583).

use super::losses::rebuild;
use super::*;
use crate::durable::tree::tests::found_loss_in;
use kvik_log::fs::{Fs, OpenMode};

/// The windows, the width and how long, if health names a lasting deferral.
fn deferral(r: &Side) -> Option<(u64, Duration, Duration)> {
    let reasons = match r.store().health() {
        Health::Degraded { reasons } | Health::ReadOnly { reasons, .. } => reasons,
        _ => Vec::new(),
    };
    let mut found = reasons.iter().filter_map(|r| match r {
        Reason::WindowDeferred {
            windows,
            width,
            lasting,
        } => Some((*windows, *width, *lasting)),
        _ => None,
    });
    let one = found.next();
    assert!(found.next().is_none());
    one
}

fn deferred(r: &Side) -> u64 {
    r.stats().window_deferred
}

const LIMIT: i64 = 2 * QUARTER;

/// [`three_funnels`], their tree refused over a found loss; the first deferred evaluation has been made.
fn refused(name: &str) -> (Side, [FunnelId; 3]) {
    let (r, ids) = three_funnels(name);
    found_loss_in(r.store().writer().unwrap(), 1, 1);
    r.tick();
    assert_eq!(deferred(&r), 3);
    (r, ids)
}

#[test]
fn a_deferral_over_every_damaged_part_ends_before_it_is_a_health_reason() {
    let (mut r, _) = three_funnels("lasting-parts");
    let (id, now) = (r.ids[GAUGE].0, r.now());
    let w = r.store().writer().unwrap().clone();
    let cut = w.dirty.dirty_in(id, now - 3 * DAY, now).unwrap();
    let root = cut.root.clone();
    assert!(!root.parts.is_empty());
    for p in &root.parts {
        let name = kvik_tree::write::part_name(root.header.generation, p.file_id);
        let path = w.dir.join(kvik_tree::write::DIR).join(name);
        let f = r.fs.open(&path, OpenMode::ReadWrite).unwrap();
        let mut b = [0u8];
        f.read_at(&mut b, p.byte_len / 2).unwrap();
        f.write_at(&[b[0] ^ 0x5a], p.byte_len / 2).unwrap();
    }
    drop((cut, w));
    r.restart(true);
    assert!(resync(&r.drain()).1);
    // A checkpoint falls at most an interval and 20 s after a start.
    let until = r.now() + QUARTER + 20 * S;
    while r.now() < until {
        r.advance(10 * S);
        r.emit(GAUGE, Intent::Normal, &[(S / 2, 200)]);
        let before = deferred(&r);
        r.tick();
        assert_eq!(deferred(&r), before + 3);
        assert_eq!(triggers(&r.drain()), []);
        assert_eq!(deferral(&r), None);
    }
    r.checkpoint();
    let before = deferred(&r);
    r.tick();
    let got = triggers(&r.drain());
    assert_eq!(got.len(), 1, "{got:?}");
    assert_eq!((got[0].0.value, got[0].1), (Some(50.0), false));
    assert_eq!((deferred(&r), deferral(&r)), (before, None));
}

#[test]
fn a_deferral_that_outlasts_two_intervals_is_a_health_reason_that_names_the_width_and_how_long() {
    let (r, _) = refused("lasting-backfill");
    // The first checkpoint discards the tree; the backfill then stays where it is.
    r.job().unwrap().unit_cost(Some(Duration::from_secs(1)));
    r.checkpoint();
    r.advance(LIMIT);
    r.tick();
    assert_eq!(deferred(&r), 6);
    assert_eq!(deferral(&r), None, "at the bound");
    r.advance(1);
    assert_eq!(deferral(&r), None, "not evaluated since");
    r.tick();
    assert_eq!(deferral(&r), Some((1, secs(3 * DAY), secs(LIMIT + 1))));

    // A wider window deferred from now on: counted once it has lasted too, and not the longest.
    r.route(
        GAUGE,
        Aggregate::Min,
        4 * DAY - HOUR,
        Condition::above(10.0),
    );
    r.tick();
    r.advance(LIMIT);
    r.tick();
    assert_eq!(deferral(&r), Some((1, secs(3 * DAY), secs(2 * LIMIT + 1))));
    r.advance(S);
    r.tick();
    let lasting = secs(2 * LIMIT + 1 + S);
    assert_eq!(deferral(&r), Some((2, secs(3 * DAY), lasting)));
    let Health::Degraded { reasons } = r.store().health() else {
        panic!("a deferral has lasted");
    };
    let named = format!(
        "2 windows wider than 24 h without a value until the summary tree answers: the one deferred longest is 72 h \
         wide, for {} s",
        lasting.as_secs()
    );
    assert!(
        reasons.iter().any(|x| x.to_string() == named),
        "{reasons:?}"
    );
    assert_eq!(r.unreadable(), None, "a tree will end it");
}

#[test]
fn the_reason_goes_with_the_first_evaluation_that_has_a_value() {
    let (r, _) = refused("lasting-ends");
    r.advance(LIMIT + S);
    r.tick();
    assert!(deferral(&r).is_some());
    rebuild(&r);
    assert!(deferral(&r).is_some(), "none evaluated yet");
    r.tick();
    assert_eq!(deferral(&r), None);
    // The next deferral is a new one.
    found_loss_in(r.store().writer().unwrap(), 2, 2);
    r.tick();
    r.advance(LIMIT);
    r.tick();
    assert_eq!(deferral(&r), None);
    r.advance(1);
    r.tick();
    assert!(deferral(&r).is_some());
}

#[test]
fn a_funnel_not_evaluated_since_the_tree_came_back_is_not_reported() {
    let (r, _) = refused("lasting-idle");
    r.advance(QUARTER);
    r.tick();
    rebuild(&r);
    r.advance(DAY);
    assert_eq!(deferral(&r), None);
}

#[test]
fn a_removed_funnel_leaves_no_lasting_deferral() {
    let (r, ids) = refused("lasting-removed");
    r.advance(LIMIT + S);
    r.tick();
    assert!(deferral(&r).is_some());
    let remove = |id| block_on(r.c.as_ref().unwrap().unroute(id)).unwrap();
    for (id, left) in ids.into_iter().zip([true, true, false]) {
        remove(id);
        r.on(|_| ());
        assert_eq!(deferral(&r).is_some(), left, "one window, three funnels");
    }
}

/// `LocalDataUnreadable` says that evaluations went without a value; this says which width.
#[test]
fn a_deferral_with_the_tree_off_names_its_width_in_health() {
    let (mut r, _) = three_funnels("lasting-off");
    r.config = r.config.clone().tree(TreeConfig::default().enabled(false));
    r.restart(false);
    assert!(resync(&r.drain()).1);
    r.tick();
    r.advance(LIMIT + S);
    r.tick();
    assert_eq!(deferral(&r), Some((1, secs(3 * DAY), secs(LIMIT + S))));
    assert!(r.unreadable().is_some());
}
