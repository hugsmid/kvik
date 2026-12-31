//! Row 11: a loss that grows after it closed is open again, its wait counted from the record that grew it.

use kvik_files::record::Body;
use kvik_log::manifest::LostRange;
use kvik_model::engine::{ManifestOp, ManifestRecord};

use super::base::{LOWER, ONE, TWO, UPPER};
use super::*;

/// A compacted file the store has no record of but a lost range.
const NO_FILE: u64 = 1 << 50;

impl Pair {
    /// Appends the store's first lost range again, extended to `last`, on both sides: no call writes one without
    /// damage of its own (Q-13109). One of a file is given as another file's, since a file's range never grows.
    fn extend_first_loss(&mut self, last: Position) {
        let bytes = self.fs.read(&Path::new(DIR).join(kvik_files::MANIFEST));
        let image = kvik_files::image::read(&bytes.unwrap(), &self.w.store_id).unwrap();
        let lost = |b: &Body| match b {
            Body::LostRange(l) => Some(l.clone()),
            _ => None,
        };
        let found: Vec<LostRange> = image.records().filter_map(|r| lost(&r.body)).collect();
        let l = &found[0];
        let of = |(g, s): (u32, u64)| self.twin.of(Position::new(g, s));
        let (from, identity) = (of(l.first), of(l.identity));
        let wider = LostRange {
            last: (last.generation, last.sequence),
            extends: true,
            file_id: if l.positions.is_some() {
                NO_FILE
            } else {
                l.file_id
            },
            ..l.clone()
        };
        let slot = self.w.manifest.as_ref().and_then(|m| m.slot.clone());
        let mut d = slot.unwrap().wait().unwrap();
        d.append(Body::LostRange(wider), self.clock.wall().0)
            .unwrap();
        drop(d);
        self.by_hand = true;
        let to = self.twin.of(last);
        let m = &mut self.twin.model;
        m.disk.manifest.push(ManifestRecord {
            epoch: m.disk.latest_epoch() + 1,
            at: m.wall,
            op: ManifestOp::LostRange {
                from,
                to,
                identity,
                cause: kvik_model::recovery::LossCause::Corruption,
                stamp: None,
            },
        });
        self.compare();
    }

    /// The only loss waits a whole `resend_wait` from now, then closes.
    fn opened_again(&mut self) {
        let until = Timestamp(self.clock.wall().0 + DAY.as_nanos() as i64);
        assert_eq!(self.state(), LossState::AwaitingResend { until });
        assert!(matches!(self.w.health(), Health::Degraded { .. }));
        assert_eq!(self.w.resend_requests().len(), 1);
        self.restart_after(quiet(), |_| ());
        self.advance(DAY - TICK);
        self.repair_turn();
        self.tick();
        assert_eq!(self.state(), LossState::AwaitingResend { until });
        self.advance(TICK);
        self.repair_turn();
        assert_eq!(self.state(), LossState::Closed(Closed::ResendEnded));
    }
}

#[test]
fn row_11_a_second_file_lost_under_a_closed_loss_opens_it_again_from_the_new_record() {
    // Under `true` the closed loss's finding is seen before the second file is lost.
    for seen in [false, true] {
        let mut p = Pair::new(Base::Released, quiet());
        let first = p.lose(LOWER);
        p.advance(DAY);
        p.repair_turn();
        assert_eq!(p.state(), LossState::Closed(Closed::ResendEnded));
        if seen {
            p.acknowledge_corruptions(LOWER);
        }
        p.advance(DAY / 2);
        assert_eq!(p.lose(UPPER), first);
        p.opened_again();
        assert_eq!(p.alerting(), if seen { 1 } else { 2 });
    }
}

#[test]
fn row_11_a_log_loss_grown_after_it_closed_awaits_resend_from_the_new_record() {
    let mut p = Pair::new(Base::Released, quiet());
    p.tail(&["TAIL-BELOW", "TAIL-DAMAGED", "TAIL-NEXT", "TAIL-ABOVE"]);
    p.restart_after(quiet(), |p| p.damage_tail(1));
    p.advance(DAY);
    p.repair_turn();
    assert_eq!(p.state(), LossState::Closed(Closed::ResendEnded));
    p.advance(DAY / 2);
    p.extend_first_loss(p.notes[2].1);
    p.opened_again();
    assert_eq!(p.alerting(), 1);
}

#[test]
fn a_file_lost_where_a_grown_loss_ends_joins_it() {
    let mut p = Pair::new(Base::Released, quiet());
    let first = p.lose(ONE);
    let (own, last) = p.range(TWO);
    p.extend_first_loss(own);
    assert_eq!(p.w.losses()[0].last, Some(own));
    assert_eq!(p.lose(TWO), first);
    assert_eq!(p.w.losses()[0].last, Some(last));
}

/// The range of `LOWER` and `UPPER` together.
fn both(p: &Pair) -> (Option<Position>, Option<Position>) {
    (Some(p.range(LOWER).0), Some(p.range(UPPER).1))
}

#[test]
fn a_file_lost_under_a_loss_that_starts_lower_joins_it_and_every_call_answers_with_it() {
    let mut p = Pair::new(Base::Released, quiet());
    let first = p.lose(LOWER);
    assert_eq!(p.lose(UPPER), first);
    for role in [UPPER, LOWER] {
        let again = p.w.record_file_lost(p.call(role)).unwrap().report;
        assert_eq!((again.identity, &again.absorbed[..]), (first, &[][..]));
        assert_eq!((again.first, again.last), both(&p));
        assert_eq!(p.w.losses(), [again]);
    }
    let every = lock(&p.w.acks).every_corruption();
    let losses: Vec<_> = every.iter().map(|(c, _)| c.loss).collect();
    assert_eq!(losses, [Some(first); 2]);
}

/// `docs/spec.md` §3 Order of a start: a loss keeps the identity it was first reported under (Q-13109).
#[test]
fn a_file_lost_under_a_loss_that_starts_higher_joins_it_and_repair_done_closes_it() {
    let mut p = Pair::new(Base::Released, quiet());
    let first = p.lose(UPPER);
    assert_eq!(p.lose(LOWER), first);
    let losses = p.w.losses();
    assert!(losses[0].absorbed.is_empty() && losses[0].first < Some(first));
    assert_eq!((losses[0].first, losses[0].last), both(&p));
    p.repair_done(first);
    assert_eq!(p.state(), LossState::Closed(Closed::ResendEnded));
}

/// The new positions get no wait of their own (Q-13715).
#[test]
fn a_file_lost_under_a_loss_that_starts_higher_keeps_the_stage_repair_done_ended() {
    let manual = quiet().acknowledge(RepairAcknowledge::Manual);
    let mut p = Pair::new(Base::Released, manual);
    let first = p.lose(UPPER);
    p.repair_done(first);
    assert_eq!(p.state(), LossState::AwaitingOperator);
    assert_eq!(p.lose(LOWER), first);
    assert_eq!(p.state(), LossState::AwaitingOperator);
}

#[test]
fn a_loss_the_operator_closed_after_repair_done_and_then_grown_waits_in_full() {
    let manual = quiet().acknowledge(RepairAcknowledge::Manual);
    let mut p = Pair::new(Base::Released, manual);
    let first = p.lose(UPPER);
    p.repair_done(first);
    p.acknowledge_losses(&[first]);
    assert_eq!(p.state(), LossState::Closed(Closed::Operator));
    p.advance(DAY / 2);
    assert_eq!(p.lose(LOWER), first);
    p.opened_again();
}

#[test]
fn repair_done_on_a_closed_loss_leaves_no_note_for_the_file_lost_next() {
    let mut p = Pair::new(Base::Released, quiet());
    let first = p.lose(LOWER);
    p.advance(DAY);
    p.repair_turn();
    p.repair_done(first);
    assert!(!p.w.driver.noted(first));
    assert_eq!(p.lose(UPPER), first);
    p.opened_again();
}

/// A file that meets two losses takes the lower identity, and its record makes them one.
#[test]
fn a_file_lost_between_two_losses_makes_them_one_under_the_lowest_identity() {
    let mut p = Pair::new(Base::Released, quiet());
    let one = p.lose(ONE);
    p.advance(DAY / 4);
    let upper = p.lose(UPPER);
    p.advance(DAY / 4);
    // The range of `ONE`'s loss reaches `LOWER`, not yet `UPPER`.
    p.extend_first_loss(p.range(LOWER).0);
    assert_eq!(p.w.losses().len(), 2);
    p.advance(DAY / 4);
    assert_eq!(p.lose(LOWER), one);
    let losses = p.w.losses();
    assert_eq!((losses.len(), &losses[0].absorbed[..]), (1, &[upper][..]));
    let every = lock(&p.w.acks).every_corruption();
    assert!(every.iter().all(|(c, _)| c.loss == Some(one)));
    let until = Timestamp(p.clock.wall().0 + DAY.as_nanos() as i64);
    assert_eq!(p.state(), LossState::AwaitingResend { until });
    p.advance(DAY);
    p.repair_turn();
    assert_eq!(p.state(), LossState::Closed(Closed::ResendEnded));
}
