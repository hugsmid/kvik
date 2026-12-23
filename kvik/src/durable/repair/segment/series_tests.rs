//! The series a re-send request names for a segment's loss (Q-10258).

use std::collections::HashMap;

use kvik_log::reseal::plan;

use super::loss_tests::{ID, Store};
use super::tests::{SEG, T0, run};
use crate::durable::loss::Finder;
use crate::durable::repair::driver::requests;
use crate::health::{LossReport, LossState, ResendRequest};
use crate::{SeriesId, Timestamp};

/// The recorded losses as reports awaiting re-send.
fn reports(s: &Store) -> Vec<LossReport> {
    let mut out = Finder::default().losses(&s.losses());
    for l in &mut out {
        l.state = Some(LossState::AwaitingResend {
            until: Timestamp(T0 + 1),
        });
    }
    out
}

fn request(s: &Store) -> ResendRequest {
    let mut r = requests(&reports(s), T0, &s.driver);
    assert_eq!(r.len(), 1, "{r:?}");
    r.remove(0)
}

fn whole() -> Option<Vec<(SeriesId, Timestamp, Timestamp)>> {
    Some(vec![(SeriesId(1), Timestamp(T0), Timestamp(T0 + 11))])
}

#[test]
fn a_request_for_a_segment_loss_names_the_index_series_and_their_spans() {
    let s = Store::new("series");
    s.list();
    s.damage(1);
    s.examined();
    let r = request(&s);
    assert_eq!((r.first.sequence, r.last.sequence), (5, 8));
    assert_eq!(r.series, whole(), "the whole segment's span");
}

#[test]
fn a_restart_names_the_series_again_once_it_has_read_the_segment() {
    let mut s = Store::new("series-restart");
    s.list();
    s.damage(1);
    s.examined();
    s.forget_driver();
    assert_eq!(request(&s).series, None);
    run(&mut s.examine(false));
    assert_eq!(s.losses().len(), 1, "nothing recorded again");
    assert_eq!(request(&s).series, whole());
}

#[test]
fn a_request_names_every_series_when_the_index_does_not_read() {
    let s = Store::new("series-index");
    s.list();
    s.damage(1);
    s.r.fs.poke(&s.r.path(), s.r.seal as usize + 20, &[0xff; 8]);
    s.examined();
    assert_eq!(request(&s).series, None);
}

#[test]
fn a_request_names_every_series_when_the_trailer_does_not_read() {
    let s = Store::new("series-trailer");
    s.list();
    s.damage(1);
    s.r.damage_seal();
    s.examined();
    assert_eq!(request(&s).series, None);
}

/// A start seals what it kept, so the index of such a segment never held the lost batch.
#[test]
fn a_request_names_every_series_when_the_segment_was_sealed_over_the_loss() {
    let s = Store::new("series-sealed-over");
    s.damage(1);
    let old = s.r.bytes();
    let p = plan(&old, &ID, &HashMap::new()).unwrap();
    s.r.restore(&p.bytes(&old));
    s.list();
    let (a, z) = (s.r.offsets[1], s.r.offsets[2]);
    s.recorded((5, 8), SEG, (a, z - a));
    s.examined();
    assert_eq!(request(&s).series, None);
}

#[test]
fn a_loss_reaching_outside_the_segment_names_every_series() {
    let s = Store::new("series-outside");
    s.list();
    s.recorded((12, 13), SEG + 1, (64, 64));
    s.damage(2);
    s.examined();
    let r = request(&s);
    assert_eq!((r.first.sequence, r.last.sequence), (9, 13));
    assert_eq!(r.series, None);
}

#[test]
fn a_loss_the_segments_lost_spans_do_not_meet_names_every_series() {
    let s = Store::new("series-other");
    s.list();
    s.recorded((1, 4), SEG + 1, (64, 64));
    s.damage(2);
    s.examined();
    let got: Vec<_> = requests(&reports(&s), T0, &s.driver)
        .into_iter()
        .map(|r| (r.first.sequence, r.last.sequence, r.series))
        .collect();
    assert_eq!(got, [(1, 4, None), (9, 12, whole())]);
}

#[test]
fn a_closed_loss_lost_again_names_every_series() {
    let s = Store::new("series-closed");
    s.list();
    s.damage(1);
    s.examined();
    s.driver.forget(&reports(&s)[0]);
    assert_eq!(request(&s).series, None);
}
