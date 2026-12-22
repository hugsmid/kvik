//! What the release rule reads of the backup (3.3, A1.4): `Gauge::read`.

use super::*;
use crate::durable::backup::{Gauge, Reading};

const AFTER: Duration = Duration::from_secs(3600);

fn reading(attached: bool, marked_through: u64, stalled: bool) -> Reading {
    Reading {
        attached,
        marked_through,
        stalled,
    }
}

#[test]
fn the_figure_is_0_until_the_thread_publishes_a_step_and_attached_holds_meanwhile() {
    let g = Gauge::new(AFTER);
    assert_eq!(g.read(Duration::ZERO), reading(false, 0, false));
    g.attached.store(true, Ordering::SeqCst);
    assert_eq!(g.read(Duration::ZERO), reading(true, 0, true));
    let _s = g.published(7);
    assert_eq!(g.read(Duration::ZERO), reading(true, 7, false));
}

#[test]
fn a_superseded_store_reads_stalled_with_or_without_a_thread() {
    let g = Gauge::new(AFTER);
    *lock(&g.superseded) = Some(3);
    assert!(g.read(Duration::ZERO).stalled);
    let _s = g.published(7);
    assert!(g.read(Duration::ZERO).stalled);
}

#[test]
fn an_ended_thread_reads_stalled() {
    let g = Gauge::new(AFTER);
    let s = g.published(7);
    lock(&s).ended = true;
    assert_eq!(g.read(Duration::ZERO), reading(false, 7, true));
}

#[test]
fn failing_reads_stalled_from_stall_after_and_a_stuck_failure_at_once() {
    let g = Gauge::new(AFTER);
    let s = g.published(7);
    lock(&s).progress.failing_since = Some(Duration::from_secs(10));
    assert!(
        !g.read(Duration::from_secs(10) + AFTER - Duration::from_nanos(1))
            .stalled
    );
    assert!(g.read(Duration::from_secs(10) + AFTER).stalled);
    lock(&s).progress.failing_since = None;
    assert!(!g.read(Duration::ZERO).stalled);
    lock(&s).stuck = Some((Duration::ZERO, "x".into()));
    assert!(g.read(Duration::ZERO).stalled);
}

#[test]
fn diverged_stalls_at_once() {
    assert!(crate::durable::backup::unmendable(&UploadError::Diverged {
        epoch: 4
    }));
}
