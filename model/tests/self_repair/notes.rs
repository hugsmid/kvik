//! `repair_done`'s note ends with every closing record (Q-12005, Q-12171).

use kvik_model::engine::{Model, RepairConfig};
use kvik_model::types::Position;

use super::folds::lost;
use super::store;

fn p(s: u64) -> Position {
    Position::new(0, s)
}

fn requests(m: &Model) -> Vec<Position> {
    m.resend_requests().iter().map(|r| r.identity).collect()
}

/// Losses 8..=9 and 10..=11 under manual acknowledgement, the application done with both.
fn done() -> Model {
    let (mut m, _) = store(RepairConfig {
        manual: true,
        ..RepairConfig::default()
    });
    lost(&mut m, 8, 8, 9);
    lost(&mut m, 10, 10, 11);
    assert_eq!(requests(&m), [p(8), p(10)]);
    m.repair_done(p(8)).unwrap();
    m.repair_done(p(10)).unwrap();
    assert!(requests(&m).is_empty());
    m
}

/// Closes both losses as the one a bridging record makes of them, then takes that record away again.
fn close_bridged(m: &mut Model, close: impl Fn(&mut Model)) {
    lost(m, 8, 8, 11);
    let bridge = m.disk.manifest.last().cloned().unwrap();
    close(m);
    m.disk.manifest.retain(|r| *r != bridge);
}

fn operator(m: &mut Model) {
    let n = m.disk.manifest.len();
    m.acknowledge_losses(&[p(8)]).unwrap();
    assert_eq!(m.disk.manifest.len(), n + 1);
}

fn engine(m: &mut Model) {
    m.config.repair.manual = false;
    assert_eq!(m.repair(), Ok(1));
}

#[test]
fn an_operators_close_ends_repair_dones_note() {
    let mut m = done();
    operator(&mut m);
    lost(&mut m, 8, 7, 9);
    assert_eq!(requests(&m), [p(8)]);
}

#[test]
fn the_engines_close_ends_repair_dones_note() {
    let mut m = done();
    close_bridged(&mut m, engine);
    lost(&mut m, 8, 7, 9);
    assert!(requests(&m).contains(&p(8)));
}

#[test]
fn a_close_ends_the_note_of_absorbed_identities() {
    for close in [operator, engine] {
        let mut m = done();
        close_bridged(&mut m, close);
        assert_eq!(requests(&m), [p(10)]);
    }
}

#[test]
fn an_acknowledgement_keeps_the_note_of_a_loss_it_does_not_name() {
    let mut m = done();
    operator(&mut m);
    lost(&mut m, 10, 10, 12);
    assert!(requests(&m).is_empty());
}
