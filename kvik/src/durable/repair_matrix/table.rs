//! Row 20: what `record_file_lost` answers for a damaged file in each state of the backup (`docs/spec.md` §8
//! Self-repair, Q-7026).

use super::base::ONE;
use super::*;
use crate::lost::{Abandoned, LostRefusal, RecordLostError};

impl Pair {
    fn found_damaged(&mut self) {
        self.damage(ONE);
        self.check(ONE);
    }

    /// The call and its check both refuse for the backup, and nothing is written.
    fn refused_for_the_backup(&self, case: &str) {
        let (call, at) = (self.call(ONE), self.epoch());
        let check = self.w.lost_check(call.file, call.abandon_sources);
        assert_eq!(check, Err(LostRefusal::Backup), "{case}");
        let refused = self.w.record_file_lost(call);
        assert!(
            matches!(refused, Err(RecordLostError::Refused(LostRefusal::Backup))),
            "{case}: {refused:?}"
        );
        assert_eq!(self.epoch(), at, "{case}: a refused call wrote");
    }

    /// The check lets the call through, and the call records the loss.
    fn accepted(&mut self, case: &str) {
        let call = self.call(ONE);
        let check = self.w.lost_check(call.file, call.abandon_sources);
        assert_eq!(check, Ok(Abandoned::default()), "{case}");
        self.record_lost(ONE);
        let state = self.state();
        assert!(
            matches!(state, LossState::AwaitingResend { .. }),
            "{case}: {state:?}"
        );
    }

    /// The seconds health says the call is still refused for.
    fn seconds_left(&self) -> Option<u64> {
        let Health::Degraded { reasons } = self.w.health() else {
            panic!("a damaged file degrades health");
        };
        let of = |r: &Reason| match r {
            Reason::CompactedFileDamaged { error, .. } => Some(error.clone()),
            _ => None,
        };
        let error = reasons.iter().find_map(of).unwrap();
        let (_, after) = error.split_once("is refused for ")?;
        after.split_once("s more")?.0.parse().ok()
    }
}

/// Q-13130: until an attach is tried, whatever the time.
#[test]
fn a_store_with_copies_and_no_source_of_them_records_no_file_lost() {
    for attached in [false, true] {
        let case = format!("copies recorded, no source set, attached {attached}");
        let mut p = Pair::with(Base::Copied, quiet(), None);
        let gauge = &p.w.backup.gauge.attached;
        gauge.store(attached, std::sync::atomic::Ordering::SeqCst);
        p.found_damaged();
        p.refused_for_the_backup(&case);
        p.advance(DAY);
        p.refused_for_the_backup(&case);
    }
}

#[test]
fn row_20_record_file_lost_answers_as_the_table_says() {
    let case = "no backup";
    let mut p = Pair::new(Base::Released, quiet());
    p.found_damaged();
    p.accepted(case);

    let case = "attached, the file never uploaded";
    let mut p = Pair::with(Base::Released, quiet(), Some(Bucket::default()));
    p.found_damaged();
    assert_eq!(p.copy_step(), CopyStep::Idle, "{case}");
    p.refused_for_the_backup(case);
    p.advance(HOUR);
    p.accepted(case);

    let case = "attached, the copy judged lost";
    let mut p = Pair::new(Base::Copied, quiet());
    p.found_damaged();
    p.copy_judged_lost(ONE);
    p.accepted(case);

    let case = "attached, the bucket answers";
    let mut p = Pair::new(Base::Copied, quiet());
    p.found_damaged();
    p.refused_for_the_backup(case);
    p.advance(HOUR - MIN);
    p.refused_for_the_backup(case);
    p.lose_object(ONE);
    assert!(matches!(p.copy_step(), CopyStep::Waiting { .. }), "{case}");
    p.advance(HOUR - MIN);
    p.refused_for_the_backup(case);
    assert_eq!(p.seconds_left(), Some(60), "{case}");
    assert!(matches!(p.copy_step(), CopyStep::Waiting { .. }), "{case}");
    p.advance(HOUR - MIN);
    p.refused_for_the_backup(case);

    let case = "attached, the bucket away for less than the copy wait";
    let mut p = Pair::new(Base::Copied, quiet());
    p.found_damaged();
    p.away(true);
    p.refused_for_the_backup(case);
    assert!(matches!(p.copy_step(), CopyStep::Waiting { .. }), "{case}");
    assert_eq!(p.seconds_left(), Some(3_600), "{case}");
    p.advance(HOUR - MIN);
    assert!(matches!(p.copy_step(), CopyStep::Waiting { .. }), "{case}");
    p.refused_for_the_backup(case);
    assert_eq!(p.seconds_left(), Some(60), "{case}");
    // An answer that is not the copy starts the wait again.
    p.lose_object(ONE);
    p.away(false);
    p.advance(TICK);
    assert!(matches!(p.copy_step(), CopyStep::Waiting { .. }), "{case}");
    p.away(true);
    p.advance(MIN * 2);
    p.refused_for_the_backup(case);
    assert!(matches!(p.copy_step(), CopyStep::Waiting { .. }), "{case}");
    assert_eq!(p.seconds_left(), Some(58 * 60), "{case}");

    let case = "attached, the bucket away for the copy wait";
    p.advance(HOUR - MIN * 2 - TICK);
    p.refused_for_the_backup(case);
    p.advance(TICK);
    assert_eq!(p.seconds_left(), None, "{case}");
    p.accepted(case);
}
