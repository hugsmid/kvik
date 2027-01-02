//! The rows of the matrix a store with no backup reaches with no damage to a sealed segment.

use super::base::{LOWER, ONE, SEGMENT, TWO, UPPER};
use super::restarts::{FIRST, ROW_3, SECOND, row_12};
use super::seen::Raised;
use super::segments::By;
use super::*;
use crate::durable::LOG_ON_ENV_CLOCK;
use crate::durable::reader::facts::facts;
use crate::durable::seed::WHOLE;
use crate::error::{QueryError, WriteError};
use crate::lost::RecordLostError;
use crate::read::View;
use crate::time::TimeRange;
use crate::types::Fact;
use kvik_files::desc::FileDescription;
use std::path::PathBuf;
use std::time::Instant;

#[test]
fn the_twin_and_the_store_agree_before_any_fault() {
    for base in [Base::Kept, Base::Released, Base::Copied, Base::Sealed] {
        let mut p = Pair::new(base, quiet());
        let seen = p.seen();
        assert_eq!((seen.level, seen.reasons.len()), (Level::Ok, 0));
        assert!(seen.losses.is_empty() && seen.corruptions.is_empty());
        p.tail(&["TAIL-ONE", "TAIL-TWO"]);
        p.repair_turn();
        p.tick();
        p.advance(40 * DAY);
        p.restart_after(quiet(), |p| p.pass(DAY));
        if base == Base::Copied {
            // The driver first settles the record written last.
            p.uploads();
            let at = p.epoch();
            p.uploads();
            assert!(p.bucket_check().is_empty());
            assert_eq!(p.epoch(), at);
        }
        for role in [ONE, TWO, LOWER, UPPER] {
            let f = p.file(role);
            p.tasks.check(f.file_id);
            p.tasks.job_turn();
            p.compare();
        }
        for k in 0..p.twin.segments.len() {
            p.find_segment(k, By::Check);
            p.tasks.examine_turn();
            assert_eq!((p.quarantines(k), p.lost_ranges(k).len()), (0, 0));
            p.compare();
        }
    }
}

#[test]
#[should_panic(expected = "no rule for")]
fn the_projection_refuses_a_reason_it_does_not_know() {
    let p = Pair::new(Base::Released, quiet());
    let reasons = vec![Reason::SealBlocked { file_id: 6 }];
    p.projected(&Health::Degraded { reasons });
}

/// The file made again: compacted from the inputs of `old`, over its range.
pub(super) fn made_again(p: &Pair, before: &[FileDescription], old: Twinned) {
    let after = base::live_files(&p.fs, &p.w.store_id);
    let gone: Vec<_> = before.iter().filter(|d| !after.contains(d)).collect();
    let new: Vec<_> = after.iter().filter(|d| !before.contains(d)).collect();
    let ([gone], [new]) = (&gone[..], &new[..]) else {
        panic!("one file for one: {gone:?} {new:?}");
    };
    assert_eq!(gone.file_id, old.file_id);
    assert_ne!(new.file_id, old.file_id);
    assert_eq!((&new.inputs, new.range), (&gone.inputs, gone.range));
    let report = lock(&p.tasks.job.report()).clone();
    assert_eq!((report.repaired, report.repairs_failed), (1, 0));
}

/// Whether each corruption that alerts reads as repaired, and its loss.
fn alerts(p: &Pair) -> Vec<(bool, Option<Position>)> {
    let of = |a: &Alert| match a {
        Alert::Corruption(c) => (c.repaired, c.loss),
        a => panic!("{a:?}"),
    };
    p.w.attention().iter().map(of).collect()
}

/// Steps the job a new mark woke (Q-13112): the finding is recorded and alerts, then the file is made again.
fn made_again_by_the_mark(p: &mut Pair) {
    assert!(alerts(p).is_empty());
    while alerts(p).is_empty() {
        assert_ne!(p.tasks.job.next(), Next::Idle, "the mark woke the job");
        p.tasks.job.step();
    }
    assert_eq!(alerts(p), [(false, None)]);
    p.tasks.job_runs();
}

/// No loss, health `Ok` from the publish on, and one corruption that alerts as repaired until it is seen (Q-13113).
pub(super) fn repaired_without_loss(p: &mut Pair) {
    let lossless = |p: &Pair| p.w.losses().is_empty() && p.w.resend_requests().is_empty();
    assert!(lossless(p));
    assert_eq!(alerts(p), [(true, None)]);
    assert!(matches!(p.w.health(), Health::Ok));
    p.w.shutdown().unwrap();
    p.w = base::open(&p.config);
    p.tasks = Tasks::new(&p.w, &p.config, p.base);
    p.tasks.job_turn();
    assert!(lossless(p) && matches!(p.w.health(), Health::Ok));
    assert_eq!(alerts(p), [(true, None)]);
    let every = lock(&p.w.acks).every_corruption();
    let ids: Vec<CorruptionId> = every.iter().map(|(c, _)| c.id).collect();
    p.w.acknowledge_corruptions(&ids).unwrap();
    assert!(p.w.attention().is_empty() && matches!(p.w.health(), Health::Ok));
}

/// Rows 1 and 2 have no twin: the model makes no file again from its inputs (Q-13106).
#[test]
fn row_1_a_file_the_check_finds_damaged_is_made_again_from_its_inputs_with_no_loss() {
    let mut p = Pair::new(Base::Kept, quiet());
    p.damage(ONE);
    let before = base::live_files(&p.fs, &p.w.store_id);
    let old = p.file(ONE);
    p.tasks.check(old.file_id);
    let (_, raised) = p.projected(&p.w.health());
    assert_eq!(raised, BTreeSet::from([Raised::Damaged(ONE)]));
    made_again_by_the_mark(&mut p);
    made_again(&p, &before, old);
    repaired_without_loss(&mut p);
}

/// Every fact of the gauge `r` reads.
pub(super) fn power(r: &Arc<DurableReader>) -> Result<Vec<Fact>, QueryError> {
    let all = TimeRange::new(Timestamp(0), Timestamp(i64::MAX));
    facts(r.clone(), Built::get().power, all, View::History)?.collect()
}

#[test]
fn row_2_a_file_a_read_finds_damaged_is_made_again_from_its_inputs_with_no_loss() {
    let mut p = Pair::new(Base::Kept, quiet());
    let follower = Arc::new(p.beside().unwrap());
    let whole = power(&follower).unwrap();
    assert!(!whole.is_empty());
    p.damage(TWO);
    let before = base::live_files(&p.fs, &p.w.store_id);
    let old = p.file(TWO);
    let Err(QueryError::Corrupt { file }) = power(&follower) else {
        panic!("the damaged file served a read");
    };
    let path = final_path(Path::new(DIR), old.generation, old.file_id);
    assert_eq!(file, path);
    let (_, raised) = p.projected(&p.w.health());
    assert_eq!(raised, BTreeSet::from([Raised::Damaged(TWO)]));
    made_again_by_the_mark(&mut p);
    made_again(&p, &before, old);
    assert_eq!(power(&follower).unwrap(), whole);
    repaired_without_loss(&mut p);
    assert_eq!(power(&follower).unwrap(), whole);
}

#[test]
fn row_3_a_file_with_no_source_is_degraded_then_recorded_lost_and_closes_at_the_wait() {
    let mut p = Pair::new(Base::Released, quiet());
    p.steps(&ROW_3[..2]);
    assert_eq!(p.seen().reasons, BTreeSet::from([Raised::Damaged(ONE)]));
    assert!(p.w.losses().is_empty());
    p.step(ROW_3[2]);
    let until = Timestamp(p.clock.wall().0 + DAY.as_nanos() as i64);
    assert_eq!(p.state(), LossState::AwaitingResend { until });
    p.steps(&ROW_3[3..6]);
    assert_eq!(p.state(), LossState::AwaitingResend { until });
    p.steps(&ROW_3[6..8]);
    assert_eq!(p.state(), LossState::Closed(Closed::ResendEnded));
    assert!(matches!(p.w.health(), Health::Ok));
    assert_eq!(p.alerting(), 1);
    p.steps(&ROW_3[8..]);
    assert_eq!(p.alerting(), 0);
}

#[test]
fn a_file_recorded_lost_twice_is_one_loss() {
    let mut p = Pair::new(Base::Released, quiet());
    let lost = p.lose(ONE);
    let before = p.w.losses();
    p.record_lost(ONE);
    assert_eq!(p.loss_of(ONE), lost);
    assert_eq!(p.w.losses(), before);
}

/// Q-13132.
#[test]
fn a_reader_open_when_a_released_file_is_recorded_lost_reads_on_as_a_new_one_does() {
    let mut p = Pair::new(Base::Released, quiet());
    let open = |p: &Pair| Arc::new(p.reader().unwrap());
    let before = open(&p);
    let whole = power(&before).unwrap().len();
    p.lose(ONE);
    p.advance(DAY);
    p.repair_turn();
    let left = power(&before).unwrap();
    assert_eq!(left.len(), whole - 3);
    assert_eq!(power(&open(&p)).unwrap(), left);
}

/// The refusal of a new reader the compare allows (Q-13114). The series directory a start writes may come after the
/// loss and end the refusal, so the rule is asked, not a reader.
#[test]
fn a_new_reader_may_be_refused_for_a_damaged_file_only_once_a_loss_is_recorded() {
    let mut p = Pair::new(Base::Released, quiet());
    let refusal = |p: &Pair, role: usize| {
        let f = p.file(role);
        let path = final_path(Path::new(DIR), f.generation, f.file_id);
        format!("I/O on {path:?}: it could not be read over a released prefix")
    };
    p.damage(TWO);
    p.check(TWO);
    assert!(!p.excused(&refusal(&p, TWO)));
    p.lose(ONE);
    assert!(p.excused(&refusal(&p, TWO)));
    assert!(!p.excused(&refusal(&p, LOWER)));
}

/// Q-13849: damage in what the fold took ends the directories of the run, which its writer then removes.
#[test]
fn a_new_reader_beside_a_damaged_file_is_refused_until_its_loss_once_a_log_segment_is_damaged_too()
{
    let mut p = Pair::new(Base::Released, quiet());
    p.lose(ONE);
    p.damage(TWO);
    p.check(TWO);
    assert!(!p.refused());
    p.tail(&["TAIL-ONE", "TAIL-TWO", "TAIL-THREE"]);
    let last = p.notes[2].1;
    let deadline = Instant::now() + Duration::from_secs(60);
    while p.w.made.fold.taken() < (last.generation, last.sequence) {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(1));
    }
    p.damage_tail_read(1);
    assert!(p.w.made.fold.broken());
    kvik_log::directory::void_series(&p.fs, Path::new(DIR)).unwrap();
    assert!(p.refused());
    // The compare at the damage may have met a directory voided too.
    let before = p.met.refused.get();
    p.compare();
    assert_eq!(p.met.refused.get(), before + 1);
    // The next start writes none while the file cannot be read (Q-13621).
    p.restart_after(quiet(), |_| ());
    assert!(p.refused());
    p.lose(TWO);
    assert!(!p.refused());
}

/// Q-13114, Q-13718: the loss makes a series directory due, judged without the lost file, and the first one serves a new
/// reader, which then opens no compacted file.
#[test]
fn a_new_reader_beside_a_damaged_file_reads_from_the_next_series_directory_of_the_run() {
    let mut p = Pair::new(Base::Released, quiet());
    p.w.shutdown().unwrap();
    // No merge replaces the damaged files as the clock moves.
    p.config.compaction.enabled = false;
    LOG_ON_ENV_CLOCK.set(true);
    p.w = base::open_unlisted(&p.config).unwrap();
    LOG_ON_ENV_CLOCK.set(false);
    p.tasks = Tasks::new(&p.w, &p.config, p.base);
    let directories = |p: &Pair| -> BTreeSet<PathBuf> {
        let all = p.fs.paths().into_iter();
        all.filter(|f| f.extension().is_some_and(|e| e == "sdir"))
            .collect()
    };
    let until = |what: &str, f: &dyn Fn() -> bool| {
        let deadline = Instant::now() + Duration::from_secs(60);
        while !f() {
            assert!(Instant::now() < deadline, "{what}");
            p.clock.advance(Duration::from_millis(100));
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    let read = |p: &Pair| -> Result<bool, String> {
        let r = p.reader()?;
        let losses = r.losses().map_err(|e| e.to_string())?;
        assert_eq!(losses.len(), 1);
        assert!(losses[0].recorded);
        Ok(r.seeded())
    };
    // The start's own work is done: no write but the loss's is due.
    until("the start's directory", &|| {
        p.reader().is_ok_and(|r| r.losses().is_ok() && r.seeded())
    });
    // The twin takes no part.
    for role in [ONE, TWO] {
        let f = p.file(role);
        p.fs.poke(
            &final_path(Path::new(DIR), f.generation, f.file_id),
            64,
            b"XXXXXXXX",
        );
        p.tasks.check(f.file_id);
    }
    let before = directories(&p);
    p.w.record_file_lost(p.call(ONE)).unwrap();
    until("the next directory", &|| directories(&p) != before);
    assert_eq!(read(&p), Ok(true));
    assert_eq!(p.reader().unwrap().attention(), p.w.attention());
    p.w.shutdown().unwrap();
    p.w = base::open(&p.config);
    // The start takes that directory away and writes none while the file cannot be read (Q-13621).
    until("no directory after the start", &|| read(&p).is_err());
    p.w.record_file_lost(p.call(TWO)).unwrap();
    until("a read once both are lost", &|| {
        p.reader().unwrap().losses().is_ok()
    });
}

#[test]
fn row_4_repair_done_closes_the_loss_at_the_call() {
    let mut p = Pair::new(Base::Released, quiet());
    let lost = p.lose(TWO);
    p.advance(DAY / 2);
    p.repair_done(lost);
    assert_eq!(p.state(), LossState::Closed(Closed::ResendEnded));
    assert!(p.w.resend_requests().is_empty());
    assert_eq!(p.alerting(), 1);
    p.repair_turn();
    p.restart_after(quiet(), |_| ());
    assert_eq!(p.state(), LossState::Closed(Closed::ResendEnded));
}

#[test]
fn row_5_manual_awaits_the_operator_after_the_wait_and_closes_seen() {
    let manual = quiet().acknowledge(RepairAcknowledge::Manual);
    let mut p = Pair::new(Base::Released, manual);
    let lost = p.lose(ONE);
    p.advance(DAY - TICK);
    p.repair_turn();
    assert!(matches!(p.state(), LossState::AwaitingResend { .. }));
    p.advance(TICK);
    p.repair_turn();
    p.tick();
    assert_eq!(p.state(), LossState::AwaitingOperator);
    p.restart_after(manual, |p| p.pass(DAY));
    assert_eq!(p.state(), LossState::AwaitingOperator);
    p.acknowledge_losses(&[lost]);
    assert_eq!(p.state(), LossState::Closed(Closed::Operator));
    assert_eq!(p.alerting(), 0);
}

#[test]
fn row_6_with_no_wait_the_loss_closes_at_the_first_step() {
    let mut p = Pair::new(Base::Released, quiet().resend_wait(Duration::ZERO));
    p.lose(ONE);
    p.repair_turn();
    assert_eq!(p.state(), LossState::Closed(Closed::ResendEnded));
    assert_eq!(p.alerting(), 1);
}

/// The marks a start leaves off (Q-13110): the finding still alerts, health does not name the file. A start from the
/// whole log reads the file and names it (Q-7857).
#[test]
fn a_seeded_start_does_not_name_a_damaged_file_in_health_until_the_chunk_job_plans() {
    for whole in [false, true] {
        let mut p = Pair::new(Base::Released, quiet());
        p.damage(ONE);
        p.check(ONE);
        p.w.shutdown().unwrap();
        WHOLE.set(whole);
        p.w = base::open(&p.config);
        // A stop on a busy machine may leave no seed.
        for _ in 0..50 {
            if whole || lock(&p.w.counters).start_seeded {
                break;
            }
            p.w.shutdown().unwrap();
            p.w = base::open(&p.config);
        }
        WHOLE.set(false);
        p.tasks = Tasks::new(&p.w, &p.config, p.base);
        p.w.tick();
        p.tasks.repair_turn();
        assert_eq!(p.alerting(), 1);
        assert_eq!(lock(&p.w.counters).start_seeded, !whole);
        let named = BTreeSet::from([Raised::Damaged(ONE)]);
        let (_, raised) = p.projected(&p.w.health());
        assert_eq!(
            raised,
            if whole {
                named.clone()
            } else {
                BTreeSet::new()
            }
        );
        p.tasks.job_turn();
        let (_, raised) = p.projected(&p.w.health());
        assert_eq!(raised, named);
    }
}

#[test]
fn row_10_a_damaged_batch_of_the_open_tail_is_recorded_by_the_start_and_closes_at_the_wait() {
    let mut p = Pair::new(Base::Released, quiet());
    p.tail(&["TAIL-BELOW", "TAIL-DAMAGED", "TAIL-ABOVE"]);
    p.restart_after(quiet(), |p| p.damage_tail(1));
    let at = p.notes[1].1;
    let losses = p.w.losses();
    let lost: Vec<_> = losses.iter().filter(|l| l.state.is_some()).collect();
    assert_eq!(lost.len(), 1);
    assert_eq!((lost[0].first, lost[0].last), (Some(at), Some(at)));
    assert!(lost[0].recorded);
    assert!(matches!(p.state(), LossState::AwaitingResend { .. }));
    p.advance(DAY - TICK);
    p.repair_turn();
    assert!(matches!(p.state(), LossState::AwaitingResend { .. }));
    p.advance(TICK);
    p.repair_turn();
    assert_eq!(p.state(), LossState::Closed(Closed::ResendEnded));
    assert_eq!(p.alerting(), 1);
    p.restart_after(quiet(), |_| ());
    assert_eq!(p.alerting(), 1);
}

/// The operator's close of a loss only found names the corruption the start records it with (Q-13108).
#[test]
fn a_found_loss_closed_by_the_operator_stays_quiet_when_a_start_records_it() {
    let mut p = Pair::new(Base::Released, quiet());
    p.tail(&["TAIL-BELOW", "TAIL-DAMAGED", "TAIL-ABOVE"]);
    p.damage_tail_read(1);
    assert_eq!((p.state(), p.alerting()), (LossState::Found, 0));
    p.repair_done(p.notes[1].1);
    assert!(!p.w.driver.noted(p.notes[1].1), "it awaits no re-send");
    p.acknowledge_losses(&[p.notes[1].1]);
    let closed = LossState::Closed(Closed::Operator);
    assert_eq!((p.state(), p.alerting()), (closed, 0));
    p.restart_after(quiet(), |_| ());
    let recorded = |l: &LossReport| l.recorded && l.state == Some(closed);
    assert!(p.w.losses().iter().any(recorded));
    assert_eq!((p.state(), p.alerting()), (closed, 0));
    assert_eq!(lock(&p.w.acks).every_corruption().len(), 1);
}

#[test]
fn row_12_two_corruptions_in_the_window_make_the_storage_suspect_until_one_ages_out() {
    for seen in [false, true] {
        let steps = row_12(seen);
        let mut p = Pair::new(Base::Released, RepairConfig::default());
        p.steps(&steps[..FIRST]);
        assert_eq!(p.suspect(), None);
        p.steps(&steps[FIRST..SECOND]);
        assert_eq!(p.suspect(), Some(2));
        let (last, rest) = steps[SECOND..].split_last().unwrap();
        for s in rest {
            p.step(*s);
            assert_eq!(p.suspect(), Some(2));
        }
        assert_eq!(p.alerting(), if seen { 0 } else { 2 });
        p.restart_after(RepairConfig::default(), |_| ());
        assert_eq!(p.suspect(), Some(2));
        p.step(*last);
        assert_eq!(p.suspect(), None);
        assert!(matches!(p.w.health(), Health::Ok));
    }
}

/// The turn asks what the reports ask, whether a closing record covers the loss (Q-13115).
#[test]
fn a_loss_whose_finding_is_seen_before_the_wait_ends_is_closed_by_the_turn_alone() {
    let mut p = Pair::new(Base::Released, quiet());
    p.lose(ONE);
    p.acknowledge_corruptions(ONE);
    let any_open = |p: &Pair| lock(&p.w.acks).any_open();
    assert!(any_open(&p));
    p.advance(DAY - TICK);
    assert_eq!(p.tasks.turn.next(), Next::Idle);
    p.advance(TICK);
    assert!(matches!(p.w.health(), Health::Degraded { .. }));
    p.repair_turn();
    assert_eq!(p.state(), LossState::Closed(Closed::ResendEnded));
    assert!(!any_open(&p) && matches!(p.w.health(), Health::Ok));
}

impl Pair {
    /// Waits for what the log's own threads write with no call made: the mark, and the segment created ahead of use.
    fn log_settles(&self) {
        self.w.log().as_ref().unwrap().watch().sync_mark().unwrap();
        let log = Path::new(DIR).join(LOG_DIR);
        let open = |f: &PathBuf| f.starts_with(&log) && f.extension().is_some_and(|e| e == "open");
        // The one in use and the one ahead, which is filled last.
        let ahead = || {
            let files: Vec<_> = self.fs.paths().into_iter().filter(open).collect();
            files.len() == 2 && self.fs.read(&files[1]).unwrap().len() as u64 == SEGMENT
        };
        let deadline = Instant::now() + Duration::from_secs(60);
        while !ahead() {
            assert!(Instant::now() < deadline, "no segment created ahead");
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

#[test]
fn row_15_every_call_is_refused_while_read_only_and_writes_nothing() {
    let mut p = Pair::new(Base::Released, quiet());
    let lost = p.lose(ONE);
    p.damage(TWO);
    p.check(TWO);
    p.advance(DAY);
    p.log_settles();
    *lock(&p.w.own_fault) = Some(disk_gone());
    let files = |p: &Pair| -> Vec<(PathBuf, Vec<u8>)> {
        let dir = Path::new(DIR);
        // The log's own thread writes `derived/` when it gets to it (`docs/format.md` A.18), and a reader dropped by a
        // compare removes its lease on a thread of its own.
        let others = ["derived", "leases"].map(|d| dir.join(d));
        let kept = |f: &PathBuf| f.starts_with(dir) && !others.iter().any(|d| f.starts_with(d));
        let paths = p.fs.paths().into_iter().filter(kept);
        paths.map(|f| (f.clone(), p.fs.read(&f).unwrap())).collect()
    };
    let before = files(&p);
    assert!(before.len() > 5);
    let read_only = |e: &WriteError| matches!(e, WriteError::ReadOnly(_));
    let every = lock(&p.w.acks).every_corruption();
    let ids: Vec<CorruptionId> = every.iter().map(|(c, _)| c.id).collect();
    assert_eq!(ids.len(), 2);
    assert!(read_only(&p.w.repair_done(lost).unwrap_err()));
    assert!(read_only(&p.w.acknowledge_losses(&[lost]).unwrap_err()));
    assert!(read_only(&p.w.acknowledge_corruptions(&ids).unwrap_err()));
    let call = p.call(TWO);
    let refused = p.w.record_file_lost(call).unwrap_err();
    assert!(
        matches!(&refused, RecordLostError::Write(e) if read_only(e)),
        "{refused:?}"
    );
    p.w.tick();
    p.w.drive_repair();
    p.tasks.repair_turn();
    assert!(files(&p) == before, "a read-only store wrote");
    // The loss was due all along: writable again, the same step closes it.
    *lock(&p.w.own_fault) = None;
    p.w.drive_repair();
    assert_eq!(p.state(), LossState::Closed(Closed::ResendEnded));
}
