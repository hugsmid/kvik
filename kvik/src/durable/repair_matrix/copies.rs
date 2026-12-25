//! The rows in which a damaged compacted file has a copy in the bucket: swapped in at once, after a wait, or after
//! the file was recorded lost; and one whose copy is lost too.

use kvik_files::record::{Body, OUTCOME_FROM_COPY, OUTCOME_RESEND_ENDED, OUTCOME_RESTORED};

use super::base::{ONE, TWO};
use super::restarts::{ROW_3, Step};
use super::rows::{made_again, power, repaired_without_loss};
use super::seen::Raised;
use super::*;
use crate::error::QueryError;
use crate::types::Fact;

/// A reader of the store's process, open for the whole case.
pub(super) struct Follower(Arc<DurableReader>);

impl Follower {
    pub(super) fn open(p: &Pair) -> Self {
        let (clocks, latch) = (p.w.clocks.clone(), p.w.latch.clone());
        let env = &p.config.env;
        let r = DurableReader::open_with(Path::new(DIR), env, (HOUR, HOUR), clocks, latch, None);
        Self(Arc::new(r.unwrap()))
    }

    pub(super) fn facts(&self) -> Vec<Fact> {
        settled(|| power(&self.0))
    }
}

impl Pair {
    /// A read of the follower meets the damaged file of `role`.
    fn read_fails(&self, follower: &Follower, role: usize) {
        let f = self.file(role);
        let path = final_path(Path::new(DIR), f.generation, f.file_id);
        let failed = power(&follower.0);
        assert!(
            matches!(&failed, Err(QueryError::Corrupt { file }) if *file == path),
            "{failed:?}"
        );
    }

    /// The bucket's copy of `role`'s file takes its place in two steps.
    fn swap(&mut self, role: usize) {
        let file = self.file_ref(role);
        assert_eq!(self.copy_step(), CopyStep::Fetched { file });
        let step = self.copy_step();
        assert!(matches!(step, CopyStep::Swapped { file: f, .. } if f == file));
        assert_eq!(self.copy_step(), CopyStep::Idle);
    }

    /// `role`'s file was swapped for its copy: no loss, health is whole, and one repaired corruption alerts, naming
    /// the damaged file it kept, across a restart and until it is seen.
    fn swapped_without_loss(&mut self, role: usize) {
        for restarted in [false, true] {
            if restarted {
                self.restart_after(quiet(), |_| ());
            }
            assert!(self.w.losses().is_empty() && self.w.resend_requests().is_empty());
            assert!(matches!(self.w.health(), Health::Ok));
            let alerts = self.w.attention();
            let [Alert::Corruption(c)] = &alerts[..] else {
                panic!("{alerts:?}");
            };
            assert!(c.repaired && c.kept.is_some() && c.loss.is_none(), "{c:?}");
        }
        let cleared = self.outcomes();
        assert_eq!(cleared, [OUTCOME_FROM_COPY]);
        self.acknowledge_corruptions(role);
        assert!(self.w.attention().is_empty());
        self.restart_after(quiet(), |p| p.pass(HOUR * 2));
        assert!(self.w.attention().is_empty() && self.w.losses().is_empty());
    }

    /// The outcome of each acknowledgement record that has one, in the manifest's order.
    fn outcomes(&self) -> Vec<u8> {
        let outcome = |b: &Body| match b {
            Body::Acknowledgement(a) => a.outcome,
            _ => None,
        };
        self.records().iter().filter_map(outcome).collect()
    }

    /// The manifest's records in order.
    fn records(&self) -> Vec<Body> {
        let bytes = self.fs.read(&Path::new(DIR).join(kvik_files::MANIFEST));
        let image = kvik_files::image::read(&bytes.unwrap(), &self.w.store_id).unwrap();
        image.records().map(|r| r.body.clone()).collect()
    }

    /// The bucket's object of `role`'s damaged file is found absent three times over ten minutes.
    pub(super) fn copy_judged_lost(&mut self, role: usize) {
        let file = self.file_ref(role);
        self.lose_object(role);
        for wait in [Duration::ZERO, MIN * 5] {
            self.advance(wait);
            assert!(matches!(self.copy_step(), CopyStep::Waiting { file: f, .. } if f == file));
        }
        self.advance(MIN * 5);
        assert_eq!(self.copy_step(), CopyStep::NoCopy { file });
    }

    /// The bucket is away for the copy wait, then the operator records `role`'s damaged file lost.
    pub(super) fn lose_after_the_copy_wait(&mut self, role: usize) -> Position {
        self.away(true);
        self.damage(role);
        self.check(role);
        assert!(matches!(self.copy_step(), CopyStep::Waiting { .. }));
        self.advance(HOUR);
        self.record_lost(role)
    }

    /// The state of the loss `identity`.
    fn state_of(&self, identity: Position) -> LossState {
        let losses = self.w.losses();
        let l = losses.iter().find(|l| l.identity == identity).unwrap();
        l.state.unwrap()
    }

    /// `role`'s position count in a closing record of outcome 1.
    fn restored(&self, role: usize) -> LossState {
        let file = &self.twin.model.disk.files[&self.file(role).twin];
        let positions = file.entries().count() as u64;
        assert_eq!(positions, 3);
        LossState::Closed(Closed::Restored { positions })
    }
}

#[test]
fn row_16_a_damaged_file_is_swapped_for_its_copy_with_no_loss_and_alerts_until_seen() {
    for checked in [false, true] {
        let mut p = Pair::new(Base::Copied, quiet());
        let follower = Follower::open(&p);
        let whole = follower.facts();
        assert!(!whole.is_empty());
        p.damage(ONE);
        p.read_fails(&follower, ONE);
        if checked {
            p.check(ONE);
            // The job leaves a file whose copy may come to the swap.
            assert_eq!(p.seen().reasons, BTreeSet::from([Raised::Damaged(ONE)]));
        }
        p.swap(ONE);
        assert_eq!(follower.facts(), whole);
        p.swapped_without_loss(ONE);
        assert_eq!(follower.facts(), whole);
        assert_eq!(Follower::open(&p).facts(), whole);
    }
}

#[test]
fn row_18_a_damaged_file_waits_for_a_bucket_that_is_away_then_is_swapped() {
    let mut p = Pair::new(Base::Copied, quiet());
    let whole = Follower::open(&p).facts();
    p.away(true);
    p.damage(ONE);
    p.check(ONE);
    let at = p.epoch();
    for wait in [Duration::ZERO, MIN, HOUR, DAY, DAY * 3] {
        p.advance(wait);
        let step = p.copy_step();
        assert!(
            matches!(&step, CopyStep::Waiting { reason, .. } if reason.contains("unreachable")),
            "{step:?}"
        );
        let Health::Degraded { reasons } = p.w.health() else {
            panic!("a damaged file degrades health");
        };
        let [Reason::CompactedFileDamaged { error, .. }] = &reasons[..] else {
            panic!("{reasons:?}");
        };
        assert!(error.contains("the bucket is unreachable"), "{error}");
        p.tasks.job_turn();
        p.repair_turn();
        p.tick();
        assert!(p.w.losses().is_empty());
        assert_eq!(p.epoch(), at, "a waiting repair wrote a record");
    }
    p.away(false);
    p.advance(TICK);
    p.swap(ONE);
    p.swapped_without_loss(ONE);
    assert_eq!(Follower::open(&p).facts(), whole);
}

/// The steps of row 3 from the operator's call on.
fn as_row_3_ends(p: &mut Pair) {
    assert!(
        p.w.losses().is_empty(),
        "no loss before the operator's call"
    );
    p.step(ROW_3[2]);
    assert!(matches!(p.state(), LossState::AwaitingResend { .. }));
    p.steps(&ROW_3[3..6]);
    assert!(matches!(p.state(), LossState::AwaitingResend { .. }));
    p.steps(&ROW_3[6..8]);
    assert_eq!(p.state(), LossState::Closed(Closed::ResendEnded));
    assert!(matches!(p.w.health(), Health::Ok));
    assert!(p.alerting() > 0);
    p.step(Step::See(ONE));
    assert_eq!(p.alerting(), 0);
}

#[test]
fn row_19_a_damaged_file_whose_object_is_judged_lost_is_recorded_lost_and_closes_at_the_wait() {
    // Three tries in under ten minutes are not enough, nor are two over more.
    for (waits, last) in [
        ([MIN, MIN], MIN * 8 - TICK),
        ([MIN * 5, MIN * 5 - TICK], Duration::ZERO),
        ([MIN * 20, Duration::ZERO], Duration::ZERO),
    ] {
        let mut p = Pair::new(Base::Copied, quiet());
        let file = p.file_ref(ONE);
        p.lose_object(ONE);
        p.damage(ONE);
        p.check(ONE);
        let waiting = |s: &CopyStep| matches!(s, CopyStep::Waiting { file: f, .. } if *f == file);
        assert!(waiting(&p.copy_step()));
        for wait in waits {
            p.advance(wait);
            let step = p.copy_step();
            assert!(waiting(&step) || wait.is_zero() && step == CopyStep::Idle);
        }
        p.advance(last);
        assert_eq!(p.copy_step(), CopyStep::Idle);
        p.advance(TICK);
        assert_eq!(p.copy_step(), CopyStep::NoCopy { file });
        // Out for the run, although its object is found.
        p.find_object(ONE);
        p.advance(HOUR);
        assert_eq!(p.copy_step(), CopyStep::Idle);
        as_row_3_ends(&mut p);
    }
}

#[test]
fn row_19_a_damaged_file_whose_object_the_check_judges_lost_is_recorded_lost_and_closes_at_the_wait()
 {
    let mut p = Pair::new(Base::Copied, quiet());
    p.lose_object(ONE);
    p.damage(ONE);
    p.check(ONE);
    for wait in [Duration::ZERO, MIN * 5] {
        p.advance(wait);
        assert!(p.bucket_check().is_empty());
    }
    p.advance(MIN * 5);
    let at = p.epoch();
    assert_eq!(p.bucket_check(), [ONE]);
    assert_eq!(p.epoch(), at + 1, "its finding, and no lost range");
    assert_eq!(p.copy_step(), CopyStep::Idle);
    p.restart_after(quiet(), |_| ());
    assert_eq!(
        p.copy_step(),
        CopyStep::Idle,
        "the finding outlives the run"
    );
    as_row_3_ends(&mut p);
}

/// On the store alone, as rows 1 and 2 (Q-13106).
#[test]
fn row_19_a_damaged_file_whose_copy_is_judged_lost_is_made_again_from_its_inputs() {
    let mut p = Pair::with(Base::Kept, quiet(), Some(Bucket::default()));
    let mut copies = p.copies.take().unwrap();
    assert_eq!(copies.upload(&p.w), None);
    let (old, file) = (p.file(ONE), p.file_ref(ONE));
    copies.bucket.lose(&copies.key(file));
    copies.refresh(&p.w);
    p.damage(ONE);
    let before = base::live_files(&p.fs, &p.w.store_id);
    p.tasks.check(old.file_id);
    for wait in [Duration::ZERO, MIN * 5] {
        p.clock.advance(wait);
        p.tasks.job_turn();
        let step = p.copy_step_on_the_store();
        assert!(matches!(step, CopyStep::Waiting { file: f, .. } if f == file));
    }
    p.clock.advance(MIN * 5);
    p.tasks.job_turn();
    let left = base::live_files(&p.fs, &p.w.store_id);
    assert_eq!(left, before, "made again while its copy may come");
    assert_eq!(p.copy_step_on_the_store(), CopyStep::NoCopy { file });
    copies.refresh(&p.w);
    p.tasks.job_turn();
    made_again(&p, &before, old);
    repaired_without_loss(&mut p, ONE);
}

#[test]
fn row_21_a_file_recorded_lost_after_the_copy_wait_is_copying_once_the_bucket_answers_then_restored()
 {
    let mut p = Pair::new(Base::Copied, quiet());
    let before = Follower::open(&p);
    let whole = before.facts();
    let lost = p.lose_after_the_copy_wait(ONE);
    // Q-13132: a reader open since before the loss answers no more; one opened after it follows the rest.
    let blind = |p: &Follower| matches!(power(&p.0), Err(QueryError::UnknownSeries));
    assert!(blind(&before));
    let follower = Follower::open(&p);
    let without = follower.facts();
    assert_eq!(whole.len() - without.len(), 3);
    assert!(without.iter().all(|f| whole.contains(f)));

    let until = Timestamp(p.clock.wall().0 + DAY.as_nanos() as i64);
    assert_eq!(p.state(), LossState::AwaitingResend { until });
    p.advance(DAY);
    assert!(matches!(p.copy_step(), CopyStep::Waiting { .. }));
    let at = p.epoch();
    for _ in 0..3 {
        p.repair_turn();
        p.tick();
        p.repair_done(lost);
        p.advance(DAY);
        assert_eq!(p.state(), LossState::AwaitingOperator);
    }
    assert_eq!(p.epoch(), at, "a guarded loss was closed");

    p.lose_object(ONE);
    p.away(false);
    assert!(matches!(p.copy_step(), CopyStep::Waiting { .. }));
    assert_eq!(p.state(), LossState::Copying);
    p.find_object(ONE);
    p.advance(TICK);
    assert_eq!(follower.facts(), without);

    p.swap_held_open(ONE);
    assert_eq!(p.state(), LossState::Copying, "restored, and not closed");
    assert_eq!(p.outcomes(), [OUTCOME_FROM_COPY]);
    // Listed first: a start between the two still finds the finding its kept file names.
    let records = p.records();
    let [.., Body::Publish(listed), Body::Acknowledgement(_)] = &records[..] else {
        panic!("{records:?}");
    };
    assert_eq!(listed.published[0].file_ref(), p.file_ref(ONE));
    p.pass(DAY);
    p.repair_turn();
    assert_eq!(p.state(), p.restored(ONE));
    assert_eq!(p.outcomes(), [OUTCOME_FROM_COPY, OUTCOME_RESTORED]);
    assert_eq!(follower.facts(), whole);
    assert!(blind(&before));
    p.restart_after(quiet(), |p| p.pass(DAY * 2));
    p.repair_turn();
    assert_eq!(p.state(), p.restored(ONE));
    assert_eq!(p.outcomes(), [OUTCOME_FROM_COPY, OUTCOME_RESTORED]);
}

#[test]
fn row_21_the_turn_closes_a_restored_loss_whose_wait_has_passed_as_restored() {
    let mut p = Pair::new(Base::Copied, quiet());
    p.lose_after_the_copy_wait(TWO);
    p.advance(DAY);
    p.away(false);
    p.swap_held_open(TWO);
    p.repair_turn();
    assert_eq!(p.state(), p.restored(TWO));
    p.repair_turn();
    assert_eq!(p.outcomes(), [OUTCOME_FROM_COPY, OUTCOME_RESTORED]);
}

#[test]
fn row_21_one_turn_writes_the_restored_closing_before_the_resend_ended_one() {
    let mut p = Pair::new(Base::Copied, quiet());
    p.damage(TWO);
    p.check(TWO);
    p.copy_judged_lost(TWO);
    let two = p.record_lost(TWO);
    let one = p.lose_after_the_copy_wait(ONE);
    p.away(false);
    p.advance(DAY);
    p.swap_held_open(ONE);
    let at = p.epoch();
    p.repair_turn();
    assert_eq!(p.state_of(one), p.restored(ONE));
    assert_eq!(p.state_of(two), LossState::Closed(Closed::ResendEnded));
    assert_eq!(p.epoch(), at + 2);
    let c = p.catalogue();
    let mut closings: Vec<(u64, u8)> = c.closings().map(|(_, k)| (k.epoch, k.outcome)).collect();
    closings.sort_unstable();
    let written = [(at + 1, OUTCOME_RESTORED), (at + 2, OUTCOME_RESEND_ENDED)];
    assert_eq!(closings, written);
}

#[test]
fn row_21_the_turn_closes_a_restored_loss_under_manual() {
    let manual = quiet().acknowledge(RepairAcknowledge::Manual);
    let mut p = Pair::new(Base::Copied, manual);
    p.lose_after_the_copy_wait(ONE);
    p.advance(DAY);
    p.repair_turn();
    assert_eq!(p.state(), LossState::AwaitingOperator);
    p.away(false);
    p.swap_held_open(ONE);
    p.repair_turn();
    assert_eq!(p.state(), p.restored(ONE));
    assert_eq!(p.outcomes(), [OUTCOME_FROM_COPY, OUTCOME_RESTORED]);
}
