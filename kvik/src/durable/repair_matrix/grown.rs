//! Row 11: a loss that grows after it closed is open again, its wait counted from the record that grew it.

use kvik_files::record::Body;
use kvik_log::manifest::LostRange;
use kvik_model::engine::{ManifestOp, ManifestRecord};

use super::base::{LOWER, ONE, TWO, UPPER};
use super::*;
use crate::error::WriteError;
use crate::lost::RecordLostError;

impl Pair {
    /// Appends the lost range of the store's only loss again, extended to `last`, on both sides: no call writes
    /// one without damage of its own (Q-13109).
    fn extend_loss(&mut self, last: Position) {
        let bytes = self.fs.read(&Path::new(DIR).join(kvik_files::MANIFEST));
        let image = kvik_files::image::read(&bytes.unwrap(), &self.w.store_id).unwrap();
        let lost = |b: &Body| match b {
            Body::LostRange(l) => Some(l.clone()),
            _ => None,
        };
        let found: Vec<LostRange> = image.records().filter_map(|r| lost(&r.body)).collect();
        let [l] = &found[..] else {
            panic!("one lost range: {found:?}");
        };
        let of = |(g, s): (u32, u64)| self.twin.of(Position::new(g, s));
        let (from, identity) = (of(l.first), of(l.identity));
        let wider = LostRange {
            last: (last.generation, last.sequence),
            extends: true,
            ..l.clone()
        };
        let slot = self.w.manifest.as_ref().and_then(|m| m.slot.clone());
        let mut d = slot.unwrap().wait().unwrap();
        d.append(Body::LostRange(wider), self.clock.wall().0)
            .unwrap();
        drop(d);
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
    p.extend_loss(p.notes[2].1);
    p.opened_again();
    assert_eq!(p.alerting(), 1);
}

#[test]
fn a_file_lost_where_a_grown_loss_ends_joins_it() {
    let mut p = Pair::new(Base::Released, quiet());
    let first = p.lose(ONE);
    let (own, last) = p.range(TWO);
    p.extend_loss(own);
    assert_eq!(p.w.losses()[0].last, Some(own));
    assert_eq!(p.lose(TWO), first);
    assert_eq!(p.w.losses()[0].last, Some(last));
}

/// The store writes the second file's record under the file's own first position, not the identity of the loss it
/// meets, so the report the call looks for is folded away (Q-13109).
#[test]
fn a_file_lost_under_a_loss_that_starts_lower_is_recorded_though_the_call_fails() {
    let mut p = Pair::new(Base::Released, quiet());
    let first = p.lose(LOWER);
    p.damage(UPPER);
    p.check(UPPER);
    let (own, last) = p.range(UPPER);
    for _ in 0..2 {
        let refused = p.w.record_file_lost(p.call(UPPER)).unwrap_err();
        let unknown = matches!(
            &refused,
            RecordLostError::Write(WriteError::OutcomeUnknown(_))
        );
        assert!(unknown, "{refused:?}");
        let losses = p.w.losses();
        let [l] = &losses[..] else {
            panic!("one loss: {losses:?}");
        };
        assert_eq!((l.identity, l.last), (first, Some(last)));
        assert_eq!(l.absorbed, [own]);
        let live = base::live_files(&p.fs, &p.w.store_id);
        assert!(live.iter().all(|d| d.file_id != p.file(UPPER).file_id));
    }
    // The finding names a loss that no report has as its identity.
    let every = lock(&p.w.acks).every_corruption();
    let losses: Vec<_> = every.iter().map(|(c, _)| c.loss).collect();
    assert_eq!(losses, [Some(first), Some(own)]);
}

/// `docs/spec.md` §3 Order of a start: a loss keeps the identity it was first reported under (Q-13109).
#[test]
fn a_file_lost_under_a_loss_that_starts_higher_gives_the_loss_a_new_identity() {
    let mut p = Pair::new(Base::Released, quiet());
    let first = p.lose(UPPER);
    let now = p.lose(LOWER);
    assert!(now < first);
    assert_eq!(p.w.losses()[0].absorbed, [first]);
    p.w.repair_done(first).unwrap();
    assert!(matches!(p.state(), LossState::AwaitingResend { .. }));
    p.repair_done(now);
    assert_eq!(p.state(), LossState::Closed(Closed::ResendEnded));
}

#[test]
fn a_file_lost_under_a_loss_that_starts_higher_opens_the_stage_repair_done_ended() {
    let manual = quiet().acknowledge(RepairAcknowledge::Manual);
    let mut p = Pair::new(Base::Released, manual);
    let first = p.lose(UPPER);
    p.repair_done(first);
    assert_eq!(p.state(), LossState::AwaitingOperator);
    p.damage(LOWER);
    p.w.record_file_lost(p.call(LOWER)).unwrap();
    assert!(matches!(p.state(), LossState::AwaitingResend { .. }));
}
